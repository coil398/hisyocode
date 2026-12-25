//! One project panel for files, diffs and thread details.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use std::sync::{Arc, Weak};

use gpui::prelude::*;
use gpui::{
    div, img, px, rgb, AnyElement, ClickEvent, ClipboardItem, Context, CursorStyle, Font, MouseButton,
    MouseDownEvent, Pixels, Window,
};
use hisyocode_core::{
    agent::location::Location,
    file_view, project_actions, project_files, project_ports,
    session::{Session, Timestamp, Turn, TurnItem},
    session_hooks,
    session_prompts::{self, InjectedPrompt, Prompts},
    subagents::{self, agy},
    terminal::ProjectDirectory,
    thread_details::{self, ArtifactSource},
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

#[path = "hook_panel.rs"]
mod hooks;
use hooks::{Disclosure, HookListItem, HookRow};

#[path = "mcp_panel.rs"]
mod mcp;

#[path = "device_panel.rs"]
mod device_panel;

#[path = "shell_subagents.rs"]
mod shell_subagents;
use shell_subagents::ShellSubagents;

#[path = "development_preview.rs"]
mod development_preview;
pub(super) use development_preview::PreviewField;
use development_preview::{preview_button, DevelopmentPreview};

pub(super) use hisyocode_core::ui_prefs::PanelTab;

const TABS: [(PanelTab, &str); 15] = [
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
    (PanelTab::Devices, "エミュレーター"),
];

#[derive(Default)]
pub(super) struct RightPanel {
    pub(super) address: String,
    pub(super) preview: DevelopmentPreview,
    browser_actions: Vec<(PathBuf, project_actions::ProjectAction)>,
    pub(super) overflow_open: bool,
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
    shell: ShellSubagents,
    filesystems: session_hooks::Filesystems,
    hooks: HookPanel,
    mcp: mcp::McpPanel,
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
    pub(super) fn device_text(&self) -> &str {
        self.devices.text()
    }

    pub(super) fn set_device_text(&mut self, text: String) {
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

#[derive(Default)]
struct Artifacts {
    source: Option<ArtifactQuery>,
    generation: u64,
    job: Option<gpui::Task<()>>,
    rows: Vec<ArtifactRow>,
    rows_generation: u64,
}

struct ArtifactQuery {
    scope: super::file_preview::FileTabScope,
    local_revision: (u64, u64),
    remote_history: Weak<Session>,
    git_revision: u64,
}

impl PartialEq for ArtifactQuery {
    fn eq(&self, other: &Self) -> bool {
        self.scope == other.scope
            && self.local_revision == other.local_revision
            && Weak::ptr_eq(&self.remote_history, &other.remote_history)
            && self.git_revision == other.git_revision
    }
}

struct ArtifactRow {
    index: usize,
    label: String,
    detail: String,
    glyph: Icon,
    path: Option<PathBuf>,
    thumb: Option<PathBuf>,
    git: bool,
}

#[derive(Default)]
struct PromptPanel {
    source: Option<PanelSource<session_prompts::Query>>,
    reader: Option<session_prompts::Reader>,
    checked_at: Option<Instant>,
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

#[derive(Clone, PartialEq, Eq)]
struct AgySource {
    thread_id: String,
    native_id: Option<String>,
    location: Location,
}

#[derive(Default)]
struct AgySubagents {
    source: Option<PanelSource<AgySource>>,
    reader: Option<agy::Reader>,
    children: Vec<agy::Child>,
    worker: Option<std::sync::Arc<agy::WorkerState>>,
    tab: Option<PanelTab>,
    checked_at: Option<Instant>,
    reading: bool,
    error: Option<io::Error>,
}

fn panel_tab_selector(tab: PanelTab, index: usize) -> String {
    match tab {
        PanelTab::Worker => "right-panel-tab-worker".into(),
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

fn load_artifacts(
    session: Option<&Session>, location: Option<Location>, remote: bool,
    git: Option<(ProjectDirectory, Vec<(PathBuf, bool)>)>,
) -> Vec<ArtifactRow> {
    let _span = hisyocode_core::dlog::slow("artifacts.scan");
    let mut rows = Vec::new();
    let mut listed = BTreeSet::new();
    if let Some((session, location)) = session.zip(location) {
        for (index, (path, source)) in thread_details::artifacts(session).into_iter().enumerate() {
            let full = (!remote).then(|| {
                let full = if path.has_root() { path.clone() } else { session.cwd.as_ref()?.join(&path) };
                if full.is_absolute() && full.is_file() {
                    Some(full)
                } else {
                    ProjectDirectory::new(&full, location.clone()).ok()
                        .and_then(|project| project_files::filesystem_root(&project).ok())
                }
            }).flatten();
            if let Some(full) = &full {
                listed.insert(full.clone());
            }
            let detail = path.display().to_string();
            let label = if path.has_root() {
                path.file_name().map_or_else(|| detail.clone(), |name| name.to_string_lossy().into_owned())
            } else {
                project_files::relative_label(&path)
            };
            let glyph = match source {
                ArtifactSource::Change if !file_view::is_image(&path) => Icon::File,
                ArtifactSource::Change | ArtifactSource::Image => Icon::Image,
                ArtifactSource::Attachment => Icon::Download,
            };
            let thumb = full.as_ref().filter(|path| file_view::is_image(path) && path.is_file()).cloned();
            rows.push(ArtifactRow { index, label, detail, glyph, path: full, thumb, git: false });
        }
    }
    if let Some((project, files)) = git {
        if let Ok(root) = project_files::filesystem_root(&project) {
            for (index, (path, deleted)) in files.into_iter().enumerate() {
                if listed.contains(&root.join(&path)) {
                    continue;
                }
                let label = project_files::relative_label(&path);
                rows.push(ArtifactRow {
                    index, detail: label.clone(), label,
                    glyph: if deleted { Icon::X } else { Icon::FileDiff },
                    path: (!deleted).then_some(path), thumb: None, git: true,
                });
            }
        }
    }
    rows
}

impl RootView {
    pub(super) fn sync_right_panel_reveal(&mut self, window: &Window, cx: &mut Context<Self>) {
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

    pub(super) fn sync_right_panel_content(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Keep the current tab's data until the clip reaches zero on close.
        self.sync_session_mcp(cx);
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
        if !self.desktop_services || window.is_window_active() {
            if !self.settings.open && !self.usage_page.open {
                self.sync_browser_ports(cx);
                self.sync_agy_subagents(cx);
                self.sync_shell_subagents(cx);
            }
            self.sync_github(cx);
        }
    }

    pub(super) fn rendered_right_panel_tab(&self) -> Option<PanelTab> {
        self.panel_tab().or(self.right_panel.visible_tab)
    }

    pub(super) fn right_panel_fraction(&self) -> f32 {
        if self.right_panel.reveal_initialized {
            self.right_panel.reveal
        } else if self.panel_tab().is_some() {
            1.
        } else {
            0.
        }
    }

    pub(super) fn render_right_panel_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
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
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }));
        div().flex().items_center().gap(theme::SP_1)
            .child(self.render_side_toggle(cx))
            .child(toggle)
            .into_any_element()
    }

    pub(super) fn render_right_panel(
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
        let available = px(width) - theme::SP_2 * 2. - control - theme::SP_1 - px(1.);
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
                    cx.notify();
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
                    cx.notify();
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
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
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
            PanelTab::Devices => self.render_devices_tab(theme, cx),
            PanelTab::Worker => self.render_agy_worker_tab(theme, cx),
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
                    .child(
                        crate::ui::icon_close_button("right-panel-close", "パネルを閉じる", theme)
                            .debug_selector(|| "right-panel-close".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                if let Some(tab) = root.panel_tab() {
                                    let _ = root.toggle_panel_tab(tab);
                                    root.ensure_focus(cx).focus(window);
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

    pub(super) fn panel_remote_thread(&self) -> Option<RemoteThread> {
        let (remote, thread) = self.panel_remote()?;
        Some(remote.thread_source(thread))
    }

    pub(super) fn panel_remote_agent(&self, source: &RemoteThread) -> Option<RemoteAgent> {
        self.remotes.iter().find(|remote| remote.owns(source)).map(|remote| remote.agent())
    }

    pub(super) fn provider_config_query(&self) -> Option<session_prompts::Query> {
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

    pub(super) fn provider_config_hook_provider(&self) -> Option<session_hooks::Provider> {
        if let Some(session) = self.panel_session() {
            session_hooks::Provider::for_agent(&session.agent)
        } else {
            session_hooks::Provider::for_id(self.composer_provider()?.as_str())
        }
    }

    pub(super) fn provider_config_filesystems(&self) -> session_hooks::Filesystems {
        self.right_panel.filesystems.clone()
    }

    pub(super) fn refresh_provider_config_panels(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn sync_session_hooks(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn panel_turns(&self) -> impl DoubleEndedIterator<Item = (&Turn, &[TurnItem])> {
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

    pub(super) fn thread_context_breakdown(&self) -> Option<&session_prompts::ContextBreakdown> {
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

    pub(super) fn sync_session_prompts(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Prompts) && !self.thread_context_breakdown_visible() {
            return;
        }
        let source = self.prompt_source();
        let interval = if self.panel_tab() == Some(PanelTab::Prompts)
            || self.thread_info_open || self.context_gauge_hovered
        {
            Duration::from_secs(2)
        } else {
            Duration::from_secs(10)
        };
        let remote = match &source {
            Some(PanelSource::Remote(source)) => self.panel_remote_agent(source),
            _ => None,
        };
        let state = &mut self.right_panel.prompts;
        if state.source != source {
            if !state.source.as_ref().zip(source.as_ref()).is_some_and(|(old, new)| old.same_thread(new)) {
                state.data = Prompts::default();
                state.error = false;
            }
            state.source = source.clone();
            state.checked_at = None;
        }
        if state.reading || state.checked_at.is_some_and(|at| at.elapsed() < interval) {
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

    pub(super) fn is_agy_panel_session(&self) -> bool {
        self.panel_session().is_some_and(|session| {
            matches!(session_list::runtime_name(&session.agent), "agy" | "antigravity")
        })
    }

    pub(super) fn agy_plan_for_panel(&self) -> Option<&agy::Handoff> {
        let state = &self.right_panel.agy;
        self.agy_tab()?;
        if !state.source.as_ref()?.same_thread(&self.agy_source()?) { return None; }
        state.worker.as_ref()?.latest_plan.as_ref()
    }

    fn agy_tab(&self) -> Option<PanelTab> {
        let tab = self.panel_tab();
        if matches!(tab, Some(PanelTab::Subagents | PanelTab::Worker | PanelTab::Plan)) {
            tab
        } else {
            self.plan_mode().then_some(PanelTab::Plan)
        }
    }

    fn agy_source(&self) -> Option<PanelSource<AgySource>> {
        if !self.is_agy_panel_session() {
            return None;
        }
        if let Some(remote) = self.panel_remote_thread() {
            return Some(PanelSource::Remote(remote));
        }
        let session = self.panel_session()?;
        let info = self.live.thread_info(&session.id.0);
        Some(PanelSource::Local(AgySource {
            thread_id: session.id.0.clone(),
            native_id: info.and_then(|info| info.native_session_id.clone()),
            location: self.live.session_location(session),
        }))
    }

    pub(super) fn sync_agy_subagents(&mut self, cx: &mut Context<Self>) {
        enum AgyRead {
            Subagents(Vec<agy::Child>),
            Worker(Option<std::sync::Arc<agy::WorkerState>>),
        }

        let tab = self.agy_tab();
        if tab.is_none() {
            return;
        }
        let source = self.agy_source();
        let remote = match &source {
            Some(PanelSource::Remote(source)) => self.panel_remote_agent(source),
            _ => None,
        };
        let state = &mut self.right_panel.agy;
        if state.source.as_ref().zip(source.as_ref()).is_some_and(|(old, new)| old != new && old.same_thread(new)) {
            state.source = source.clone();
            state.reader = None;
            state.checked_at = None;
        }
        if state.source != source {
            *state = AgySubagents {
                source: source.clone(),
                tab,
                reading: state.reading,
                ..Default::default()
            };
        } else if state.tab != tab {
            state.tab = tab;
            state.checked_at = None;
            state.error = None;
        }
        if state.reading || state.checked_at.is_some_and(|at| {
            at.elapsed() < Duration::from_millis(super::REFRESH_TICK_MS)
        }) {
            return;
        }
        let Some(source) = source else { return };
        let home = self.term_base.clone();
        let want_worker = matches!(tab, Some(PanelTab::Worker | PanelTab::Plan));
        let readable = match &source {
            PanelSource::Local(_) => home.is_some(),
            PanelSource::Remote(_) => want_worker,
        };
        if !readable {
            return;
        }
        state.reading = true;
        let reader = state.reader.take();
        let previous_error = state.error.as_ref().map(ToString::to_string);
        cx.spawn(async move |view, cx| {
            let queried = source.clone();
            let (reader, result) = cx.background_executor().spawn(async move {
                let queried = match queried {
                    PanelSource::Remote(query) => {
                        let result = remote.ok_or_else(|| io::Error::other("接続先が見つかりません"))
                            .and_then(|agent| agent.agy_worker(&query.thread))
                            .map(AgyRead::Worker);
                        if let Err(error) = &result {
                            if previous_error.as_deref() != Some(error.to_string().as_str()) {
                                hisyocode_core::dlog::err("remote.agy_worker", &format!("thread={} {error}", query.thread.0));
                            }
                        }
                        return (None, result);
                    }
                    PanelSource::Local(query) => query,
                };
                let home = home.expect("local Antigravity home");
                let opened = match reader {
                    Some(reader) => Ok(Some(reader)),
                    None => {
                        let native_id = agy::conversation_id(&home, &queried.thread_id, queried.native_id);
                        native_id.map(|id| agy::Reader::open(&home, &queried.location, &id)).transpose()
                    }
                };
                let (reader, result) = match opened {
                    Ok(Some(mut reader)) => {
                        let payload = if want_worker {
                            reader.read_worker().map(AgyRead::Worker)
                        } else {
                            reader.read().map(AgyRead::Subagents)
                        };
                        (Some(reader), payload)
                    }
                    Ok(None) => (
                        None,
                        Ok(if want_worker {
                            AgyRead::Worker(None)
                        } else {
                            AgyRead::Subagents(Vec::new())
                        }),
                    ),
                    Err(error) => (None, Err(io::Error::other(error))),
                };
                if let Err(error) = &result {
                    if previous_error.as_deref() != Some(error.to_string().as_str()) {
                        hisyocode_core::dlog::err("agy.subagents.read", &format!("thread={} {error}", queried.thread_id));
                    }
                }
                (reader, result)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel.agy;
                state.reading = false;
                if state.source.as_ref() != Some(&source) {
                    root.notify_right_panel(cx);
                    return;
                }
                state.reader = reader;
                if state.tab != tab {
                    root.sync_agy_subagents(cx);
                    return;
                }
                let first_read = state.checked_at.replace(Instant::now()).is_none();
                match result {
                    Ok(AgyRead::Subagents(children)) => {
                        let recovered = state.error.take().is_some();
                        if state.children != children || first_read || recovered {
                            state.children = children;
                            root.notify_right_panel(cx);
                        }
                    }
                    Ok(AgyRead::Worker(worker)) => {
                        let recovered = state.error.take().is_some();
                        if state.worker != worker || first_read || recovered {
                            state.worker = worker;
                            root.sync_plan_panel();
                            root.notify_right_panel(cx);
                        }
                    }
                    Err(error) => {
                        let changed = first_read
                            || state.error.as_ref().map(ToString::to_string) != Some(error.to_string());
                        state.error = Some(error);
                        if changed {
                            root.notify_right_panel(cx);
                        }
                    }
                }
            });
        }).detach();
    }

    pub(super) fn sync_browser_ports(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Browser) {
            if self.focus == Focus::BrowserAddress {
                self.focus_composer();
            }
            return;
        }
        let project = if !self.new_thread.open {
            self.panel_remote_thread().map(PanelSource::Remote)
        } else {
            None
        }.or_else(|| self.terminal_project().ok().map(PanelSource::Local));
        if self.right_panel.port_project != project {
            self.right_panel.port_project = project.clone();
            self.right_panel.port_read_at = None;
            self.right_panel.ports = Latest::default();
            self.right_panel.browser_actions.clear();
        }
        let Some(project) = project else { return };
        if self.right_panel.port_reading
            || self
                .right_panel
                .port_read_at
                .is_some_and(|at| at.elapsed() < Duration::from_secs(5))
        {
            return;
        }
        self.right_panel.port_reading = true;
        let remote = match &project {
            PanelSource::Remote(source) => self.remotes.iter().find(|remote| remote.owns(source))
                .map(|remote| remote.project_ports(source)),
            PanelSource::Local(_) => None,
        };
        let pids: Vec<_> = match &project {
            PanelSource::Local(project) => self.running_actions.iter()
                .filter(|((cwd, _), _)| cwd.as_deref() == Some(project.cwd.as_path()))
                .map(|(_, child)| child.id())
                .collect(),
            PanelSource::Remote(_) => Vec::new(),
        };
        cx.spawn(async move |view, cx| {
            let queried = project.clone();
            let (ports, actions) = cx
                .background_executor()
                .spawn(async move {
                    let actions = match &queried {
                        PanelSource::Local(project) => project_actions::config_root(project)
                            .map(|cwd| project_actions::load(&cwd).actions.into_iter()
                                .map(|action| (cwd.clone(), action)).collect()),
                        PanelSource::Remote(_) => Ok(Vec::new()),
                    };
                    let ports = match queried {
                        PanelSource::Local(project) => project_ports::listening(&project, &pids).map(|ports| {
                            let name = project_ports::worktree_name(&project);
                            ports.into_iter().map(|port| {
                                let url = name.as_deref()
                                    .map_or_else(|| format!("http://localhost:{port}"), |name| project_ports::named_url(name, port));
                                (port, url)
                            }).collect()
                        }),
                        PanelSource::Remote(_) => remote.ok_or_else(|| "接続先が見つかりません".to_owned())
                            .and_then(|query| query.read()),
                    };
                    (ports, actions)
                })
                .await;
            let _ = view.update(cx, |root, cx| root.accept_browser_ports(&project, ports, actions, cx));
        })
        .detach();
    }

    fn accept_browser_ports(
        &mut self, project: &PanelSource<ProjectDirectory>, ports: Result<BTreeMap<u16, String>, String>,
        actions: Result<Vec<(PathBuf, project_actions::ProjectAction)>, String>, cx: &mut Context<Self>,
    ) {
        let state = &mut self.right_panel;
        state.port_reading = false;
        if state.port_project.as_ref() != Some(project) {
            self.notify_right_panel(cx);
            return;
        }
        state.port_read_at = Some(Instant::now());
        let error = ports.as_ref().err().cloned();
        let mut changed = state.ports.accept(ports);
        if let Some(error) = error.filter(|_| changed) {
            hisyocode_core::dlog::err("project_ports.listen", &error);
        }
        if let Ok(actions) = actions {
            changed |= state.browser_actions != actions;
            state.browser_actions = actions;
        }
        if changed {
            self.notify_right_panel(cx);
        }
    }

    fn open_browser_address(&self) -> Result<(), String> {
        if self.is_open_html_url(&self.right_panel.address) {
            return hisyocode_core::sys::open_url(&self.right_panel.address);
        }
        let url = thread_details::browser_url(&self.right_panel.address)
            .ok_or("http または https の URL を入力")?;
        hisyocode_core::sys::open_url(&url)
    }

    pub(super) fn browser_address_key(&mut self, stroke: &str) -> Option<Result<(), String>> {
        if self.focus != Focus::BrowserAddress
            || self.palette.open
            || self.settings.open
            || self.pending_confirm.is_some()
        {
            return None;
        }
        match stroke {
            "enter" => {
                let url = self.right_panel.address.clone();
                Some(if self.displaying_web_plugin() { self.open_browser_address() }
                    else { self.open_development_preview(&url) })
            }
            "backspace" => {
                self.right_panel.address.pop();
                Some(Ok(()))
            }
            "escape" => {
                self.focus_composer();
                Some(Ok(()))
            }
            _ => None,
        }
    }

    fn render_browser_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let urls = self
            .panel_session()
            .map(thread_details::thread_urls)
            .unwrap_or_default();
        let in_app = !self.displaying_web_plugin();
        let mut rows = panel_scroll("browser-links");
        if in_app && !self.right_panel.browser_actions.is_empty() {
            rows = rows.child(panel_heading(self.label("起動コマンド"), theme));
            for (index, (cwd, action)) in self.right_panel.browser_actions.iter().enumerate() {
                let running = self.running_actions.contains_key(&(Some(cwd.clone()), action.id.clone()));
                let id = action.id.clone();
                rows = rows.child(div().flex().items_center().gap(theme::SP_1)
                    .child(single_line(action.label.clone()).flex_1().min_w_0())
                    .child(preview_button(("preview-action", index), self.label(if running { "停止" } else { "起動" }), true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.toggle_preview_action(id.clone()).err();
                            root.sync_browser_ports(cx);
                            cx.notify();
                        }))));
            }
        }
        let preview_label = in_app.then(|| self.label("プレビュー"));
        rows = rows.when(!urls.is_empty(), |rows| rows.child(panel_heading("会話のリンク", theme)))
            .children(
                urls.into_iter()
                    .enumerate()
                    .map(|(index, url)| {
                        browser_link(
                            ("thread-url", index),
                            format!("browser-thread-url-{index}"),
                            url.clone(),
                            url,
                            preview_label,
                            theme,
                            cx,
                        )
                    })
                    .collect::<Vec<_>>(),
            );
        if self.right_panel.port_project.is_some() {
            let ports = &self.right_panel.ports;
            if ports.error.is_some() {
                rows = rows.child(panel_message("ポートを確認できません", theme).debug_selector(|| "ports-error".into()));
            }
            match &ports.data {
                None if ports.unread() && self.right_panel.port_reading => {
                    rows = rows.child(panel_message("開発サーバーを確認中", theme));
                }
                Some(ports) if !ports.is_empty() => {
                    rows = rows.child(panel_heading("開発サーバー", theme)).children(
                        ports
                            .iter()
                            .map(|(port, url)| {
                                let label = if matches!(self.right_panel.port_project, Some(PanelSource::Remote(_))) {
                                    format!("ポート {port}")
                                } else {
                                    url.clone()
                                };
                                browser_link(
                                    ("dev-port", usize::from(*port)),
                                    format!("browser-local-port-{port}"),
                                    label,
                                    url.clone(),
                                    preview_label,
                                    theme,
                                    cx,
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                }
                _ => {}
            }
        }
        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_2)
                    .mx(theme::SP_3)
                    .my(theme::SP_2)
                    .flex_shrink_0()
                    .child(
                        ui::input_shell("browser-address", self.focus == Focus::BrowserAddress, false, theme)
                            .min_w_0().flex_1().h(theme::CONTROL_H)
                            .px(theme::SP_2).flex().items_center()
                            .child(input_field(
                                &self.text_input,
                                InputField::BrowserAddress,
                                &self.right_panel.address,
                                "URL",
                                cx,
                            ))
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.focus = Focus::BrowserAddress;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })),
                    )
                    .when(in_app, |bar| bar.child(
                        preview_button("browser-preview-address", self.label("プレビュー"), true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                let url = root.right_panel.address.clone();
                                root.last_error = root.open_development_preview(&url).err();
                                cx.notify();
                            })),
                    ))
                    .child(
                        ui::compact_button("browser-open-address", self.label("外部で開く"), ButtonVariant::Secondary, false, true, theme)
                            .tooltip(theme::tooltip("URL を開く"))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.open_browser_address().err();
                                cx.notify();
                            })),
                    ),
            )
            .when(in_app, |panel| panel.child(self.render_browser_controls(theme, cx)))
            .child(if self.preview_visible() { self.render_development_preview(theme, cx) }
                else { rows.into_any_element() })
            .into_any_element()
    }

    fn artifact_query(&self) -> ArtifactQuery {
        let remote = self.panel_remote().and_then(|(remote, thread)| remote.session_ref(thread));
        ArtifactQuery {
            scope: self.file_tab_scope(),
            local_revision: (self.refresh.revision, self.list.detail_revision),
            remote_history: remote.as_ref().map_or_else(Weak::new, Arc::downgrade),
            git_revision: self.project_git.files_revision,
        }
    }

    pub(super) fn sync_artifacts(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Artifacts) {
            return;
        }
        let source = self.artifact_query();
        let artifacts = &mut self.right_panel.artifacts;
        if artifacts.source.as_ref() == Some(&source) {
            return;
        }
        artifacts.generation += 1;
        let generation = artifacts.generation;
        if artifacts.source.as_ref().is_none_or(|old| old.scope != source.scope) {
            artifacts.rows.clear();
        }
        artifacts.source = Some(source);
        let remote = self.terminal_remote();
        let session = if self.new_thread.open {
            None
        } else if let Some((remote, thread)) = self.panel_remote() {
            remote.session_ref(thread)
        } else if self.displaying_web_plugin() {
            self.plugins.context_session.clone()
        } else {
            self.list.selected_snapshot()
        };
        let location = session.as_ref().map(|session| self.live.session_location(session));
        let git = self.project_git.files.data.as_ref()
            .zip(self.project_git.branches.as_ref())
            .and_then(|(files, branches)| {
                let project = self.terminal_project().ok()?;
                let repo = ProjectDirectory::new(&branches.root, project.location).ok()?;
                Some((repo, files.iter().map(|file| (file.path.clone(), file.deleted)).collect()))
            });
        self.right_panel.artifacts.job = Some(cx.spawn(async move |root, cx| {
            let rows = cx.background_executor().spawn(async move {
                load_artifacts(session.as_deref(), location, remote, git)
            }).await;
            let _ = root.update(cx, |root, cx| {
                let artifacts = &mut root.right_panel.artifacts;
                if artifacts.generation != generation {
                    return;
                }
                artifacts.rows = rows;
                artifacts.rows_generation = generation;
                artifacts.job = None;
                root.notify_right_panel(cx);
            });
        }));
    }

    fn current_artifact_rows(&self, generation: u64) -> bool {
        self.panel_tab() == Some(PanelTab::Artifacts)
            && self.right_panel.artifacts.generation == generation
            && self.right_panel.artifacts.source.as_ref() == Some(&self.artifact_query())
    }

    fn render_artifacts_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut list = panel_scroll("thread-artifacts");
        if self.terminal_remote() {
            list = list.child(panel_message("つないだ PC のファイルは未対応", theme));
        }
        let artifacts = &self.right_panel.artifacts;
        let generation = artifacts.rows_generation;
        let mut section = None;
        for row in &artifacts.rows {
            if section != Some(row.git) {
                section = Some(row.git);
                let label = if row.git { "作業ツリーの変更" } else { "成果物" };
                list = list.child(panel_heading(label, theme));
            }
            let id = if row.git { "git-artifact" } else { "thread-artifact" };
            let mut item = artifact_row((id, row.index), row.label.clone(), row.detail.clone(), row.glyph, row.path.is_some(), theme)
                .when_some(row.thumb.clone(), |row, path| {
                    row.child(div().image_cache(crate::ui::file_image_cache(&path)).w_full().h(theme::SP_12 * 2.)
                        .child(img(path).size_full().object_fit(gpui::ObjectFit::Contain)))
                });
            if let Some(path) = row.path.clone() {
                let git = row.git;
                item = item
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if !root.current_artifact_rows(generation) {
                            return;
                        }
                        root.last_error = if git { root.open_diff_file(&path) } else { root.load_file_view(&path) }.err();
                        cx.notify();
                    }));
            }
            list = list.child(item);
        }
        if section.is_none() && !self.terminal_remote() && self.project_git.files.unread()
            && self.project_git.branches.is_some() && self.project_git.reading
        {
            list = list.child(panel_message("確認中…", theme));
        }
        list.into_any_element()
    }

    fn render_subagents_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        use session_list::RowStatus;

        let mut rows = panel_scroll("thread-subagents");
        let Some(parent) = self.panel_session() else {
            return rows.into_any_element();
        };
        let mut children = BTreeMap::new();
        if let Some((remote, _)) = self.panel_remote() {
            for thread in &remote.panel.threads {
                if let Some(child) = remote
                    .session(&thread.thread_id)
                    .filter(|session| session.parent.as_ref() == Some(&parent.id))
                {
                    children.insert(
                        child.id.0.as_str(),
                        (
                            child,
                            remote.key(&thread.thread_id),
                            remote.thread_status(&thread.thread_id),
                        ),
                    );
                }
            }
        } else {
            for child in subagents::children(&self.list.sessions, parent) {
                if hisyocode_core::threads::is_deleted(
                    self.sidebar.store.threads.get(&ThreadKey::of(child)),
                ) {
                    continue;
                }
                children.insert(
                    child.id.0.as_str(),
                    (child, ThreadKey::of(child), self.local_row_status(child)),
                );
            }
        }
        let panel = self.panel_remote().map_or(&self.live, |(remote, _)| &remote.panel);
        let mut known_ids: BTreeSet<_> = children.keys().copied().collect();
        known_ids.extend(children.values().filter_map(|(child, _, _)| {
            panel.thread_info(&child.id.0)?.native_session_id.as_deref()
        }));
        let agy = &self.right_panel.agy;
        let agy_children: Vec<_> = agy.children.iter()
            .filter(|child| known_ids.insert(child.id.as_str()))
            .collect();
        let parent_key = self.panel_key().unwrap_or_else(|| ThreadKey::of(parent));
        let external = self.shell_children(&parent_key);
        let report_children: BTreeMap<_, _> = external.iter()
            .filter_map(|child| Some((child.report_id.as_deref()?, child)))
            .collect();
        let mut linked_ids = BTreeSet::new();
        let stubs = self.history_stubs();
        let reports: Vec<_> = parent.turns.iter().enumerate().flat_map(|(pos, turn)| {
            stubs.and_then(|stubs| stubs.get(&pos)).into_iter().flat_map(|stub| &stub.reports)
                .chain(turn.items.iter().filter_map(|item| match item {
                    TurnItem::ProviderSubagent(report) => Some(report),
                    _ => None,
                }))
        })
            .filter(|report| !known_ids.contains(report.id.as_str()))
            .filter_map(|report| {
                let child = report_children.get(report.id.as_str()).copied();
                child.is_none_or(|child| linked_ids.insert(child.id.as_str()))
                    .then_some((report, child))
            })
            .collect();
        children.retain(|id, (child, _, _)| {
            !linked_ids.contains(id) && !panel.thread_info(&child.id.0)
                .and_then(|info| info.native_session_id.as_deref())
                .is_some_and(|id| linked_ids.contains(id))
        });
        let shell_children: Vec<_> = external.iter()
            .filter(|child| child.report_id.is_none()
                && !linked_ids.contains(child.id.as_str())
                && !known_ids.contains(child.id.as_str()))
            .collect();
        if children.is_empty() && reports.is_empty() && agy_children.is_empty() && shell_children.is_empty() {
            let message = if agy.reading && agy.checked_at.is_none() {
                Some("読み込み中…")
            } else if agy.error.is_some() {
                Some("サブエージェントを読み込めません")
            } else {
                None
            };
            return rows
                .when_some(message, |rows, message| rows.child(panel_message(message, theme)))
                .into_any_element();
        }

        if agy.error.is_some() {
            rows = rows.child(panel_message("サブエージェントを更新できませんでした", theme));
        }
        let elapsed = |status: RowStatus, start: Option<Timestamp>, end: Option<Timestamp>| {
            if let Some(start) = start.filter(|_| status == RowStatus::Running) {
                Some(self.elapsed_label(start, super::live_duration::Format::Japanese))
            } else {
                elapsed_time(start, end).map(|time| div().flex_shrink_0().child(time))
            }
        };
        let mut children: Vec<_> = children.into_values().collect();
        children.sort_by_key(|(child, _, status)| {
            (status.priority(), std::cmp::Reverse(child.updated_at))
        });
        for (index, (child, key, status)) in children.into_iter().enumerate() {
            let latest = child.turns.last();
            let activity = latest
                .into_iter()
                .flat_map(|turn| turn.items.iter().rev())
                .find_map(session_list::item_text)
                .unwrap_or_default();
            rows = rows.child(
                subagent_row(
                    ("child-thread", index),
                    self.presented_title(child),
                    (session_list::runtime_name(&child.agent), &session_list::agent_label(&child.agent)),
                    session_list::status_badge(status, theme),
                    elapsed(
                        status,
                        child.started_at,
                        latest
                            .and_then(|turn| turn.completed_at)
                            .or(child.updated_at),
                    ),
                    &activity,
                    theme,
                )
                .debug_selector(move || format!("child-thread-{index}"))
                .cursor_pointer()
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.select_key(&key);
                    cx.notify();
                })),
            );
        }

        for (index, (report, child)) in reports.into_iter().enumerate() {
            let status = provider_status(report.status);
            let key = (parent_key.clone(), report.id.clone());
            let expanded = child.is_none() && self.right_panel.expanded.contains(&key);
            let activity = child.and_then(|child| child.preview.as_deref()).unwrap_or(&report.summary);
            let title = report.title.as_deref().filter(|title| !title.is_empty()).unwrap_or("サブエージェント");
            let row = subagent_row(
                    ("provider-child", index),
                    title,
                    (session_list::runtime_name(&parent.agent), &session_list::agent_label(&parent.agent)),
                    session_list::status_badge(status, theme),
                    elapsed(status, report.started_at, Some(report.updated_at)),
                    activity,
                    theme,
                )
                .debug_selector(move || format!("provider-child-{index}"))
                .when(expanded && !report.summary.trim().is_empty(), |row| {
                    row.child(
                        div()
                            .debug_selector(move || format!("provider-child-summary-{index}"))
                            .w_full()
                            .min_w_0()
                            .text_color(rgb(theme.fg[1]))
                            .child(report.summary.clone()),
                    )
                });
            rows = rows.child(if let Some(child) = child.cloned() {
                row.cursor_pointer().on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.open_shell_child(child.clone(), cx);
                }))
            } else {
                expandable_panel_row(row, key, cx)
            });
        }
        let parent_running = panel.thread_info(&parent.id.0).is_some_and(|info| matches!(
            info.status,
            hisyocode_core::agent::SessionStatus::Running | hisyocode_core::agent::SessionStatus::WaitingApproval,
        ));
        for child in agy_children {
            let status = provider_status(child.status(self.sidebar.now_ms, parent_running));
            let transcript = &child.transcript;
            let title = [&child.role, &child.type_name].into_iter()
                .map(|label| label.trim()).find(|label| !label.is_empty()).unwrap_or("サブエージェント");
            let model = transcript.model.as_deref().unwrap_or("Antigravity");
            let activity = transcript.items.last().and_then(session_list::item_text).unwrap_or_default();
            let key = (parent_key.clone(), child.id.clone());
            let expanded = self.right_panel.expanded.contains(&key);
            let id = child.id.clone();
            let row = subagent_row(
                gpui::SharedString::from(format!("agy-child-{id}")), title, ("agy", model), session_list::status_badge(status, theme),
                elapsed(status, transcript.started_at, transcript.updated_at), &activity, theme,
            )
            .debug_selector(move || format!("agy-child-{id}"))
            .when(expanded, |row| {
                row.child(agy_subagent_detail(child, self.sidebar.now_ms, theme))
            });
            rows = rows.child(expandable_panel_row(row, key, cx));
        }
        for (index, child) in shell_children.into_iter().enumerate() {
            let status = provider_status(child.status);
            let provider = child.source.provider();
            let label = match child.status {
                subagents::Status::Attention => "失敗",
                _ => status.label(),
            };
            let duration = child.started_at.filter(|_| status == RowStatus::Running || child.finished_at.is_some())
                .and_then(|start| elapsed(status, Some(start), child.finished_at));
            let mut row = subagent_row(
                ("shell-child", index), &child.title,
                (provider, child.model.as_deref().unwrap_or_else(|| crate::live::provider_label(provider))),
                session_list::status_badge_label(status, label, theme),
                duration, child.preview.as_deref().unwrap_or_default(), theme,
            );
            let usage = child.tokens.map(|tokens| format!("{} tokens", hisyocode_core::usage::format_usage_tokens(tokens)));
            let usage = usage.as_deref().into_iter().chain(child.cost.as_deref()).collect::<Vec<_>>().join(" · ");
            if !usage.is_empty() {
                row = row.child(single_line(usage).w_full().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1])));
            }
            let child = child.clone();
            rows = rows.child(row.debug_selector(move || format!("shell-child-{index}"))
                .cursor_pointer()
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| root.open_shell_child(child.clone(), cx))));
        }
        rows.into_any_element()
    }

    fn render_agy_worker_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        use session_list::RowStatus;

        let mut rows = panel_scroll("agy-worker-panel");
        let Some(parent) = self.panel_session() else {
            return rows.into_any_element();
        };
        let agy = &self.right_panel.agy;
        if let Some(link_error) = agy.error.as_ref().and_then(io::Error::get_ref)
            .and_then(|error| error.downcast_ref::<agy::WorkerLogLinkError>())
        {
            let message = match link_error {
                agy::WorkerLogLinkError::OutsideBrain => "記録のリンク先が範囲外",
                agy::WorkerLogLinkError::Broken => "記録のリンク切れ",
            };
            return rows.child(panel_message(message, theme)).into_any_element();
        }
        let Some(worker) = agy.worker.as_ref() else {
            let message = if agy.reading && agy.checked_at.is_none() {
                "読み込み中…"
            } else if agy.error.is_some() {
                "ワーカーの記録を読めません"
            } else {
                "まだ記録がありません"
            };
            return rows.child(panel_message(message, theme)).into_any_element();
        };

        let (info, status) = if let Some((remote, thread)) = self.panel_remote() {
            (remote.panel.thread_info(&thread.0), remote.thread_status(thread))
        } else {
            (self.live.thread_info(&parent.id.0), self.local_row_status(parent))
        };
        let parent_running = info.is_some_and(|info| {
            matches!(
                info.status,
                hisyocode_core::agent::SessionStatus::Running
                    | hisyocode_core::agent::SessionStatus::WaitingApproval
            )
        }) || status == RowStatus::Running;
        let badge_status = if parent_running {
            RowStatus::Running
        } else {
            status
        };
        let parent_key = self.panel_key().unwrap_or_else(|| ThreadKey::of(parent));

        if agy.error.is_some() {
            rows = rows.child(panel_message("ワーカーの記録を更新できません", theme));
        }
        rows = rows.child(worker_summary_card(
            worker,
            parent_running,
            badge_status,
            self.sidebar.now_ms,
            theme,
        ));
        if !worker.checklist.is_empty() {
            rows = rows.child(worker_steps_card(&worker.checklist, theme));
        }
        if !worker.models.is_empty() {
            rows = rows.child(worker_models_card(&worker.models, theme));
        }
        if let Some(plan) = &worker.latest_plan {
            let key = (parent_key.clone(), "worker:plan".into());
            let expanded = self.right_panel.expanded.contains(&key);
            rows = rows.child(expandable_panel_row(
                worker_handoff_card(
                    "agy-worker-plan",
                    "最新の計画",
                    plan,
                    self.sidebar.now_ms,
                    expanded,
                    theme,
                ),
                key,
                cx,
            ));
        }
        if let Some(handback) = &worker.latest_handback {
            let key = (parent_key.clone(), "worker:handback".into());
            let expanded = self.right_panel.expanded.contains(&key);
            rows = rows.child(expandable_panel_row(
                worker_handoff_card(
                    "agy-worker-handback",
                    "差し戻し理由",
                    handback,
                    self.sidebar.now_ms,
                    expanded,
                    theme,
                ),
                key,
                cx,
            ));
        }
        if !worker.runs.is_empty() {
            let mut list = div()
                .id("agy-worker-runs")
                .debug_selector(|| "agy-worker-runs".into())
                .flex_shrink_0()
                .flex()
                .flex_col()
                .gap_1()
                .mt_2()
                .child(panel_heading("動き", theme));
            for run in &worker.runs {
                let key = (parent_key.clone(), format!("worker-run:{}", run.id));
                let expanded = self.right_panel.expanded.contains(&key);
                let id = run.id.clone();
                let row = div()
                    .id(gpui::SharedString::from(format!("agy-worker-run-{id}")))
                    .debug_selector(move || format!("agy-worker-run-{id}"))
                    .w_full()
                    .flex_shrink_0()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .px_2()
                    .py_2()
                    .rounded(crate::theme::R_SM)
                    .hover(|row| row.bg(rgb(theme.bg[2])))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                single_line(worker_role_label(run.role).to_owned())
                                    .font_weight(gpui::FontWeight::SEMIBOLD),
                            )
                            .child(
                                single_line(format!(
                                    "{} · {} ステップ · {}",
                                    run.model,
                                    run.steps,
                                    elapsed_time(run.started_at, run.updated_at).unwrap_or_default(),
                                ))
                                .flex_1()
                                .text_size(crate::theme::TEXT_XS)
                                .text_color(rgb(theme.fg[1])),
                            ),
                    )
                    .when_some(
                        run.actions
                            .last()
                            .or(run.handoff.as_ref())
                            .or(run.note.as_ref()),
                        |row, preview| {
                            row.child(
                                single_line(preview.clone())
                                    .text_size(crate::theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[1])),
                            )
                        },
                    )
                    .when(expanded, |row| row.child(worker_run_detail(run, theme)));
                list = list.child(expandable_panel_row(row, key, cx));
            }
            rows = rows.child(list);
        }
        rows.into_any_element()
    }
}

fn worker_summary_card(
    worker: &agy::WorkerState,
    parent_running: bool,
    badge_status: session_list::RowStatus,
    now: Timestamp,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let phase = match (worker.current_role, parent_running) {
        (Some(agy::WorkerRole::Worker), true) => "ワーカー実行中",
        (Some(agy::WorkerRole::Planner), true) => "プランナー検討中",
        (Some(agy::WorkerRole::Single) | None, true) => "実行中",
        (Some(agy::WorkerRole::Worker), false) => "ワーカー",
        (Some(agy::WorkerRole::Planner), false) => "プランナー",
        (Some(agy::WorkerRole::Single), false) => "単一モデル",
        (None, false) => "待機中",
    };
    let mut step_summary = format!("合計 {} ステップ", worker.total_steps);
    if let Some(model) = &worker.current_model {
        step_summary = format!("{model} · {step_summary}");
    }
    let updated = elapsed_time(worker.updated_at, Some(now)).map(|time| format!("更新 {time}前"));
    let switches = worker.orchestrator.then(|| format!("引き継ぎ {} · 差し戻し {}", worker.handoffs, worker.handbacks));
    let meta = updated.into_iter().chain(switches).collect::<Vec<_>>().join(" · ");
    div()
        .id("agy-worker-summary")
        .debug_selector(|| "agy-worker-summary".into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .mt_1()
        .p_2()
        .rounded(crate::theme::R_SM)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .children(crate::ui::provider_logo("agy", px(14.)))
                .child(
                    single_line(phase)
                        .flex_1()
                        .font_weight(gpui::FontWeight::SEMIBOLD),
                )
                .child(session_list::status_badge(badge_status, theme)),
        )
        .child(
            single_line(step_summary)
                .text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.fg[1])),
        )
        .when(!meta.is_empty(), |card| card.child(
            single_line(meta)
                .text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.fg[2])),
        ))
}

fn worker_steps_card(steps: &[agy::WorkStep], theme: Theme) -> gpui::Stateful<gpui::Div> {
    let done = steps
        .iter()
        .filter(|step| step.status == agy::StepStatus::Done)
        .count();
    let heading_label = format!("ステップ（{done}/{}）", steps.len());
    div()
        .id("agy-worker-steps")
        .debug_selector(|| "agy-worker-steps".into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .mt_2()
        .p_2()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.card))
        .child(
            div()
                .text_size(crate::theme::TEXT_XS)
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(theme.fg[0]))
                .child(heading_label),
        )
        .children(steps.iter().enumerate().map(|(index, step)| {
            let (mark, mark_color, text_color) = match step.status {
                agy::StepStatus::Done => (Some(Icon::Check), theme.success, theme.fg[1]),
                agy::StepStatus::InProgress => (Some(Icon::LoaderCircle), theme.info, theme.fg[0]),
                agy::StepStatus::Failed => (Some(Icon::X), theme.danger, theme.danger),
                agy::StepStatus::Skipped => (Some(Icon::Minus), theme.fg[2], theme.fg[2]),
                agy::StepStatus::Pending => (None, theme.fg[2], theme.fg[1]),
            };
            div()
                .id(("agy-worker-step", index))
                .flex()
                .items_start()
                .gap_2()
                .text_size(crate::theme::TEXT_XS)
                .child(div().size(px(14.)).flex_shrink_0().flex().items_center().justify_center()
                    .when_some(mark, |slot, mark| slot.child(crate::ui::icon(mark, px(14.), mark_color)))
                    .when(mark.is_none(), |slot| slot.child(crate::theme::dot(mark_color))))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .whitespace_normal()
                        .text_color(rgb(text_color))
                        .when(step.status == agy::StepStatus::InProgress, |label| {
                            label.font_weight(gpui::FontWeight::SEMIBOLD)
                        })
                        .child(step.title.clone()),
                )
        }))
}

fn worker_models_card(models: &[agy::ModelStats], theme: Theme) -> gpui::Stateful<gpui::Div> {
    div()
        .id("agy-worker-models")
        .debug_selector(|| "agy-worker-models".into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .mt_2()
        .p_2()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.card))
        .child(
            div()
                .text_size(crate::theme::TEXT_XS)
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(rgb(theme.fg[0]))
                .child("モデル内訳"),
        )
        .children(models.iter().enumerate().map(|(index, stat)| {
            let role = worker_role_label(stat.role);
            let tokens = format!(
                "入力 {} · キャッシュ {} · 出力 {}",
                format_compact_tokens(stat.input_tokens),
                format_compact_tokens(stat.cache_read_tokens),
                format_compact_tokens(stat.output_tokens),
            );
            div()
                .id(("agy-worker-model", index))
                .flex()
                .flex_col()
                .gap_1()
                .py_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_size(crate::theme::TEXT_XS)
                        .child(
                            div()
                                .flex_shrink_0()
                                .px_1()
                                .rounded(crate::theme::R_SM)
                                .bg(rgb(theme.bg[2]))
                                .text_color(rgb(theme.fg[0]))
                                .child(role),
                        )
                        .child(
                            single_line(stat.model.clone())
                                .flex_1()
                                .text_color(rgb(theme.fg[0])),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .text_color(rgb(theme.fg[1]))
                                .child(format!("{} ステップ", stat.steps)),
                        ),
                )
                .child(
                    single_line(tokens)
                        .text_size(crate::theme::TEXT_MICRO)
                        .text_color(rgb(theme.fg[2])),
                )
        }))
}

fn worker_handoff_card(
    id: &'static str,
    title: &'static str,
    handoff: &agy::Handoff,
    now: Timestamp,
    expanded: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let step = handoff.step_index.saturating_add(1);
    let mut meta = format!("ステップ {step}");
    if let Some(at) = handoff.at {
        if let Some(time) = elapsed_time(Some(at), Some(now)) {
            meta.push_str(&format!(" · {time}前"));
        }
    }
    div()
        .id(id)
        .debug_selector(move || id.into())
        .w_full()
        .flex_shrink_0()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .mt_2()
        .p_2()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.card))
        .hover(|card| card.bg(rgb(theme.bg[2])))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_size(crate::theme::TEXT_XS)
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(rgb(theme.fg[0]))
                        .child(title),
                )
                .child(
                    single_line(meta)
                        .flex_1()
                        .text_color(rgb(theme.fg[2])),
                ),
        )
        .when(!expanded, |card| {
            card.child(
                single_line(handoff.text.clone())
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1])),
            )
        })
        .when(expanded, |card| {
            card.child(
                div()
                    .w_full()
                    .min_w_0()
                    .whitespace_normal()
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(handoff.text.clone()),
            )
        })
}

fn worker_run_detail(run: &agy::WorkerRun, theme: Theme) -> gpui::Div {
    let id = run.id.clone();
    div()
        .debug_selector(move || format!("agy-worker-run-detail-{id}"))
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .pt_1()
        .text_size(crate::theme::TEXT_XS)
        .text_color(rgb(theme.fg[1]))
        .when_some(run.handoff.as_ref(), |detail, handoff| {
            detail.child(
                div()
                    .whitespace_normal()
                    .text_color(rgb(theme.fg[0]))
                    .child(format!("引き継ぎ: {handoff}")),
            )
        })
        .when_some(run.note.as_ref(), |detail, note| {
            detail.child(div().whitespace_normal().child(format!("メモ: {note}")))
        })
        .children(run.actions.iter().map(|action| single_line(action.clone())))
}

fn worker_role_label(role: agy::WorkerRole) -> &'static str {
    match role {
        agy::WorkerRole::Planner => "プランナー",
        agy::WorkerRole::Worker => "ワーカー",
        agy::WorkerRole::Single => "モデル",
    }
}

fn format_compact_tokens(count: u64) -> String {
    if count >= 1_000_000 {
        format!("{:.1}M", count as f64 / 1_000_000.0)
    } else if count >= 1_000 {
        format!("{:.1}k", count as f64 / 1_000.0)
    } else {
        count.to_string()
    }
}

fn prompt_heading(id: &'static str, title: impl Into<gpui::SharedString>, theme: Theme) -> gpui::Div {
    ui::section_heading(title, theme).debug_selector(move || id.into())
        .flex_shrink_0().mt(theme::SP_2)
}

fn prompt_row<'a>(
    key: (ThreadKey, String),
    title: String,
    text: impl Iterator<Item = (Option<&'a str>, &'a str)> + Clone,
    selector: &'static str,
    root: &RootView,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Div {
    let open = root.right_panel.expanded.contains(&key);
    let mut blocks = 0;
    let tokens = text.clone().map(|(_, block)| {
        blocks += 1;
        approximate_prompt_tokens(block)
    }).sum();
    let header = crate::ui::button_shell(gpui::SharedString::from(key.1.clone()), ButtonVariant::Ghost, false, true, theme)
        .debug_selector(move || selector.into())
        .w_full().min_w_0().justify_start().gap_1()
        .child(ui::animated_disclosure_icon(open, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
        .child(single_line(title.clone()).min_w_0().flex_1().text_size(crate::theme::TEXT_XS))
        .when(blocks > 0, |header| header.child(prompt_token_label(tokens, theme)))
        .tooltip(crate::theme::tooltip(title));
    let motion_id = gpui::SharedString::from(format!("prompt-content-{}", key.1));
    div().flex().flex_col().flex_shrink_0().min_w_0()
        .child(expandable_panel_row(header, key, cx))
        .when(open, |row| row.child(ui::surface_motion(
            motion_id, panel_row_text(format!("{selector}-text"), theme)
                .children(text.map(|(event, part)| {
                    div().flex().flex_col().min_w_0()
                        .when_some(event, |row, event| row.child(
                            div().debug_selector(|| "prompt-hook-event".into())
                                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                                .child(event.to_owned()),
                        ))
                        .when(blocks > 1, |block| block.child(prompt_token_label(approximate_prompt_tokens(part), theme)))
                        .child(div().min_w_0().child(part.to_owned()))
                })),
            theme::MOTION_BASE, px(0.),
        )))
}

fn approximate_prompt_tokens(text: &str) -> u64 {
    text.len().div_ceil(4) as u64
}

fn prompt_token_label(tokens: u64, theme: Theme) -> gpui::Div {
    div().flex_shrink_0().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
        .child(format!("約 {} トークン", hisyocode_core::usage::format_tokens(tokens)))
}

fn panel_row_text(selector: impl Into<String>, theme: Theme) -> gpui::Div {
    let selector = selector.into();
    div().debug_selector(move || selector)
        .flex().flex_col().gap_2().px_2().pb_2().min_w_0()
        .text_size(crate::theme::TEXT_SM).text_color(rgb(theme.fg[0]))
}

fn provider_status(status: subagents::Status) -> session_list::RowStatus {
    use session_list::{AttentionReason, RowStatus};
    match status {
        subagents::Status::Running => RowStatus::Running,
        subagents::Status::Attention => RowStatus::Attention(AttentionReason::Failure),
        subagents::Status::Completed => RowStatus::Completed,
    }
}

fn expandable_panel_row(
    row: gpui::Stateful<gpui::Div>,
    key: (ThreadKey, String),
    cx: &mut Context<RootView>,
) -> gpui::Stateful<gpui::Div> {
    row.cursor_pointer().on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
        if !root.right_panel.expanded.remove(&key) {
            root.right_panel.expanded.insert(key.clone());
        }
        cx.notify();
    }))
}

fn agy_subagent_detail(child: &agy::Child, now: Timestamp, theme: Theme) -> gpui::Div {
    let transcript = &child.transcript;
    let activity = elapsed_time(transcript.updated_at, Some(now)).map(|time| format!("更新 {time}前"));
    let steps = (transcript.steps > 0).then(|| format!("{} ステップ", transcript.steps));
    let meta = Some(child.type_name.as_str()).filter(|kind| !kind.is_empty()).into_iter()
        .chain(steps.as_deref()).chain(activity.as_deref()).collect::<Vec<_>>().join(" · ");
    let id = child.id.clone();
    div()
        .debug_selector(move || format!("agy-child-detail-{id}"))
        .flex()
        .flex_col()
        .gap_1()
        .min_w_0()
        .text_color(rgb(theme.fg[1]))
        .when(!meta.is_empty(), |detail| detail.child(meta))
        .when(!transcript.task.is_empty(), |detail| detail.child(transcript.task.clone()))
        .children(transcript.items.iter().filter_map(|item| match item {
            TurnItem::OtherTool { name } => Some(format!("ツール · {name}")),
            _ => session_list::item_text(item),
        }))
}

pub(super) fn panel_scroll(id: &'static str) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .flex()
        .flex_col()
        .flex_1()
        .min_h_0()
        .min_w_0()
        .overflow_y_scroll()
        .px(theme::SP_3)
        .pb(theme::SP_2)
}

fn panel_message(text: &'static str, theme: Theme) -> gpui::Div {
    div().py(theme::SP_2).text_size(theme::TEXT_SM).text_color(rgb(theme.fg[2])).child(text)
}

fn panel_heading(text: &'static str, theme: Theme) -> gpui::Div {
    ui::section_heading(text, theme).flex_shrink_0().pt(theme::SP_2).pb(theme::SP_1)
}

fn browser_link(
    id: impl Into<gpui::ElementId>,
    selector: String,
    label: String,
    url: String,
    preview_label: Option<&'static str>,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<gpui::Div> {
    let open = url.clone();
    let copy = url.clone();
    let preview_url = url.clone();
    let item = LinkItem::web(url.clone(), url.clone());
    let row = div().id(id)
        .debug_selector(move || selector.clone())
        .w_full().h(theme::CONTROL_H).flex_shrink_0().flex().items_center().gap(theme::SP_1)
        .child(
            single_line(label)
                .flex_1()
                .text_color(rgb(theme.fg[0]))
                .id("browser-link-url")
                .tooltip(crate::theme::tooltip(url)),
        )
        .when_some(preview_label, |row, label| row.child(
            preview_button("browser-preview", label, true, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root.open_development_preview(&preview_url).err();
                    cx.notify();
                })),
        ))
        .child(
            ui::compact_button("browser-open", "開く", ButtonVariant::Secondary, false, true, theme)
                .tooltip(theme::tooltip("システムブラウザで開く")).on_click(
                cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = hisyocode_core::sys::open_url(&open).err();
                    cx.notify();
                }),
            ),
        )
        .child(
            toolbar_button("browser-copy", "コピー", "URL をコピー", theme).on_click(
                cx.listener(move |root, _: &ClickEvent, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    root.fill.note("URL をコピーしました");
                    cx.notify();
                }),
            ),
        );
    with_link_actions(row, item, false, cx)
}

fn artifact_row(
    id: impl Into<gpui::ElementId>,
    label: String,
    detail: String,
    glyph: Icon,
    enabled: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    ui::menu_row_shell(id, enabled, theme)
        .h_auto().min_h(theme::CONTROL_H)
        .flex_col().items_start()
        .tooltip(theme::tooltip(detail))
        .child(
            div().h(theme::CONTROL_H).flex().items_center().gap(theme::SP_2)
                .child(ui::icon(glyph, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                .child(single_line(label).flex_1().min_w_0().text_color(rgb(theme.fg[0]))),
        )
}

fn subagent_row(
    id: impl Into<gpui::ElementId>,
    title: &str,
    (provider_id, provider_label): (&str, &str),
    badge: gpui::Stateful<gpui::Div>,
    elapsed: Option<gpui::Div>,
    activity: &str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let activity = activity
        .lines()
        .find(|line| !line.trim().is_empty());
    ui::menu_row_shell(id, true, theme)
        .h_auto().min_h(theme::CONTROL_H).min_w_0()
        .flex_col().items_start().justify_center().gap(theme::SP_1)
        .px(theme::SP_2).py(theme::SP_2)
        .child(single_line(title.to_owned()).w_full().text_color(rgb(theme.fg[0])))
        .child(
            div()
                .flex()
                .w_full()
                .items_center()
                .gap(theme::SP_1_5)
                .children(ui::provider_logo(provider_id, theme::SP_2 + theme::SP_1_5))
                .child(
                    div().flex().items_center().min_w_0().whitespace_nowrap()
                        .flex_1()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(single_line(provider_label.to_owned()))
                        .when_some(elapsed, |label, elapsed| label.child(" · ").child(elapsed)),
                )
                .child(badge),
        )
        .when_some(activity, |row, activity| row.child(
            single_line(activity.to_owned())
                .w_full()
                .text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.fg[1])),
        ))
}

fn elapsed_time(start: Option<Timestamp>, end: Option<Timestamp>) -> Option<String> {
    let seconds = end?.saturating_sub(start?) / 1000;
    if seconds == 0 {
        None
    } else if seconds < 60 {
        Some(format!("{seconds}秒"))
    } else if seconds < 3600 {
        let remainder = seconds % 60;
        Some(if remainder == 0 { format!("{}分", seconds / 60) } else {
            format!("{}分{remainder}秒", seconds / 60)
        })
    } else {
        let remainder = (seconds / 60) % 60;
        Some(if remainder == 0 { format!("{}時間", seconds / 3600) } else {
            format!("{}時間{remainder}分", seconds / 3600)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use super::*;
    use crate::root::tests::{session, temp_home};
    use hisyocode_core::{event_replay, session::{AgentKind, TurnStatus}};
    use std::fs;

    const WSL_HOME: &str = "/home/fixture";
    const WSL_PROJECT: &str = "/home/fixture/project";

    fn wsl_session(id: &str) -> Session {
        hisyocode_core::session::from_agent(&hisyocode_core::scan::Agent {
            runtime: "claude".into(),
            session_id: id.into(),
            name: "WSL fixture".into(),
            cwd: WSL_PROJECT.into(),
            path: format!(r"\\wsl.localhost\Ubuntu\home\fixture\.claude\projects\fixture\{id}.jsonl"),
            ..Default::default()
        })
    }

    #[gpui::test]
    fn mcp_tab_lists_servers_the_selected_session_loads(cx: &mut gpui::TestAppContext) {
        let project = tempfile::tempdir().unwrap();
        fs::write(
            project.path().join(".mcp.json"),
            r#"{"mcpServers":{"fixture-server":{"command":"fixture-mcp","args":["--stdio"],"env":{"SECRET":"hidden"}}}}"#,
        ).unwrap();
        let cwd = project.path().to_owned();
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut claude = session("claude", "Claude", TurnStatus::Completed);
            claude.agent = AgentKind::Claude;
            claude.cwd = Some(cwd);
            let mut root = RootView::with_sessions(vec![claude]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Mcp);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            let rows = root.right_panel.mcp.rows();
            let row = rows.iter().find(|row| row.server.name == "fixture-server").unwrap();
            assert_eq!(row.target.as_deref(), Some("fixture-mcp --stdio"));
        });
        assert!(cx.debug_bounds("mcp-server").is_some());
    }

    #[gpui::test]
    fn mcp_tab_renders_cli_servers_with_the_shared_server_row(cx: &mut gpui::TestAppContext) {
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut session = session("opencode", "OpenCode", TurnStatus::Completed);
            session.agent = AgentKind::OpenCode;
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Mcp);
            root.set_cli_mcp_for_test(vec![hisyocode_core::provider_status::CliMcpServer {
                name: "fixture-cli-server".into(),
                transport: Some("stdio".into()),
                target: Some("fixture-mcp --stdio".into()),
                source: Some("project".into()),
                connection: Some(hisyocode_core::agent::McpConnection::Connected),
                status: None,
                error: None,
            }]);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("mcp-server").is_some());
        assert!(cx.debug_bounds("mcp-status").is_some());
    }

    #[gpui::test]
    fn mcp_tab_switches_persist_in_agent_mcp_settings(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::mcp_selection::{Provider, Server, Source};

        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        fs::write(project.path().join(".mcp.json"),
            r#"{"mcpServers":{"fixture-panel":{"command":"fixture-mcp"}}}"#).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut claude = session("claude", "Claude", TurnStatus::Completed);
            claude.agent = AgentKind::Claude;
            claude.cwd = Some(project.path().to_owned());
            let mut root = RootView::with_sessions(vec![claude]);
            root.list.select(0);
            root.start_state_writer(home.path().to_owned());
            root.show_panel_tab(PanelTab::Mcp);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let server = Server { source: Source::Project, name: "fixture-panel".into() };
        for id in ["panel-mcp-Project-fixture-panel", "panel-mcp-connectors"] {
            let click = cx.debug_bounds(id).unwrap().center();
            cx.simulate_click(click, gpui::Modifiers::default());
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        }
        view.read_with(cx, |root, _| {
            assert!(!root.fill.prefs.mcp.enabled(Provider::Claude, &server));
            assert!(root.fill.prefs.mcp.claude_ai);
        });
        let prefs = hisyocode_core::ui_prefs::load(home.path()).mcp;
        assert!(!prefs.enabled(Provider::Claude, &server));
        assert!(prefs.claude_ai);
    }

    #[gpui::test]
    fn hooks_tab_paints_wsl_user_and_project_hooks_when_the_background_read_finishes(
        cx: &mut gpui::TestAppContext,
    ) {
        let host = tempfile::tempdir().unwrap();
        let wsl_root = host.path().join("Ubuntu");
        let user = wsl_root.join("home/fixture");
        let project = user.join("project");
        let user_settings = user.join(".claude/settings.json");
        let project_settings = project.join(".claude/settings.json");
        fs::create_dir_all(user_settings.parent().unwrap()).unwrap();
        fs::create_dir_all(project_settings.parent().unwrap()).unwrap();
        let write_claude_hook = |path: &Path, event: &str, matcher: &str, command: &str| {
            let settings = serde_json::json!({
                "hooks": {(event): [{
                    "matcher": matcher,
                    "hooks": [{"type": "command", "command": command}]
                }]}
            });
            fs::write(path, settings.to_string()).unwrap();
        };
        write_claude_hook(&user_settings, "PreToolUse", "Bash", "fixture-user");
        write_claude_hook(&project_settings, "PostToolUse", "", "fixture-project");
        let codex_home = host.path().join(".codex");
        fs::create_dir_all(&codex_home).unwrap();
        fs::write(codex_home.join("config.toml"), "notify = [\"fixture-codex\"]").unwrap();
        for (base, command) in [(&user, "fixture-cursor-user"), (&project, "fixture-cursor-project")] {
            fs::create_dir_all(base.join(".cursor")).unwrap();
            let hooks = serde_json::json!({"hooks":{"beforeShellExecution":[{"command":command}]}});
            fs::write(base.join(".cursor/hooks.json"), hooks.to_string()).unwrap();
        }

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut codex = session("codex-hooks", "Codex fixture", TurnStatus::Completed);
            codex.agent = AgentKind::Codex;
            codex.cwd = Some(host.path().to_owned());
            let mut root = RootView::with_sessions(vec![wsl_session("wsl-hooks"), codex]);
            root.models.entries.push(hisyocode_core::model_catalog::ModelList {
                provider: "codex".into(),
                location: Location::Native,
                models: vec![hisyocode_core::model_catalog::Model {
                    id: "test".into(),
                    name: "Test".into(),
                    ..Default::default()
                }],
                state: hisyocode_core::model_catalog::ModelState::Ready,
                failure: None,
                fetched_at_ms: None,
            });
            root.term_base = Some(host.path().to_owned());
            root.right_panel.filesystems.remember_wsl("Ubuntu", wsl_root, WSL_HOME);
            root.show_panel_tab(PanelTab::Prompts);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        view.update(cx, |root, cx| {
            root.select_key(&ThreadKey("claude/wsl-hooks".into()));
            root.show_panel_tab(PanelTab::Hooks);
            cx.notify();
        });
        assert!(cx.debug_bounds("session-hook-0").is_none());
        view.read_with(cx, |root, _| assert!(root.right_panel.hooks.reading));
        cx.run_until_parked();
        assert!(cx.debug_bounds("session-hook-0").is_some());
        assert!(cx.debug_bounds("session-hook-1").is_some());
        assert!(cx.debug_bounds("hook-provider-toggle").is_none());
        view.read_with(cx, |root, _| {
            let rows = &root.right_panel.hooks.rows;
            assert_eq!(rows.len(), 2);
            assert_eq!(rows[0].hook.source, user_settings);
            assert_eq!(rows[0].hook.event, "PreToolUse");
            assert_eq!(rows[0].hook.matcher.as_deref(), Some("Bash"));
            assert_eq!(rows[0].hook.action, "fixture-user");
            assert_eq!(rows[1].hook.source, project_settings);
            assert_eq!(rows[1].hook.event, "PostToolUse");
            assert_eq!(rows[1].hook.action, "fixture-project");
        });

        view.update(cx, |root, cx| {
            root.new_thread.open = true;
            root.new_thread.location = Location::Native;
            root.new_thread.cwd = host.path().to_string_lossy().into_owned();
            root.new_thread.provider = Some(hisyocode_core::agent::ProviderId("codex".into()));
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let rows = &root.right_panel.hooks.rows;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].hook.provider, session_hooks::Provider::Codex);
            assert_eq!(rows[0].hook.action, "fixture-codex");
        });

        view.update(cx, |root, cx| {
            root.new_thread.open = false;
            root.new_thread.provider = None;
            root.select_key(&ThreadKey("codex/codex-hooks".into()));
            cx.notify();
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let rows = &root.right_panel.hooks.rows;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].hook.provider, session_hooks::Provider::Codex);
            assert_eq!(rows[0].hook.action, "fixture-codex");
        });
    }

    #[gpui::test]
    fn artifacts_only_apply_for_the_current_thread(cx: &mut gpui::TestAppContext) {
        use super::super::tests::session;
        use hisyocode_core::session::TurnStatus;

        let home = tempfile::tempdir().unwrap();
        let mut first = session("artifact-from", "前のスレッド", TurnStatus::Completed);
        let mut second = session("artifact-to", "次のスレッド", TurnStatus::Completed);
        for (session, name) in [(&mut first, "first.png"), (&mut second, "second.png")] {
            let path = home.path().join(name);
            std::fs::write(&path, "").unwrap();
            session.cwd = Some(home.path().to_path_buf());
            session.turns[0].items.push(TurnItem::Attachment { path });
        }
        let next = ThreadKey::of(&second);
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![first, second]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Artifacts);
            root
        });
        let obsolete = view.update(cx, |root, cx| {
            root.sync_artifacts(cx);
            let generation = root.right_panel.artifacts.generation;
            root.select_key(&next);
            root.show_panel_tab(PanelTab::Artifacts);
            root.sync_artifacts(cx);
            generation
        });
        cx.run_until_parked();
        view.update(cx, |root, _| {
            assert!(!root.current_artifact_rows(obsolete));
            let rows = &root.right_panel.artifacts.rows;
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0].label, "second.png");
            assert_eq!(rows[0].thumb.as_deref(), Some(home.path().join("second.png").as_path()));
        });
    }

    #[gpui::test]
    fn browser_tab_keeps_servers_after_a_failed_read_and_redraws_only_on_changes(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let cwd = folder.path().to_owned();
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut thread = session("ports", "Ports", TurnStatus::Completed);
            thread.cwd = Some(cwd);
            let mut root = RootView::with_sessions(vec![thread]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Browser);
            root.right_panel.port_project = root.terminal_project().ok().map(PanelSource::Local);
            root.right_panel.port_read_at = Some(Instant::now());
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let count = crate::root::root_regions::NotifyCount::watch(&view, cx);
        let accept = |cx: &mut gpui::VisualTestContext, ports: Result<BTreeMap<u16, String>, String>| {
            view.update(cx, |root, cx| {
                let project = root.right_panel.port_project.clone().unwrap();
                root.right_panel.port_read_at = Some(Instant::now());
                root.accept_browser_ports(&project, ports, Ok(Vec::new()), cx);
            });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            count.take()
        };
        let ports = BTreeMap::from([(5173, "http://localhost:5173".to_owned())]);
        assert_eq!(accept(cx, Ok(ports.clone())), (0, 1));
        assert!(cx.debug_bounds("browser-local-port-5173").is_some());
        assert_eq!(accept(cx, Ok(ports.clone())), (0, 0));
        assert_eq!(accept(cx, Err("失敗".into())), (0, 1));
        assert!(cx.debug_bounds("browser-local-port-5173").is_some());
        assert!(cx.debug_bounds("ports-error").is_some());
        assert_eq!(accept(cx, Err("失敗".into())), (0, 0));
        assert_eq!(accept(cx, Ok(ports)), (0, 1));
        view.read_with(cx, |root, _| assert!(root.right_panel.ports.error.is_none()));
    }

    #[gpui::test]
    fn panel_contents_survive_hiding_and_reconnecting_but_not_a_thread_switch(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::session_prompts::{ContextBreakdown, ContextBreakdownSource, ContextCategory};
        let home = tempfile::tempdir().unwrap();
        let mut agy_thread = session("agy", "Antigravity", TurnStatus::Completed);
        agy_thread.agent = AgentKind::Other("agy".into());
        let view = cx.new(|_| {
            let claude = |id: &str| {
                let mut session = session(id, id, TurnStatus::Completed);
                session.agent = AgentKind::Claude;
                session
            };
            let mut root = RootView::with_sessions(vec![claude("one"), claude("two"), agy_thread]);
            root.term_base = Some(home.path().to_owned());
            root.fill.prefs.thread_info.visible = false;
            root.list.select(0);
            root
        });
        view.update(cx, |root, cx| {
            // ホバーを外して載せ直しても、最初の描画から内訳を出す。
            root.context_gauge_hovered = true;
            root.right_panel.prompts.source = root.prompt_source();
            root.right_panel.prompts.checked_at = Some(Instant::now());
            root.right_panel.prompts.data.context_breakdown = Some(ContextBreakdown {
                source: ContextBreakdownSource::Reported,
                categories: vec![ContextCategory { id: "messages".into(), label: "Messages".into(), tokens: 10 }],
                total_tokens: None, window_tokens: None,
            });
            root.sync_session_prompts(cx);
            assert!(root.thread_context_breakdown().is_some());
            root.context_gauge_hovered = false;
            root.sync_session_prompts(cx);
            root.context_gauge_hovered = true;
            assert!(root.thread_context_breakdown().is_some());
            // 接続して native_id が分かっても同じ会話なら残す。
            if let Some(PanelSource::Local(query)) = &mut root.right_panel.prompts.source {
                query.native_id = Some("native".into());
            }
            root.sync_session_prompts(cx);
            assert!(root.thread_context_breakdown().is_some());
            root.list.select(1);
            assert!(root.thread_context_breakdown().is_none());
            root.sync_session_prompts(cx);
            assert!(root.right_panel.prompts.data.context_breakdown.is_none());

            // 成果物の一覧はタブを離れて戻っても残す。
            root.show_panel_tab(PanelTab::Artifacts);
            root.sync_artifacts(cx);
            root.right_panel.artifacts.rows = vec![ArtifactRow {
                index: 0, label: "a.png".into(), detail: String::new(), glyph: Icon::File, path: None, thumb: None, git: false,
            }];
            root.show_panel_tab(PanelTab::Diff);
            root.sync_artifacts(cx);
            root.show_panel_tab(PanelTab::Artifacts);
            root.sync_artifacts(cx);
            assert_eq!(root.right_panel.artifacts.rows.len(), 1);
            root.list.select(0);
            root.sync_artifacts(cx);
            assert!(root.right_panel.artifacts.rows.is_empty());

            // Antigravity の子一覧は接続が始まっても残す。
            root.list.select(2);
            root.show_panel_tab(PanelTab::Subagents);
            root.sync_agy_subagents(cx);
            root.right_panel.agy.children = vec![agy::Child {
                id: "child".into(), role: String::new(), type_name: String::new(), state: String::new(),
                transcript: Default::default(),
            }];
            if let Some(PanelSource::Local(source)) = &mut root.right_panel.agy.source {
                source.native_id = Some("native".into());
            }
            root.sync_agy_subagents(cx);
            assert_eq!(root.right_panel.agy.children.len(), 1);
            root.show_panel_tab(PanelTab::Files);
            root.sync_agy_subagents(cx);
            root.show_panel_tab(PanelTab::Subagents);
            root.sync_agy_subagents(cx);
            assert_eq!(root.right_panel.agy.children.len(), 1);
            root.list.select(0);
            root.sync_agy_subagents(cx);
            assert!(root.right_panel.agy.children.is_empty());
        });
    }

    #[gpui::test]
    fn hooks_stay_listed_after_leaving_and_returning_to_the_tab(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        fs::create_dir_all(home.path().join(".claude")).unwrap();
        fs::write(home.path().join(".claude/settings.json"),
            r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"echo done"}]}]}}"#).unwrap();
        let view = cx.new(|_| {
            let claude = |id: &str| {
                let mut session = session(id, id, TurnStatus::Completed);
                session.agent = AgentKind::Claude;
                session.cwd = None;
                session
            };
            let mut root = RootView::with_sessions(vec![claude("one"), claude("two")]);
            root.term_base = Some(home.path().to_owned());
            root.list.select(0);
            root.show_panel_tab(PanelTab::Hooks);
            root
        });
        view.update(cx, |root, cx| root.sync_session_hooks(cx));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert_eq!(root.right_panel.hooks.rows.len(), 1);
            root.show_panel_tab(PanelTab::Diff);
            root.sync_session_hooks(cx);
            root.show_panel_tab(PanelTab::Hooks);
            root.sync_session_hooks(cx);
            assert_eq!(root.right_panel.hooks.rows.len(), 1);
            // 戻ったときは読み直す。
            assert!(root.right_panel.hooks.reading);
            root.list.select(1);
            root.sync_session_hooks(cx);
            assert!(root.right_panel.hooks.rows.is_empty());
        });
    }

    #[gpui::test]
    fn prompts_tab_renders_and_expands_sections_for_the_selected_thread(cx: &mut gpui::TestAppContext) {
        const ID: &str = "aab13313-1331-4a31-8133-aabbccddeeff";
        let host = tempfile::tempdir().unwrap();
        let wsl_root = host.path().join("Ubuntu");
        let home = wsl_root.join("home/fixture");
        let project = home.join("project");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("CLAUDE.md"), "# Project instructions\nUse the fixture.").unwrap();
        let logs = home.join(".claude/projects/fixture");
        fs::create_dir_all(&logs).unwrap();
        fs::write(logs.join(format!("{ID}.jsonl")), concat!(
            "{\"type\":\"user\",\"timestamp\":\"2026-11-28T12:01:00Z\",\"message\":{\"content\":\"typed question\"}}\n",
            "{\"type\":\"user\",\"isMeta\":true,\"message\":{\"content\":\"injected context\"}}\n",
            "{\"type\":\"attachment\",\"attachment\":{\"type\":\"hook_additional_context\",\"hookEvent\":\"UserPromptSubmit\",\"content\":[\"日本語で答えてください\"]}}\n",
        )).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let other = session("other", "Other", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![wsl_session(ID), other]);
            root.term_base = Some(host.path().to_owned());
            root.right_panel.filesystems.remember_wsl("Ubuntu", wsl_root, WSL_HOME);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Hooks);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Prompts);
            cx.notify();
        });
        assert!(cx.debug_bounds("prompt-instructions").is_none());
        view.read_with(cx, |root, _| assert!(root.right_panel.prompts.reading));
        cx.run_until_parked();
        assert!(cx.debug_bounds("prompt-instructions").is_some());
        assert!(cx.debug_bounds("prompt-turns").is_some());
        for (header, body) in [("prompt-file", "prompt-file-text"), ("prompt-turn", "prompt-turn-text")] {
            assert!(cx.debug_bounds(body).is_none());
            let row = cx.debug_bounds(header).unwrap().center();
            cx.simulate_click(row, gpui::Modifiers::default());
            draw(cx);
            assert!(cx.debug_bounds(body).is_some());
        }
        assert!(cx.debug_bounds("prompt-hook-event").is_some());
        view.read_with(cx, |root, _| {
            assert_eq!(root.right_panel.prompts.data.turns[0].context, [
                InjectedPrompt::Text("injected context".into()),
                InjectedPrompt::Hook(hisyocode_core::session::HookContext {
                    event: "UserPromptSubmit".into(), text: "日本語で答えてください".into(),
                }),
            ]);
        });
        view.update(cx, |root, cx| {
            root.select_key(&ThreadKey("codex/other".into()));
            assert_eq!(root.list.selected_session().unwrap().id.0, "other");
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.panel_tab(), Some(PanelTab::Prompts));
            let data = &root.right_panel.prompts.data;
            assert!(data.instructions.is_empty());
            assert!(data.turns.is_empty());
        });
    }

    #[gpui::test]
    fn shell_child_opens_the_provider_transcript(cx: &mut gpui::TestAppContext) {
        const CHILD: &str = "019d9ae1-9afe-7d92-8d3d-9d372536083a";
        let home = tempfile::tempdir().unwrap();
        let directory = home.path().join(".codex/sessions/2023/11/14");
        fs::create_dir_all(&directory).unwrap();
        let child = directory.join(format!("rollout-2023-11-14T22-13-20-{CHILD}.jsonl"));
        let events = [
            serde_json::json!({"type":"session_meta","timestamp":1700000000001_u64,"payload":{"id":CHILD,"cwd":"/child","source":"exec"}}),
            serde_json::json!({"type":"event_msg","timestamp":1700000000002_u64,"payload":{"type":"user_message","message":"Child prompt"}}),
            serde_json::json!({"type":"event_msg","timestamp":1700000000003_u64,"payload":{"type":"agent_message","message":"Child reply"}}),
        ];
        fs::write(&child, events.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n") + "\n").unwrap();
        fs::write(home.path().join("codex-test-state.txt"), format!("OBSERVATION_ROLLOUT_THREAD_ID={CHILD}\n")).unwrap();
        fs::write(home.path().join("codex-test-done"), "EXIT=0\n").unwrap();

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut parent = session("parent", "Parent", TurnStatus::Completed);
            parent.agent = AgentKind::Claude;
            parent.turns[0].items.push(TurnItem::Command {
                command: "python3 ~/scripts/codex-run.py --work-dir ~ --run-id test".into(),
                context: hisyocode_core::session::CommandContext {
                    started_at: Some(1_700_000_000_000), cwd: None,
                },
                exit_code: Some(0), output: None, end: Default::default(),
            });
            let mut root = RootView::with_sessions(vec![parent]);
            root.term_base = Some(home.path().to_owned());
            root.list.select(0);
            root.show_panel_tab(PanelTab::Subagents);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        let row = cx.debug_bounds("shell-child-0").expect("shell-launched Codex row");
        cx.simulate_click(row.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        draw(cx);
        view.read_with(cx, |root, _| {
            let child = root.list.selected_session().unwrap();
            assert_eq!(child.id.0, CHILD);
            assert!(child.turns.iter().flat_map(|turn| &turn.items).any(|item| {
                matches!(item, TurnItem::AssistantMessage { text } if text == "Child reply")
            }));
        });
    }

    #[gpui::test]
    fn claude_agent_card_shows_latest_activity_and_opens_one_child(cx: &mut gpui::TestAppContext) {
        const NATIVE: &str = "019d9ae1-9afe-7d92-8d3d-9d372536083a";
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join(".claude/projects/-work");
        let directory = project.join(NATIVE).join("subagents");
        fs::create_dir_all(&directory).unwrap();
        fs::write(project.join(format!("{NATIVE}.jsonl")), "").unwrap();
        let transcript = directory.join("agent-explorer.jsonl");
        let records = [
            serde_json::json!({"type":"user","sessionId":NATIVE,"cwd":"/work","isSidechain":true,
                "timestamp":1700000000001_u64,"message":{"role":"user","content":"Inspect the UI"}}),
            serde_json::json!({"type":"assistant","sessionId":NATIVE,"cwd":"/work","isSidechain":true,
                "timestamp":1700000000002_u64,"message":{"role":"assistant","content":[
                    {"type":"text","text":"Checking the UI"},
                    {"type":"tool_use","id":"toolu_bash","name":"Bash","input":{"command":"cargo test -p hisyocode"}},
                ]}}),
        ];
        fs::write(&transcript, format!("{}\n{}\n", records[0], records[1])).unwrap();
        fs::write(transcript.with_extension("meta.json"), r#"{"toolUseId":"toolu_agent"}"#).unwrap();
        event_replay::save_meta(home.path(), &event_replay::ThreadMeta {
            side_session: false, account_profile: None, thread_id: "h-parent".into(), agent: "claude".into(),
            cwd: Some("/work".into()), location: Some(Location::Native), title: None, native_session_id: Some(NATIVE.into()),
            model: None, parent: None,
        }).unwrap();

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut parent = session("h-parent", "Parent", TurnStatus::Running);
            parent.agent = AgentKind::Claude;
            for id in ["toolu_agent", "toolu_missing"] {
                parent.turns[0].items.push(TurnItem::ProviderSubagent(subagents::Report {
                    id: id.into(), title: Some("Inspect UI".into()), status: subagents::Status::Running,
                    summary: "Inspect the UI".into(), started_at: None, updated_at: 1700000000003,
                }));
            }
            let mut root = RootView::with_sessions(vec![parent]);
            root.term_base = Some(home.path().to_owned());
            root.list.select(0);
            root.show_panel_tab(PanelTab::Subagents);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        view.read_with(cx, |root, _| {
            let child = &root.shell_children(&root.panel_key().unwrap())[0];
            assert!(child.preview.as_deref().is_some_and(|text| text.contains("cargo test -p hisyocode")));
        });
        view.update(cx, |root, cx| {
            let mut child = session("agent-explorer", "Existing child", TurnStatus::Running);
            child.agent = AgentKind::Claude;
            child.parent = Some(root.list.selected_session().unwrap().id.clone());
            root.list.open_external(child);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("shell-child-0").is_none());
        assert!(cx.debug_bounds("child-thread-0").is_none());

        let missing = cx.debug_bounds("provider-child-1").expect("unmatched card");
        cx.simulate_click(missing.center(), gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("provider-child-summary-1").is_some());

        let linked = cx.debug_bounds("provider-child-0").expect("matched Claude card");
        cx.simulate_click(linked.center(), gpui::Modifiers::default());
        cx.run_until_parked();
        draw(cx);
        view.read_with(cx, |root, _| {
            let child = root.list.selected_session().unwrap();
            assert_eq!(child.id.0, "agent-explorer");
            assert!(child.turns.iter().flat_map(|turn| &turn.items).any(|item| {
                matches!(item, TurnItem::AssistantMessage { text } if text == "Checking the UI")
            }));
        });
    }

    #[gpui::test]
    fn subagent_rows_keep_their_height_when_the_list_exceeds_the_viewport(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut parent = session("parent", "Parent", TurnStatus::Completed);
            parent.agent = AgentKind::Codex;
            parent.turns[0].items.push(TurnItem::ProviderSubagent(hisyocode_core::subagents::Report {
                id: "provider-child-0".into(),
                title: Some("Subagent with a visible title".into()),
                status: hisyocode_core::subagents::Status::Completed,
                summary: "A preview line that keeps the row multi-line.".into(),
                started_at: Some(1_000),
                updated_at: 121_000,
            }));
            let mut root = RootView::with_sessions(vec![parent]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Subagents);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(420.)));
        let min_row_height = cx.update(|window, _| theme::CONTROL_H.to_pixels(window.rem_size()) * 1.5);
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        draw(cx);
        let one_row_height = cx.debug_bounds("provider-child-0").unwrap().size.height;
        assert!(one_row_height > min_row_height, "one row height: {one_row_height:?}");

        view.update(cx, |root, cx| {
            let items = &mut root.list.sessions[0].turns[0].items;
            for index in 1..20 {
                items.push(TurnItem::ProviderSubagent(hisyocode_core::subagents::Report {
                    id: format!("provider-child-{index}"),
                    title: Some(format!("Subagent {index} with a visible title")),
                    status: hisyocode_core::subagents::Status::Completed,
                    summary: "A preview line that keeps the row multi-line.".into(),
                    started_at: Some(1_000),
                    updated_at: 121_000,
                }));
            }
            cx.notify();
        });
        draw(cx);
        let first_row_height = cx.debug_bounds("provider-child-0").unwrap().size.height;
        let last_row_height = cx.debug_bounds("provider-child-19").unwrap().size.height;
        assert!(first_row_height > min_row_height, "first row height: {first_row_height:?}");
        assert!(last_row_height > min_row_height, "last row height: {last_row_height:?}");
        assert_eq!(first_row_height, one_row_height, "first row after adding 19 rows");
        assert_eq!(last_row_height, one_row_height, "last row after adding 19 rows");
    }

    #[gpui::test]
    fn agy_subagents_load_expand_and_refresh_for_the_selected_thread(cx: &mut gpui::TestAppContext) {
        const PARENT: &str = "11111111-1111-4111-8111-111111111111";
        const CHILD: &str = "22222222-2222-4222-8222-222222222222";
        const ROW: &str = "agy-child-22222222-2222-4222-8222-222222222222";
        const DETAIL: &str = "agy-child-detail-22222222-2222-4222-8222-222222222222";

        let home = temp_home("agy-subagents");
        event_replay::save_meta(&home, &event_replay::ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-parent".into(),
            agent: "agy".into(),
            cwd: None,
            location: Some(Location::Native),
            title: None,
            native_session_id: Some(PARENT.into()),
            model: None,
            parent: None,
        }).unwrap();
        let brain = home.join(".gemini/antigravity-cli/brain");
        let descriptor = brain.join(PARENT).join(format!(".system_generated/subagents/{CHILD}.json"));
        fs::create_dir_all(descriptor.parent().unwrap()).unwrap();
        let set_state = |state: &str| {
            fs::write(&descriptor, serde_json::json!({
                "conversationId": CHILD, "state": state,
                "subagentDescriptor": {"role": "Auditor", "typeName": "research"},
            }).to_string()).unwrap();
        };
        set_state("SUBAGENT_STATE_ALIVE");
        let transcript = brain.join(CHILD).join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(transcript.parent().unwrap()).unwrap();
        fs::write(transcript, concat!(
            "{\"step_index\":0,\"type\":\"SYSTEM_MESSAGE\",\"content\":\"Review fixtures.\"}\n",
            "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-28T00:00:02Z\",\"model\":\"example-model\",\"content\":\"Done.\"}\n",
        )).unwrap();

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut parent = session("h-parent", "Parent", TurnStatus::Running);
            parent.agent = AgentKind::Other("agy".into());
            let other = session("other", "Other", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![parent, other]);
            root.term_base = Some(home.clone());
            root.list.select(0);
            root.show_panel_tab(PanelTab::Subagents);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        assert!(cx.debug_bounds(DETAIL).is_none());
        let row_center = cx.debug_bounds(ROW).unwrap().center();
        cx.simulate_click(row_center, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds(DETAIL).is_some());
        assert_eq!(view.read_with(cx, |root, _| root.right_panel.agy.children[0].status(root.right_panel.agy.children[0].transcript.updated_at.unwrap_or(0), true)), subagents::Status::Running);

        set_state("SUBAGENT_STATE_DEAD");
        view.update(cx, |root, cx| {
            root.right_panel.agy.checked_at = None;
            root.sync_agy_subagents(cx);
        });
        cx.run_until_parked();
        draw(cx);
        assert!(cx.debug_bounds(DETAIL).is_some());
        assert_eq!(view.read_with(cx, |root, _| root.right_panel.agy.children[0].status(root.right_panel.agy.children[0].transcript.updated_at.unwrap_or(0), true)), subagents::Status::Completed);

        view.update(cx, |root, cx| {
            root.select_key(&ThreadKey("codex/other".into()));
            assert_eq!(root.list.selected_session().unwrap().id.0, "other");
            cx.notify();
        });
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(root.right_panel.agy.source.is_none());
            assert!(root.right_panel.agy.children.is_empty());
            assert_eq!(root.panel_tab(), Some(PanelTab::Subagents));
        });
        fs::remove_dir_all(home).unwrap();
    }

    #[gpui::test]
    fn agy_worker_tab_is_visible_only_for_agy_and_shows_orchestrator_progress(
        cx: &mut gpui::TestAppContext,
    ) {
        const PARENT: &str = "44444444-4444-4444-8444-444444444444";

        let home = temp_home("agy-worker");
        event_replay::save_meta(
            &home,
            &event_replay::ThreadMeta {
                side_session: false,
                account_profile: None,
                thread_id: "h-agy-worker".into(),
                agent: "agy".into(),
                cwd: None,
                location: Some(Location::Native),
                title: None,
                native_session_id: Some(PARENT.into()),
                model: None,
                parent: None,
            },
        )
        .unwrap();

        let log = home
            .join(".gemini/antigravity-cli/brain")
            .join(PARENT)
            .join(".system_generated/logs/transcript.jsonl");
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        fs::write(
            &log,
            concat!(
                "{\"step_index\":0,\"type\":\"USER_INPUT\",\"created_at\":\"2026-11-29T10:00:00Z\",\"content\":\"直して\"}\n",
                "{\"step_index\":1,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:02Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"input_tokens\":1200,\"cache_read_tokens\":400,\"output_tokens\":100,\"tool_calls\":[{\"name\":\"read_file\",\"args\":{\"Path\":\"src/main.rs\"}}]}\n",
                "{\"step_index\":2,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:05Z\",\"model\":\"gemini-pro-orchestrator-neon\",\"input_tokens\":300,\"cache_read_tokens\":900,\"output_tokens\":80,\"tool_calls\":[{\"name\":\"exit_plan_mode\",\"args\":{\"plan\":\"右パネルにタブを出す\"}}]}\n",
                "{\"step_index\":3,\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T10:00:10Z\",\"model\":\"gemini-flash-worker-agy\",\"input_tokens\":2500,\"cache_read_tokens\":1000,\"output_tokens\":220,\"content\":\"編集した\",\"tool_calls\":[{\"name\":\"update_steps\",\"args\":{\"steps\":\"[{\\\"status\\\":\\\"done\\\",\\\"title\\\":\\\"調査\\\"},{\\\"status\\\":\\\"in_progress\\\",\\\"title\\\":\\\"テスト\\\"}]\"}},{\"name\":\"edit_file\",\"args\":{\"Path\":\"crates/app-gpui/src/right_panel.rs\"}}]}\n"
            ),
        )
        .unwrap();

        let mut parent = session("h-agy-worker", "Agy Thread", TurnStatus::Running);
        parent.agent = AgentKind::Other("agy".into());
        let agy_key = ThreadKey::of(&parent);
        let other = session("other", "Codex Thread", TurnStatus::Completed);
        let other_key = ThreadKey::of(&other);

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![parent, other]);
            root.term_base = Some(home.clone());
            root.select_key(&other_key);
            root.show_panel_tab(PanelTab::Files);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(gpui::size(px(1200.), px(720.)));
        draw(cx);
        assert!(cx.debug_bounds("right-panel-tab-worker").is_none());
        view.read_with(cx, |root, _| assert!(!root.is_agy_panel_session()));

        view.update(cx, |root, cx| {
            root.select_key(&agy_key);
            cx.notify();
        });
        draw(cx);

        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Subagents);
            root.sync_agy_subagents(cx);
        });
        draw(cx);
        let more = cx.debug_bounds("right-panel-more").unwrap().center();
        cx.simulate_click(more, gpui::Modifiers::default());
        draw(cx);
        let worker_tab = cx
            .debug_bounds("right-panel-tab-worker")
            .expect("worker tab in the overflow menu for agy")
            .center();
        cx.simulate_click(worker_tab, gpui::Modifiers::default());
        draw(cx);
        cx.run_until_parked();
        draw(cx);

        for selector in [
            "agy-worker-summary",
            "agy-worker-steps",
            "agy-worker-models",
            "agy-worker-plan",
            "agy-worker-runs",
            "agy-worker-run-3",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }
        assert!(cx.debug_bounds("agy-worker-run-detail-3").is_none());
        let run_row = cx.debug_bounds("agy-worker-run-3").unwrap().center();
        cx.simulate_click(run_row, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("agy-worker-run-detail-3").is_some());

        view.update(cx, |root, cx| {
            root.select_key(&other_key);
            cx.notify();
        });
        draw(cx);
        cx.simulate_click(worker_tab, gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(!root.is_agy_panel_session());
            assert_eq!(root.panel_tab(), Some(PanelTab::Files));
        });

        view.update(cx, |root, cx| {
            root.select_key(&agy_key);
            cx.notify();
        });
        draw(cx);
        cx.run_until_parked();
        draw(cx);
        assert!(cx.debug_bounds("right-panel-tab-worker").is_some());
        view.read_with(cx, |root, _| {
            assert!(root.is_agy_panel_session());
            assert_eq!(root.panel_tab(), Some(PanelTab::Worker));
        });

        fs::remove_dir_all(home).unwrap();
    }
}
