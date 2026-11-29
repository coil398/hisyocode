//! One project panel for files, diffs and thread details.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use std::sync::{Arc, Weak};

use gpui::prelude::*;
use gpui::{
    div, img, px, rgb, AnyElement, ClickEvent, ClipboardItem, Context, CursorStyle, MouseButton,
    MouseDownEvent,
};
use hisyocode_core::{
    agent::location::Location,
    file_view, project_files, project_ports,
    session::{Session, Timestamp, Turn, TurnItem},
    session_hooks,
    session_prompts::{self, InjectedPrompt, Prompts},
    subagents::{self, agy},
    terminal::ProjectDirectory,
    thread_details::{self, ArtifactSource},
    threads::ThreadKey,
};

use super::link_menu::{with_link_actions, LinkItem};
use super::{
    input_field, toolbar_button, toolbar_button_label, toolbar_button_shell, Focus, InputField,
    RootView, Theme,
};
use crate::{session_list, theme::single_line};
use crate::ui::{icon_button, ButtonVariant, Icon};

#[path = "hook_panel.rs"]
mod hooks;
use hooks::{Disclosure, HookRow};

pub(super) use hisyocode_core::ui_prefs::PanelTab;

const TABS: [(PanelTab, &str); 10] = [
    (PanelTab::Files, "ファイル"),
    (PanelTab::Diff, "差分"),
    (PanelTab::Browser, "ブラウザ"),
    (PanelTab::Artifacts, "アーティファクト"),
    (PanelTab::Subagents, "サブエージェント"),
    (PanelTab::Issue, "Issue"),
    (PanelTab::Pull, "PR"),
    (PanelTab::Actions, "Actions"),
    (PanelTab::Hooks, "フック"),
    (PanelTab::Prompts, "プロンプト"),
];

#[derive(Default)]
pub(super) struct RightPanel {
    pub(super) address: String,
    port_project: Option<ProjectDirectory>,
    port_read_at: Option<Instant>,
    ports: Option<Result<BTreeSet<u16>, String>>,
    port_reading: bool,
    expanded: BTreeSet<(ThreadKey, String)>,
    agy: AgySubagents,
    filesystems: session_hooks::Filesystems,
    hooks: HookPanel,
    prompts: PromptPanel,
    artifacts: Artifacts,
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
    kind: &'static str,
    path: Option<PathBuf>,
    thumb: Option<PathBuf>,
    git: bool,
}

#[derive(Default)]
struct PromptPanel {
    source: Option<session_prompts::Query>,
    reader: Option<session_prompts::Reader>,
    checked_at: Option<Instant>,
    reading: bool,
    data: Prompts,
}

#[derive(Clone, PartialEq, Eq)]
struct HookSource {
    thread: Option<String>,
    provider: session_hooks::Provider,
    location: Location,
    cwd: Option<PathBuf>,
}

#[derive(Default)]
struct HookPanel {
    source: Option<HookSource>,
    reader: Option<session_hooks::Reader>,
    reading: bool,
    rows: Vec<HookRow>,
    toggled: BTreeSet<Disclosure>,
}

#[derive(Clone, PartialEq, Eq)]
struct AgySource {
    thread_id: String,
    native_id: Option<String>,
    location: Location,
}

#[derive(Default)]
struct AgySubagents {
    source: Option<AgySource>,
    reader: Option<agy::Reader>,
    children: Vec<agy::Child>,
    checked_at: Option<Instant>,
    reading: bool,
    error: Option<String>,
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
            let kind = match source {
                ArtifactSource::Change if !file_view::is_image(&path) => "ファイル",
                ArtifactSource::Change | ArtifactSource::Image => "画像",
                ArtifactSource::Attachment => "添付",
            };
            let thumb = full.as_ref().filter(|path| file_view::is_image(path) && path.is_file()).cloned();
            rows.push(ArtifactRow { index, label, detail, kind, path: full, thumb, git: false });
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
                    kind: if deleted { "削除" } else { "Git" },
                    path: (!deleted).then_some(path), thumb: None, git: true,
                });
            }
        }
    }
    rows
}

impl RootView {
    pub(super) fn render_right_panel_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let open = self.panel_tab().is_some();
        let label = if open {
            "右パネルを閉じる"
        } else {
            "右パネルを開く"
        };
        icon_button("right-panel-toggle", Icon::PanelRight, label, ButtonVariant::Ghost, open, true, theme)
            .debug_selector(|| "right-panel-toggle".into())
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.toggle_right_panel();
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn render_right_panel(
        &self,
        tab: PanelTab,
        width: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current();
        let mut tabs = TABS
            .into_iter()
            .enumerate()
            .map(|(index, (item, label))| {
                toolbar_button_shell(("right-panel-tab", index), label, label, theme)
                    .debug_selector(move || format!("right-panel-tab-{index}"))
                    .min_w_0()
                    .px_1()
                    .when(item == tab, |button| {
                        button.bg(rgb(theme.bg[2]))
                            .text_color(rgb(theme.fg[0]))
                    })
                    .child(toolbar_button_label(label).when(item == tab, |label| {
                        label.font_weight(gpui::FontWeight::SEMIBOLD)
                    }))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if root.panel_tab() != Some(item) {
                            root.show_panel_tab(item);
                        }
                        cx.notify();
                    }))
            })
            .collect::<Vec<_>>();
        if self.hermes.enabled() || self.displaying_hermes() || tab == PanelTab::Hermes {
            tabs.push(
                toolbar_button_shell("right-panel-tab-hermes", "Hermes", "Hermes メニュー", theme)
                    .debug_selector(|| "right-panel-tab-hermes".into())
                    .min_w_0()
                    .px_1()
                    .when(tab == PanelTab::Hermes, |button| {
                        button
                            .bg(rgb(theme.bg[2]))
                            .text_color(rgb(theme.fg[0]))
                    })
                    .child(toolbar_button_label("Hermes").when(tab == PanelTab::Hermes, |label| {
                        label.font_weight(gpui::FontWeight::SEMIBOLD)
                    }))
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.open_hermes_panel();
                        cx.notify();
                    })),
            );
        }
        let body = match tab {
            PanelTab::Files => self.render_project_files(cx),
            PanelTab::Diff => self.render_diff_panel(cx),
            PanelTab::Browser => self.render_browser_tab(theme, cx),
            PanelTab::Artifacts => self.render_artifacts_tab(theme, cx),
            PanelTab::Subagents => self.render_subagents_tab(theme, cx),
            PanelTab::Hooks => self.render_hooks_tab(theme, cx),
            PanelTab::Prompts => self.render_prompts_tab(theme, cx),
            PanelTab::Issue | PanelTab::Pull | PanelTab::Actions => self.render_github_tab(tab, theme, cx),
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
            .border_l_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .flex_shrink_0()
                    .min_h(crate::theme::TOPBAR_H)
                    .gap_1()
                    .pl_2()
                    .pr_2()
                    .py_1()
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .flex_1()
                            .min_w_0()
                            .items_center()
                            .gap_1()
                            .children(tabs),
                    )
                    .child(
                        crate::ui::icon_close_button("right-panel-close", theme)
                            .debug_selector(|| "right-panel-close".into())
                            .tooltip(crate::theme::tooltip("パネルを閉じる"))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                if let Some(tab) = root.panel_tab() {
                                    let _ = root.toggle_panel_tab(tab);
                                    cx.notify();
                                }
                            })),
                    ),
            )
            .child(body)
            .child(
                div()
                    .id("right-panel-resize")
                    .debug_selector(|| "right-panel-resize".into())
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(px(5.))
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

    fn panel_session(&self) -> Option<&Session> {
        if self.new_thread.open {
            return None;
        }
        if let Some((remote, thread)) = self.selected_remote() {
            remote.session(thread)
        } else {
            self.list.selected_session()
        }
    }

    fn hook_source(&self) -> Option<HookSource> {
        if self.panel_tab() != Some(PanelTab::Hooks) || self.terminal_remote()
            || self.composer_remote().is_some()
            || self.displaying_hermes() || self.displaying_web_plugin()
        {
            return None;
        }
        if let Some(session) = self.panel_session() {
            let provider = session_hooks::Provider::for_agent(&session.agent)?;
            return Some(HookSource {
                thread: Some(session.id.0.clone()),
                provider,
                location: self.live.session_location(session),
                cwd: session.cwd.clone(),
            });
        }
        let cwd = self.current_workspace().map(|workspace| workspace.folder.as_str())
            .unwrap_or_else(|| self.new_thread.cwd.trim());
        let provider = session_hooks::Provider::for_id(self.composer_provider()?.as_str())?;
        Some(HookSource {
            thread: None,
            provider,
            location: self.composer_location(),
            cwd: (!cwd.is_empty()).then(|| PathBuf::from(cwd)),
        })
    }

    pub(super) fn sync_session_hooks(&mut self, cx: &mut Context<Self>) {
        let source = self.hook_source();
        let state = &mut self.right_panel.hooks;
        if state.source == source {
            return;
        }
        state.rows.clear();
        state.toggled.clear();
        if state.reading {
            // Retry for the current selection once the cache returns.
            state.source = None;
            return;
        }
        state.source = source.clone();
        let Some(source) = source else { return };
        let home = self.term_base.clone();
        let filesystems = self.right_panel.filesystems.clone();
        let mut reader = state.reader.take().unwrap_or_default();
        state.reading = true;
        cx.spawn(async move |view, cx| {
            let query = source.clone();
            let (reader, rows) = cx.background_executor().spawn(async move {
                let home = home.unwrap_or_else(hisyocode_core::sys::home_dir);
                let rows = filesystems.resolve(home, &query.location).map_or_else(Vec::new, |fs| {
                    let rows = reader.read(std::slice::from_ref(&query.provider), &fs, &query.location, query.cwd.as_deref());
                    hooks::prepare_rows(rows, &fs, &query.location, query.cwd.as_deref())
                });
                (reader, rows)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let current = root.hook_source();
                let state = &mut root.right_panel.hooks;
                state.reader = Some(reader);
                state.reading = false;
                if current.as_ref() == Some(&source) {
                    state.source = current;
                    state.rows = rows;
                    root.notify_right_panel(cx);
                } else {
                    root.sync_session_hooks(cx);
                }
            });
        }).detach();
    }

    fn panel_turns(&self) -> impl DoubleEndedIterator<Item = (&Turn, &[TurnItem])> {
        let stubs = self.history_stubs();
        self.panel_session().into_iter().flat_map(move |session| {
            session.turns.iter().enumerate().map(move |(pos, turn)| {
                let items = stubs.and_then(|stubs| stubs.get(&pos))
                    .and_then(|stub| stub.hook_items.as_deref())
                    .unwrap_or(&turn.items);
                (turn, items)
            })
        })
    }

    fn prompt_source(&self) -> Option<session_prompts::Query> {
        if self.panel_tab() != Some(PanelTab::Prompts) || self.selected_remote().is_some()
            || self.displaying_hermes()
        {
            return None;
        }
        let session = self.panel_session()?;
        let info = self.live.thread_info(&session.id.0);
        Some(session_prompts::Query {
            provider: session_prompts::Query::provider(&session.agent)?,
            location: self.live.session_location(session),
            cwd: session.cwd.clone(),
            thread: info.map_or_else(|| session.id.0.clone(), |info| info.thread_id.0.clone()),
            native_id: info.and_then(|info| info.native_session_id.clone()),
        })
    }

    pub(super) fn sync_session_prompts(&mut self, cx: &mut Context<Self>) {
        let source = self.prompt_source();
        let state = &mut self.right_panel.prompts;
        if state.source != source {
            state.source = source.clone();
            state.checked_at = None;
            state.data = Prompts::default();
        }
        if state.reading || state.checked_at.is_some_and(|at| at.elapsed() < Duration::from_secs(2)) {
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
                let home = home.unwrap_or_else(hisyocode_core::sys::home_dir);
                let data = filesystems.resolve(home.clone(), &query.location).map_or_else(
                    Prompts::default,
                    |fs| reader.read(&home, &query, &fs),
                );
                (reader, data)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let current = root.prompt_source();
                let state = &mut root.right_panel.prompts;
                state.reader = Some(reader);
                state.reading = false;
                if current.as_ref() != Some(&source) {
                    root.sync_session_prompts(cx);
                    return;
                }
                state.checked_at = Some(Instant::now());
                if state.data != data {
                    state.data = data;
                    root.notify_right_panel(cx);
                }
            });
        }).detach();
    }

    fn render_prompts_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let mut body = panel_scroll("session-prompts").gap_1();
        let Some(thread) = self.displayed_key() else { return body.into_any_element() };
        let data = &self.right_panel.prompts.data;
        if !data.instructions.is_empty() {
            body = body.child(prompt_heading("prompt-instructions", "指示ファイル", theme));
            for file in data.instructions.iter() {
                let key = (thread.clone(), format!("prompt-file:{}", file.source));
                body = body.child(prompt_row(
                    key, file.source.clone(), std::iter::once((None, file.text.as_ref())),
                    "prompt-file", self, theme, cx,
                ));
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

    fn agy_source(&self) -> Option<AgySource> {
        if self.panel_tab() != Some(PanelTab::Subagents) || self.selected_remote().is_some() {
            return None;
        }
        let session = self.panel_session()?;
        if !matches!(session_list::runtime_name(&session.agent), "agy" | "antigravity") {
            return None;
        }
        let info = self.live.thread_info(&session.id.0);
        Some(AgySource {
            thread_id: session.id.0.clone(),
            native_id: info.and_then(|info| info.native_session_id.clone()),
            location: self.live.session_location(session),
        })
    }

    pub(super) fn sync_agy_subagents(&mut self, cx: &mut Context<Self>) {
        let source = self.agy_source();
        let state = &mut self.right_panel.agy;
        if state.source != source {
            *state = AgySubagents {
                source: source.clone(),
                reading: state.reading,
                ..Default::default()
            };
        }
        if state.reading || state.checked_at.is_some_and(|at| {
            at.elapsed() < Duration::from_millis(super::REFRESH_TICK_MS)
        }) {
            return;
        }
        let (Some(source), Some(home)) = (source, self.term_base.clone()) else { return };
        state.reading = true;
        let reader = state.reader.take();
        let previous_error = state.error.clone();
        cx.spawn(async move |view, cx| {
            let queried = source.clone();
            let (reader, children) = cx.background_executor().spawn(async move {
                let opened = match reader {
                    Some(reader) => Ok(Some(reader)),
                    None => {
                        let native_id = queried.native_id.or_else(|| {
                            hisyocode_core::event_replay::native_session_id(&home, &queried.thread_id)
                        });
                        native_id.map(|id| agy::Reader::open(&home, &queried.location, &id)).transpose()
                    }
                };
                let (reader, children) = match opened {
                    Ok(Some(mut reader)) => {
                        let children = reader.read().map_err(|error| error.to_string());
                        (Some(reader), children)
                    }
                    Ok(None) => (None, Ok(Vec::new())),
                    Err(error) => (None, Err(error)),
                };
                if let Err(error) = &children {
                    if previous_error.as_ref() != Some(error) {
                        hisyocode_core::dlog::err("agy.subagents.read", &format!("thread={} {error}", queried.thread_id));
                    }
                }
                (reader, children)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel.agy;
                state.reading = false;
                if state.source.as_ref() != Some(&source) {
                    cx.notify();
                    return;
                }
                state.reader = reader;
                let first_read = state.checked_at.replace(Instant::now()).is_none();
                match children {
                    Ok(children) => {
                        let recovered = state.error.take().is_some();
                        if state.children != children || first_read || recovered {
                            state.children = children;
                            cx.notify();
                        }
                    }
                    Err(error) => {
                        if first_read || state.error.as_ref() != Some(&error) {
                            cx.notify();
                        }
                        state.error = Some(error);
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
        let project = self.terminal_project().ok();
        if self.right_panel.port_project != project {
            self.right_panel.port_project = project.clone();
            self.right_panel.port_read_at = None;
            self.right_panel.ports = None;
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
        let pids: Vec<_> = self
            .running_actions
            .iter()
            .filter(|((cwd, _), _)| cwd.as_deref() == Some(project.cwd.as_path()))
            .map(|(_, child)| child.id())
            .collect();
        cx.spawn(async move |view, cx| {
            let queried = project.clone();
            let ports = cx
                .background_executor()
                .spawn(async move { project_ports::listening(&queried, &pids) })
                .await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel;
                state.port_reading = false;
                if state.port_project.as_ref() == Some(&project) {
                    if let Err(error) = &ports {
                        if state.ports.as_ref() != Some(&ports) {
                            hisyocode_core::dlog::err("project_ports.listen", error);
                        }
                    }
                    state.port_read_at = Some(Instant::now());
                    state.ports = Some(ports);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn open_browser_address(&self) -> Result<(), String> {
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
            "enter" => Some(self.open_browser_address()),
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
        let mut rows = panel_scroll("browser-links")
            .child(panel_heading("会話のリンク", theme))
            .children(
                urls.into_iter()
                    .enumerate()
                    .map(|(index, url)| {
                        browser_link(
                            ("thread-url", index),
                            format!("browser-thread-url-{index}"),
                            url,
                            theme,
                            cx,
                        )
                    })
                    .collect::<Vec<_>>(),
            )
            .when(!self.terminal_remote(), |rows| rows.child(panel_heading("開発サーバー", theme)));
        if !self.terminal_remote() && self.right_panel.port_project.is_some() {
            match &self.right_panel.ports {
                None if self.right_panel.port_reading => {
                    rows = rows.child(panel_message("確認中…", theme));
                }
                None => {}
                Some(Err(_)) => rows = rows.child(panel_message("ポートを確認できない", theme)),
                Some(Ok(ports)) => {
                    rows = rows.children(
                        ports
                            .iter()
                            .map(|port| {
                                browser_link(
                                    ("local-port", usize::from(*port)),
                                    format!("browser-local-port-{port}"),
                                    format!("http://localhost:{port}"),
                                    theme,
                                    cx,
                                )
                            })
                            .collect::<Vec<_>>(),
                    )
                }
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
                    .gap_1()
                    .mx_2()
                    .mb_2()
                    .flex_shrink_0()
                    .child(
                        div()
                            .id("browser-address")
                            .min_w_0()
                            .flex_1()
                            .px_2()
                            .py_1()
                            .rounded(crate::theme::R_SM)
                            .border_1()
                            .cursor_text()
                            .bg(rgb(theme.card))
                            .border_color(rgb(if self.focus == Focus::BrowserAddress {
                                theme.ring
                            } else {
                                theme.line_strong
                            }))
                            .cursor_text()
                            .child(input_field(
                                &self.text_input,
                                InputField::BrowserAddress,
                                &self.right_panel.address,
                                "ブラウザで開く URL",
                                cx,
                            ))
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.focus = Focus::BrowserAddress;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })),
                    )
                    .child(
                        toolbar_button("browser-open-address", "開く", "URL を開く", theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.open_browser_address().err();
                                cx.notify();
                            })),
                    ),
            )
            .child(rows)
            .into_any_element()
    }

    fn artifact_query(&self) -> ArtifactQuery {
        let remote = self.selected_remote().and_then(|(remote, thread)| remote.session_ref(thread));
        ArtifactQuery {
            scope: self.file_tab_scope(),
            local_revision: (self.refresh.revision, self.list.detail_revision),
            remote_history: remote.as_ref().map_or_else(Weak::new, Arc::downgrade),
            git_revision: self.project_git.files_revision,
        }
    }

    pub(super) fn sync_artifacts(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Artifacts) {
            let artifacts = &mut self.right_panel.artifacts;
            if artifacts.source.take().is_some() {
                artifacts.generation += 1;
                artifacts.job = None;
                artifacts.rows.clear();
            }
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
        } else if let Some((remote, thread)) = self.selected_remote() {
            remote.session_ref(thread)
        } else {
            self.list.selected_snapshot()
        };
        let location = session.as_ref().map(|session| self.live.session_location(session));
        let git = self.project_git.files.as_ref().and_then(|files| files.as_ref().ok())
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
                if !root.current_artifact_rows(generation) {
                    return;
                }
                root.right_panel.artifacts.rows = rows;
                root.right_panel.artifacts.rows_generation = generation;
                root.right_panel.artifacts.job = None;
                cx.notify();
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
                let label = if row.git { "作業ツリーの変更" } else { "スレッドの成果物" };
                list = list.child(panel_heading(label, theme));
            }
            let id = if row.git { "git-artifact" } else { "thread-artifact" };
            let mut item = artifact_row((id, row.index), row.label.clone(), row.detail.clone(), row.kind, theme)
                .when_some(row.thumb.clone(), |row, path| {
                    row.child(img(path).w_full().h(px(96.)).object_fit(gpui::ObjectFit::Contain))
                });
            if let Some(path) = row.path.clone() {
                let git = row.git;
                item = item.cursor_pointer().hover(|row| row.bg(rgb(theme.bg[2])))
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
        if section.is_none() && !self.terminal_remote() && self.project_git.files.is_none()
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
        if let Some((remote, _)) = self.selected_remote() {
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
        let panel = self.selected_remote().map_or(&self.live, |(remote, _)| &remote.panel);
        let mut known_ids: BTreeSet<_> = children.keys().copied().collect();
        known_ids.extend(children.values().filter_map(|(child, _, _)| {
            panel.thread_info(&child.id.0)?.native_session_id.as_deref()
        }));
        let agy = &self.right_panel.agy;
        let agy_children: Vec<_> = agy.children.iter()
            .filter(|child| known_ids.insert(child.id.as_str()))
            .collect();
        let stubs = self.history_stubs();
        let reports: Vec<_> = parent.turns.iter().enumerate().flat_map(|(pos, turn)| {
            stubs.and_then(|stubs| stubs.get(&pos)).into_iter().flat_map(|stub| &stub.reports)
                .chain(turn.items.iter().filter_map(|item| match item {
                    TurnItem::ProviderSubagent(report) => Some(report),
                    _ => None,
                }))
        })
            .filter(|report| !known_ids.contains(report.id.as_str()))
            .collect();
        if children.is_empty() && reports.is_empty() && agy_children.is_empty() {
            let message = if agy.reading && agy.checked_at.is_none() {
                Some("読み込み中…")
            } else if agy.error.is_some() {
                Some("サブエージェントを読み込めない")
            } else {
                None
            };
            return rows
                .when_some(message, |rows, message| rows.child(panel_message(message, theme)))
                .into_any_element();
        }

        let elapsed = |status: RowStatus, start: Option<Timestamp>, end: Option<Timestamp>| {
            if let Some(start) = start.filter(|_| status == RowStatus::Running) {
                self.elapsed_label(start, super::live_duration::Format::Japanese)
            } else {
                div().flex_shrink_0().child(elapsed_time(start, end))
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
                    status,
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

        let parent_key = self.displayed_key().unwrap_or_else(|| ThreadKey::of(parent));
        for (index, report) in reports.into_iter().enumerate() {
            let status = provider_status(report.status);
            let key = (parent_key.clone(), report.id.clone());
            let expanded = self.right_panel.expanded.contains(&key);
            let title = report.title.as_deref().unwrap_or(&report.id);
            let row = subagent_row(
                    ("provider-child", index),
                    title,
                    (session_list::runtime_name(&parent.agent), &session_list::agent_label(&parent.agent)),
                    status,
                    elapsed(status, report.started_at, Some(report.updated_at)),
                    &report.summary,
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
            rows = rows.child(expandable_panel_row(row, key, cx));
        }
        let parent_running = panel.thread_info(&parent.id.0).is_some_and(|info| matches!(
            info.status,
            hisyocode_core::agent::SessionStatus::Running | hisyocode_core::agent::SessionStatus::WaitingApproval,
        ));
        for child in agy_children {
            let status = provider_status(child.status(self.sidebar.now_ms, parent_running));
            let transcript = &child.transcript;
            let title = [&child.role, &child.type_name, &child.id].into_iter()
                .map(|label| label.trim()).find(|label| !label.is_empty()).unwrap_or(&child.id);
            let model = transcript.model.as_deref().unwrap_or("Antigravity");
            let activity = transcript.items.last().and_then(session_list::item_text).unwrap_or_default();
            let key = (parent_key.clone(), child.id.clone());
            let expanded = self.right_panel.expanded.contains(&key);
            let id = child.id.clone();
            let row = subagent_row(
                gpui::SharedString::from(format!("agy-child-{id}")), title, ("agy", model), status,
                elapsed(status, transcript.started_at, transcript.updated_at), &activity, theme,
            )
            .debug_selector(move || format!("agy-child-{id}"))
            .when(expanded, |row| {
                row.child(agy_subagent_detail(child, self.sidebar.now_ms, theme))
            });
            rows = rows.child(expandable_panel_row(row, key, cx));
        }
        rows.into_any_element()
    }
}

fn prompt_heading(id: &'static str, title: impl Into<gpui::SharedString>, theme: Theme) -> gpui::Div {
    div().debug_selector(move || id.into())
        .flex_shrink_0().mt_2().text_size(crate::theme::TEXT_XS)
        .font_weight(gpui::FontWeight::SEMIBOLD).text_color(rgb(theme.fg[1]))
        .child(title.into())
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
    let icon = if open { Icon::ChevronDown } else { Icon::ChevronRight };
    let mut blocks = 0;
    let tokens = text.clone().map(|(_, block)| {
        blocks += 1;
        approximate_prompt_tokens(block)
    }).sum();
    let header = crate::ui::button_shell(gpui::SharedString::from(key.1.clone()), ButtonVariant::Ghost, false, true, theme)
        .debug_selector(move || selector.into())
        .w_full().min_w_0().justify_start().gap_1()
        .child(crate::ui::icon(icon, px(12.), theme.fg[1]).flex_shrink_0())
        .child(single_line(title.clone()).min_w_0().flex_1().text_size(crate::theme::TEXT_XS))
        .when(blocks > 0, |header| header.child(prompt_token_label(tokens, theme)))
        .tooltip(crate::theme::tooltip(title));
    div().flex().flex_col().flex_shrink_0().min_w_0()
        .child(expandable_panel_row(header, key, cx))
        .when(open, |row| row.child(
            panel_row_text(format!("{selector}-text"), theme)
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
        ))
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
    let activity = transcript.updated_at.map_or_else(|| "最終更新 不明".into(), |at| {
        format!("最終更新 {}前", elapsed_time(Some(at), Some(now)))
    });
    let id = child.id.clone();
    div()
        .debug_selector(move || format!("agy-child-detail-{id}"))
        .flex()
        .flex_col()
        .gap_1()
        .min_w_0()
        .text_color(rgb(theme.fg[1]))
        .child(format!("{} · {} ステップ · {activity}", child.type_name, transcript.steps))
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
        .px_2()
        .pb_2()
}

fn panel_message(text: &'static str, theme: Theme) -> gpui::Div {
    div()
        .px_2()
        .py_2()
        .text_size(crate::theme::TEXT_XS)
        .text_color(rgb(theme.fg[1]))
        .child(text)
}

fn panel_heading(text: &'static str, theme: Theme) -> gpui::Div {
    panel_message(text, theme).font_weight(gpui::FontWeight::SEMIBOLD)
}

fn browser_link(
    id: impl Into<gpui::ElementId>,
    selector: String,
    url: String,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<gpui::Div> {
    let open = url.clone();
    let copy = url.clone();
    let item = LinkItem::web(url.clone(), url.clone());
    let row = div()
        .id(id)
        .debug_selector(move || selector.clone())
        .w_full()
        .flex()
        .items_center()
        .gap_1()
        .px_2()
        .py_1()
        .rounded(crate::theme::R_SM)
        .cursor_pointer()
        .hover(|style| style.bg(rgb(theme.bg[2])))
        .child(
            single_line(url.clone())
                .flex_1()
                .text_color(rgb(theme.accent))
                .id("browser-link-url")
                .tooltip(crate::theme::tooltip(url)),
        )
        .child(
            toolbar_button("browser-open", "開く", "システムブラウザで開く", theme).on_click(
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
                    root.fill.note("URL をコピーした");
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
    kind: &'static str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .w_full()
        .flex()
        .flex_col()
        .gap_1()
        .px_2()
        .py_1()
        .rounded(crate::theme::R_SM)
        .tooltip(crate::theme::tooltip(detail))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .child(single_line(label).flex_1())
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(kind),
                ),
        )
}

fn subagent_row(
    id: impl Into<gpui::ElementId>,
    title: &str,
    (provider_id, provider_label): (&str, &str),
    status: session_list::RowStatus,
    elapsed: gpui::Div,
    activity: &str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let activity = activity
        .lines()
        .find(|line| !line.trim().is_empty());
    div()
        .id(id)
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .px_2()
        .py_2()
        .rounded(crate::theme::R_SM)
        .hover(|row| row.bg(rgb(theme.bg[2])))
        .child(single_line(title.to_owned()).font_weight(gpui::FontWeight::SEMIBOLD))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .children(crate::ui::provider_logo(provider_id, px(14.)))
                .child(
                    div().flex().items_center().min_w_0().gap_1()
                        .flex_1()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(single_line(provider_label.to_owned()))
                        .child("·")
                        .child(elapsed),
                )
                .child(session_list::status_badge(status, theme)),
        )
        .when_some(activity, |row, activity| row.child(
            single_line(activity.to_owned())
                .text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.fg[1])),
        ))
}

fn elapsed_time(start: Option<Timestamp>, end: Option<Timestamp>) -> String {
    let Some(seconds) = start
        .zip(end)
        .map(|(start, end)| end.saturating_sub(start) / 1000)
    else {
        return "経過不明".into();
    };
    if seconds < 60 {
        format!("{seconds}秒")
    } else if seconds < 3600 {
        format!("{}分{}秒", seconds / 60, seconds % 60)
    } else {
        format!("{}時間{}分", seconds / 3600, (seconds / 60) % 60)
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
    fn agy_subagents_load_expand_and_refresh_for_the_selected_thread(cx: &mut gpui::TestAppContext) {
        const PARENT: &str = "11111111-1111-4111-8111-111111111111";
        const CHILD: &str = "22222222-2222-4222-8222-222222222222";
        const ROW: &str = "agy-child-22222222-2222-4222-8222-222222222222";
        const DETAIL: &str = "agy-child-detail-22222222-2222-4222-8222-222222222222";

        let home = temp_home("agy-subagents");
        event_replay::save_meta(&home, &event_replay::ThreadMeta {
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
}
