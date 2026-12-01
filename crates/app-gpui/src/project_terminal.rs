use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, outline, point, px, rgb, size, App, Bounds, ClickEvent, Context, CursorStyle,
    FontFeatures, FontStyle, FontWeight, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels,
    Point, ScrollWheelEvent, StrikethroughStyle, TextRun, UnderlineStyle, Window,
};
use hisyocode_core::agent::location::{HostOs, Location};
use hisyocode_core::terminal::{
    spawn_shell, ProjectDirectory, ProjectTerminal, TerminalCursorShape, TerminalFlags,
};
use hisyocode_server::agent_rpc::RemoteDirectory;
use serde::{Deserialize, Serialize};

use super::terminal_worker::{self, Backend, Command, Event, Frame, Grid, Handle, Message, Started, Target};
use super::{terminal_input_field, Focus, InputField, RootView};
use crate::remote::RemoteAgent;
use crate::theme::{CONTROL_H, TEXT_XS, Theme, text_units};

const MIN_HEIGHT: f32 = 112.;
const ROW_HEIGHT: gpui::Rems = text_units(18.);
const RESIZE_HANDLE_HEIGHT: f32 = 6.;
const OUTPUT_PADDING: f32 = 8.;

#[derive(Clone, PartialEq, Eq)]
pub(super) enum ProjectTarget {
    Local(ProjectDirectory),
    Remote { host: String, directory: RemoteDirectory, agent: RemoteAgent },
}

impl ProjectTarget {
    fn key(&self) -> String {
        match self {
            Self::Local(project) => project.key(),
            Self::Remote { host, directory, .. } => {
                let location = match &directory.location {
                    Location::Native => "native".to_owned(),
                    Location::Wsl { distro } => format!("wsl:{}", distro.to_ascii_lowercase()),
                };
                format!("remote:{host}:{location}:{}", directory.cwd.display())
            }
        }
    }
}

#[derive(Clone, Copy, Serialize, Deserialize)]
struct PanelPrefs {
    height: f32,
}

impl Default for PanelPrefs {
    fn default() -> Self {
        Self {
            height: 240.,
        }
    }
}

#[derive(Default)]
pub(super) struct ProjectTerminals {
    projects: BTreeMap<String, Panel>,
    drag: Option<(String, Pixels, f32)>,
    closing: BTreeSet<usize>,
}

#[derive(Default)]
struct Panel {
    open: bool,
    prefs: PanelPrefs,
    tabs: Vec<Tab>,
    active: usize,
}

struct Tab {
    id: usize,
    title: String,
    worker: Handle,
    grid: Grid,
    starting: Option<TabStart>,
    colors: Option<(u32, u32)>,
    selecting: bool,
    wheel_pixels: f32,
    size: Option<(gpui::Size<Pixels>, Pixels)>,
}

struct TabStart {
    active: Option<usize>,
    open: bool,
    focus: Focus,
}

impl Panel {
    fn push(&mut self, id: usize, worker: Handle, title: String, starting: Option<TabStart>) {
        self.tabs.push(Tab {
            id,
            title,
            worker,
            grid: Grid::default(),
            starting,
            colors: None,
            selecting: false,
            wheel_pixels: 0.,
            size: None,
        });
        self.active = self.tabs.len() - 1;
        self.open = true;
    }

    fn remove(&mut self, index: usize) -> Tab {
        let tab = self.tabs.remove(index);
        self.active =
            (self.active - usize::from(index < self.active)).min(self.tabs.len().saturating_sub(1));
        self.open = self.open && !self.tabs.is_empty();
        tab
    }
}

pub(crate) struct LoginTerminal {
    pub(super) id: usize,
    pub(super) worker: Handle,
    pub(crate) lines: Vec<gpui::SharedString>,
}

impl LoginTerminal {
    pub(super) fn new(id: usize, worker: Handle) -> Self {
        Self { id, worker, lines: Vec::new() }
    }
}

pub(super) struct PendingLogin {
    pub terminal: LoginTerminal,
    pub previous_focus: Focus,
    pub palette_query: Option<String>,
}

#[derive(PartialEq, Eq)]
pub(super) struct CitationDestination {
    thread: Option<hisyocode_core::threads::ThreadKey>,
    remote: Option<(String, super::ThreadId)>,
    fresh: bool,
    project: Option<String>,
}

impl ProjectTerminals {
    pub(super) fn load(home: &Path) -> Self {
        let path = home.join(".hisyocode/project-terminals.json");
        let prefs = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<BTreeMap<String, PanelPrefs>>(&bytes).ok())
            .unwrap_or_default();
        Self {
            projects: prefs
                .into_iter()
                .map(|(key, prefs)| {
                    (
                        key,
                        Panel {
                            prefs,
                            ..Panel::default()
                        },
                    )
                })
                .collect(),
            ..Self::default()
        }
    }

    fn preferences(&self) -> BTreeMap<String, PanelPrefs> {
        self.projects.iter().map(|(key, panel)| (key.clone(), panel.prefs)).collect()
    }

    #[cfg(test)]
    fn save(&self, home: &Path) -> Result<(), String> {
        Self::save_preferences(home, &self.preferences())
    }

    fn save_preferences(home: &Path, prefs: &BTreeMap<String, PanelPrefs>) -> Result<(), String> {
        let dir = home.join(".hisyocode");
        let bytes = serde_json::to_vec(prefs).map_err(|err| err.to_string())?;
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let tmp = dir.join(format!(".project-terminals-{}.tmp", std::process::id()));
        std::fs::write(&tmp, bytes).map_err(|err| err.to_string())?;
        std::fs::rename(tmp, dir.join("project-terminals.json")).map_err(|err| err.to_string())
    }
}

impl RootView {
    pub(super) fn terminal_remote(&self) -> bool {
        if self.new_thread.open {
            self.new_thread.remote.is_some()
        } else if self.displaying_web_plugin() {
            self.plugins.context_remote.is_some()
        } else {
            self.remote_selected.is_some()
        }
    }

    pub(super) fn terminal_project(&self) -> Result<ProjectDirectory, String> {
        if self.terminal_remote() {
            return Err("この PC のフォルダを選ぶ".into());
        }
        if self.displaying_web_plugin() {
            if let Some(project) = &self.plugins.context_project {
                return Ok(project.clone());
            }
        }
        let cwd = if let Some(workspace) = self.current_workspace() {
            Some(Path::new(&workspace.folder))
        } else if self.new_thread.open {
            Some(Path::new(self.new_thread.cwd.trim()))
        } else {
            self.list
                .selected_session()
                .and_then(|session| session.cwd.as_deref())
        }
        .ok_or("フォルダを選ぶ")?;
        Self::local_project(cwd, self.composer_location())
    }

    pub(super) fn project_target(&self) -> Result<ProjectTarget, String> {
        if !self.terminal_remote() {
            return self.terminal_project().map(ProjectTarget::Local);
        }
        let (host, thread) = if self.new_thread.open {
            (self.new_thread.remote.as_ref(), None)
        } else {
            let selected = if self.displaying_web_plugin() {
                &self.plugins.context_remote
            } else {
                &self.remote_selected
            };
            (selected.as_ref().map(|(host, _)| host), selected.as_ref().map(|(_, thread)| thread))
        };
        let remote = host.and_then(|id| self.remotes.iter().find(|remote| &remote.remote.id == id))
            .ok_or("つないだ PC が見つからない")?;
        let workspace = if let Some(thread) = thread {
            self.workspace_for_key(&remote.key(thread))
        } else {
            self.current_workspace()
        };
        let (cwd, location) = if let Some(workspace) = workspace.filter(|ws| ws.remote.as_ref() == host) {
            (Path::new(&workspace.folder), workspace.location.clone())
        } else if let Some(thread) = thread {
            let session = remote.session(thread).ok_or("スレッドが見つからない")?;
            (session.cwd.as_deref().ok_or("フォルダを選ぶ")?, remote.panel.session_location(session))
        } else {
            (Path::new(self.new_thread.cwd.trim()), self.new_thread.location.clone())
        };
        if cwd.as_os_str().is_empty() {
            return Err("フォルダを選ぶ".into());
        }
        Ok(ProjectTarget::Remote {
            host: remote.remote.id.clone(),
            directory: RemoteDirectory { cwd: cwd.to_owned(), location },
            agent: remote.agent(),
        })
    }

    pub(super) fn local_project(cwd: &Path, location: Location) -> Result<ProjectDirectory, String> {
        #[cfg(unix)]
        let location = match (location, std::env::var("WSL_DISTRO_NAME")) {
            (Location::Native, Ok(distro))
                if cwd.is_absolute()
                    && hisyocode_core::agent::location::unc_linux(&cwd.to_string_lossy())
                        .is_none() =>
            {
                Location::Wsl { distro }
            }
            (location, _) => location,
        };
        ProjectDirectory::new(cwd, location)
    }

    fn visible_project_terminal(&self) -> Option<(&Panel, &Tab)> {
        if self.displaying_web_plugin() {
            return None;
        }
        let key = self.project_target().ok()?.key();
        let panel = self.project_terminals.projects.get(&key)?;
        if !panel.open {
            return None;
        }
        Some((panel, panel.tabs.get(panel.active)?))
    }

    pub(crate) fn project_terminal_open(&self) -> bool {
        self.visible_project_terminal().is_some()
    }

    fn visible_project_tab_mut(&mut self) -> Option<&mut Tab> {
        let key = self.project_target().ok()?.key();
        let panel = self.project_terminals.projects.get_mut(&key)?;
        if !panel.open {
            return None;
        }
        panel.tabs.get_mut(panel.active)
    }

    pub(crate) fn active_login_terminal_ref(&self) -> Option<&LoginTerminal> {
        self.pending_login.as_ref().map(|pending| &pending.terminal)
            .or_else(|| self.active_login_terminal.as_ref().and_then(|key| self.login_terminals.get(key)))
    }

    fn active_login_terminal_mut(&mut self) -> Option<&mut LoginTerminal> {
        if let Some(pending) = &mut self.pending_login {
            return Some(&mut pending.terminal);
        }
        self.active_login_terminal.as_ref().and_then(|key| self.login_terminals.get_mut(key))
    }

    pub(super) fn terminal_input_focused(&self) -> bool {
        self.pending_confirm.is_none() && self.input_target() == Some(InputField::Terminal)
    }

    fn input_terminal(&self) -> Option<&Handle> {
        if self.focus == Focus::LoginTerminal {
            self.active_login_terminal_ref().map(|terminal| &terminal.worker)
        } else {
            self.visible_project_terminal().map(|(_, tab)| &tab.worker)
        }
    }

    pub(super) fn write_terminal_key(&mut self, key: &str) -> Result<(), String> {
        let bytes = terminal_key(key, false).ok_or("unbound")?;
        if let Some(worker) = self.input_terminal() {
            worker.send(Command::Key(bytes));
        }
        Ok(())
    }

    pub(super) fn write_terminal_input(&mut self, bytes: &[u8]) {
        if let Some(worker) = self.input_terminal() {
            worker.send(Command::Write(bytes.to_vec()));
        }
    }

    pub(super) fn paste_project_terminal(&mut self, text: String) {
        if let Some((_, tab)) = self.visible_project_terminal() {
            tab.worker.send(Command::Paste(text));
        }
    }

    pub(super) fn copy_project_terminal(&self) {
        if let Some((_, tab)) = self.visible_project_terminal() {
            tab.worker.send(Command::Copy);
        }
    }

    fn citation_destination(&self) -> CitationDestination {
        CitationDestination {
            thread: self.selected_key(),
            remote: self.remote_selected.clone(),
            fresh: self.new_thread.open,
            project: self.project_target().ok().map(|project| project.key()),
        }
    }

    pub(crate) fn cite_terminal_output(&mut self, fallback: String) -> Result<(), String> {
        if let Some(worker) = self.input_terminal() {
            worker.send(Command::Cite(self.citation_destination(), fallback));
            return Ok(());
        }
        self.apply_terminal_excerpt(terminal_worker::excerpt("", &fallback)?);
        Ok(())
    }

    fn save_project_terminals(&self) -> Result<(), String> {
        if let Some(home) = self.term_base.clone() {
            let prefs = self.project_terminals.preferences();
            self.save_state_file("preferences.terminals.save", move || ProjectTerminals::save_preferences(&home, &prefs))?;
        }
        Ok(())
    }

    pub(super) fn toggle_project_terminal(&mut self) -> Result<(), String> {
        let project = self.project_target()?;
        let panel = self.project_terminals.projects.entry(project.key()).or_default();
        if panel.open {
            panel.open = false;
            self.focus_composer();
        } else {
            if panel.tabs.is_empty() {
                self.spawn_project_terminal(project)?;
            } else {
                panel.open = true;
            }
            self.focus = Focus::Terminal;
        }
        Ok(())
    }

    pub(super) fn add_project_terminal(&mut self) -> Result<(), String> {
        let project = self.project_target()?;
        self.spawn_project_terminal(project)?;
        self.focus = Focus::Terminal;
        Ok(())
    }

    fn spawn_project_terminal(&mut self, project: ProjectTarget) -> Result<(), String> {
        let key = project.key();
        let id = self.terminal_workers.id();
        let worker = self.terminal_workers.start(Target::Project(key.clone(), id), move || {
            let (io, title) = match project {
                ProjectTarget::Local(project) => {
                    let choice = project.shell()?;
                    let io = spawn_shell(&choice, Some(&project.cwd), HostOs::current())?;
                    let title = if matches!(choice.location, Location::Wsl { .. }) {
                        choice.label
                    } else {
                        choice.id
                    };
                    (io, title)
                }
                ProjectTarget::Remote { directory, agent, .. } => agent.open_terminal(&directory)?,
            };
            Ok((Backend::Project(Box::new(ProjectTerminal::new(io))), Some(Started::Project(title))))
        })?;
        let panel = self.project_terminals.projects.entry(key).or_default();
        let starting = TabStart {
            active: panel.tabs.get(panel.active).map(|tab| tab.id),
            open: panel.open,
            focus: self.focus,
        };
        panel.push(id, worker, String::new(), Some(starting));
        Ok(())
    }

    pub(super) fn start_login_worker(
        &mut self,
        start: impl FnOnce() -> Result<(Backend, Option<Started>), String> + Send + 'static,
    ) -> Result<(), String> {
        let id = self.terminal_workers.id();
        let worker = self.terminal_workers.start(Target::Login(id), start)?;
        let previous_focus = self.pending_login.as_ref().map_or(self.focus, |pending| pending.previous_focus);
        self.pending_login = Some(PendingLogin {
            terminal: LoginTerminal::new(id, worker),
            previous_focus,
            palette_query: None,
        });
        self.focus = Focus::LoginTerminal;
        Ok(())
    }

    pub(crate) fn attach_update_terminal(&mut self, key: String, terminal: hisyocode_core::terminal::Terminal) -> Result<(), String> {
        let id = self.terminal_workers.id();
        let worker = self.terminal_workers.start(Target::Login(id), move || Ok((Backend::Login(terminal), None)))?;
        self.install_login_terminal(key, LoginTerminal::new(id, worker));
        Ok(())
    }

    fn install_login_terminal(&mut self, key: String, terminal: LoginTerminal) {
        drop(self.login_terminals.remove(&key));
        if let Some(home) = self.term_base.clone() {
            terminal.worker.send(Command::Persist(home));
        }
        self.login_terminals.insert(key, terminal);
    }

    pub fn apply_terminal_updates(&mut self, cx: &mut Context<Self>) -> bool {
        let _span = crate::ui_diagnostics::span("terminal.apply");
        let changed = self.drain_terminal_updates(|text| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        });
        self.request_terminal_frames();
        changed
    }

    fn drain_terminal_updates(&mut self, mut copy: impl FnMut(String)) -> bool {
        let mut changed = false;
        while let Ok(message) = self.terminal_workers.events.try_recv() {
            changed |= self.apply_terminal_update(message, &mut copy);
        }
        changed
    }

    fn request_terminal_frames(&mut self) {
        if let Some(tab) = self.visible_project_tab_mut() {
            tab.worker.draw();
        }
        if let Some(terminal) = self.active_login_terminal_mut() {
            terminal.worker.draw();
        }
    }

    #[cfg(test)]
    pub(crate) fn wait_for_terminal_test(&mut self, ready: impl Fn(&Self) -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            self.drain_terminal_updates(drop);
            self.request_terminal_frames();
            if ready(self) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "terminal result timed out");
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
    }

    fn apply_terminal_update(&mut self, message: Message, copy: impl FnOnce(String)) -> bool {
        match message.target {
            Target::Project(key, id) => {
                if let Event::Closed(result) = message.event {
                    if self.project_terminals.closing.remove(&id) {
                        if let Err(error) = result {
                            self.last_error = Some(error);
                            return true;
                        }
                    }
                    return false;
                }
                let visible = self.visible_project_terminal().is_some_and(|(_, tab)| tab.id == id);
                let Some(panel) = self.project_terminals.projects.get_mut(&key) else {
                    return false;
                };
                let Some(index) = panel.tabs.iter().position(|tab| tab.id == id) else {
                    return false;
                };
                let tab = &mut panel.tabs[index];
                match message.event {
                    Event::Started(Started::Project(title)) => {
                        tab.title = title;
                        tab.starting = None;
                    }
                    Event::StartFailed(error) => {
                        let was_active = panel.active == index;
                        let tab = panel.remove(index);
                        if let Some(starting) = tab.starting.filter(|_| was_active) {
                            if let Some(previous) = panel.tabs.iter().position(|tab| Some(tab.id) == starting.active) {
                                panel.active = previous;
                                panel.open &= starting.open;
                            }
                            if visible && self.focus == Focus::Terminal {
                                self.focus = starting.focus;
                            }
                        }
                        self.fill.announce(hisyocode_core::announce::error(&error));
                        self.last_error = Some(error);
                    }
                    Event::Frame(frame) => {
                        tab.worker.drew();
                        if let Frame::Grid(patch) = frame {
                            tab.grid.apply(patch);
                            return visible;
                        }
                        return false;
                    }
                    Event::Error(error) => self.last_error = Some(error),
                    Event::Selection(Some(text)) if visible => {
                        copy(text);
                        return false;
                    }
                    Event::Excerpt(result) if visible => return self.finish_terminal_excerpt(result),
                    _ => return false,
                }
                true
            }
            Target::Login(id) => {
                let visible = self.active_login_terminal_ref().is_some_and(|terminal| terminal.id == id);
                let pending = self.pending_login.as_ref().is_some_and(|pending| pending.terminal.id == id);
                match message.event {
                    Event::Started(Started::Login { key, note, git }) if pending => {
                        let pending = self.pending_login.take().expect("matching login");
                        self.install_login_terminal(key.clone(), pending.terminal);
                        self.active_login_terminal = Some(key);
                        if let Some(note) = note {
                            if !git {
                                self.settings.provider_status_loaded = false;
                            }
                            self.fill.note(note);
                        }
                        let palette_login = self.palette.open
                            && self.palette.argument.is_some_and(|(id, _)| id == "provider.login")
                            && pending.palette_query.as_deref() == Some(self.palette.query.trim());
                        if palette_login && self.focus == Focus::LoginTerminal {
                            self.palette.close();
                            self.clear_diff_comment_target();
                            self.close_settings();
                            self.focus = Focus::LoginTerminal;
                        }
                        if git && self.focus == Focus::LoginTerminal {
                            if self.settings.open && self.settings.page() != crate::settings::Page::Providers {
                                self.close_settings();
                                self.focus = Focus::LoginTerminal;
                            }
                            self.palette.close();
                        }
                    }
                    Event::StartFailed(error) if pending => {
                        let pending = self.pending_login.take().expect("matching login");
                        if self.focus == Focus::LoginTerminal {
                            self.focus = pending.previous_focus;
                        }
                        self.fill.announce(hisyocode_core::announce::error(&error));
                        self.last_error = Some(error);
                    }
                    Event::Frame(frame) if visible => {
                        let terminal = self.active_login_terminal_mut().expect("visible login");
                        terminal.worker.drew();
                        if let Frame::Login(patch) = frame {
                            patch.apply(&mut terminal.lines);
                            return true;
                        }
                        return false;
                    }
                    Event::Frame(frame) => {
                        // Keep the diff base in sync when a request completes after switching away.
                        let Some(terminal) = self.login_terminals.values_mut().find(|terminal| terminal.id == id) else {
                            return false;
                        };
                        terminal.worker.drew();
                        if let Frame::Login(patch) = frame {
                            patch.apply(&mut terminal.lines);
                        }
                        return false;
                    }
                    Event::Error(error) if visible => self.last_error = Some(error),
                    Event::Excerpt(result) if visible => return self.finish_terminal_excerpt(result),
                    _ => return false,
                }
                true
            }
        }
    }

    fn finish_terminal_excerpt(&mut self, (destination, result): (CitationDestination, Result<String, String>)) -> bool {
        if destination != self.citation_destination() {
            return false;
        }
        match result {
            Ok(chip) => self.apply_terminal_excerpt(chip),
            Err(error) => self.last_error = Some(error),
        }
        true
    }

    pub(super) fn resize_project_terminal(&mut self, window: &Window, chat_width: f32) {
        let Ok(project) = self.project_target() else {
            return;
        };
        let Some(panel) = self.project_terminals.projects.get_mut(&project.key()) else {
            return;
        };
        if !panel.open {
            return;
        }
        let Some(tab) = panel.tabs.get_mut(panel.active) else {
            return;
        };
        let theme = Theme::current();
        let colors = (theme.fg[0], theme.log);
        let rem = window.rem_size();
        let width = px(chat_width - 2. * OUTPUT_PADDING);
        let height = px(panel.prefs.height.clamp(MIN_HEIGHT, max_height(window)) - RESIZE_HANDLE_HEIGHT)
            - CONTROL_H.to_pixels(rem);
        let layout = (size(width, height), rem);
        let new_size = (width > px(0.) && tab.size != Some(layout)).then(|| {
            let cell = cell_size(window);
            let cols = (width / cell.width).floor().clamp(2., 32767.) as u16;
            let rows = (height / cell.height).floor().clamp(1., 32767.) as u16;
            tab.size = Some(layout);
            (cols, rows, f32::from(cell.width).round() as u16, f32::from(cell.height).round() as u16)
        });
        if new_size.is_some() || tab.colors != Some(colors) {
            tab.colors = Some(colors);
            tab.worker.send(Command::Layout { colors, size: new_size });
        }
    }

    pub(super) fn render_terminal_toggle(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = Theme::current();
        if self.project_target().is_err() {
            return div().into_any_element();
        }
        let open = self.visible_project_terminal().is_some();
        let label = format!("ターミナル  {}", crate::keys::plus("`"));
        crate::ui::icon_button(
            "project-terminal-toggle", crate::ui::Icon::Terminal, label,
            crate::ui::ButtonVariant::Ghost, open, true, theme,
        )
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                let _ = this.dispatch("terminal.toggle");
                this.ensure_focus(cx).focus(window);
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn drag_terminal(&mut self, event: &MouseMoveEvent, window: &Window) -> bool {
        let Some((key, start, height)) = &self.project_terminals.drag else {
            return false;
        };
        if !event.dragging() {
            self.finish_terminal_drag();
            return false;
        }
        if let Some(panel) = self.project_terminals.projects.get_mut(key) {
            let delta = f32::from(*start - event.position.y);
            panel.prefs.height = (height + delta).clamp(MIN_HEIGHT, max_height(window));
        }
        true
    }

    pub(super) fn finish_terminal_drag(&mut self) {
        if let Some(tab) = self.visible_project_tab_mut() {
            tab.selecting = false;
        }
        if self.project_terminals.drag.take().is_some() {
            if let Err(err) = self.save_project_terminals() {
                self.last_error = Some(err);
            }
        }
    }

    pub(super) fn render_project_terminal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let Some((panel, tab)) = self.visible_project_terminal() else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let key = self.project_target().expect("visible project").key();
        let drag_key = key.clone();
        let height = panel.prefs.height.clamp(MIN_HEIGHT, max_height(window));


        div()
            .id("project-terminal")
            .debug_selector(|| "project-terminal".into())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_w_0()
            .w_full()
            .h(px(height))
            .bg(rgb(theme.log))
            .child(
                div()
                    .id("terminal-resize")
                    .h(px(RESIZE_HANDLE_HEIGHT))
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(rgb(theme.line_strong))
                    .cursor(CursorStyle::ResizeUpDown)
                    .hover(|bar| bar.bg(rgb(theme.accent)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, _| {
                            this.project_terminals.drag =
                                Some((drag_key.clone(), event.position.y, height));
                        }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(CONTROL_H)
                    .flex_shrink_0()
                    .gap_1()
                    .px_2()
                    .pb_1()
                    .child(
                        div()
                            .id("terminal-tabs")
                            .flex()
                            .items_center()
                            .min_w_0()
                            .overflow_x_scroll()
                            .gap_1()
                            .children(panel.tabs.iter().enumerate().map(|(index, tab)| {
                                let key = key.clone();
                                let close_key = key.clone();
                                let tab_id = tab.id;
                                div()
                                    .id(("terminal-tab", tab.id))
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .rounded(crate::theme::R_SM)
                                    .bg(rgb(if panel.active == index {
                                        theme.bg[2]
                                    } else {
                                        theme.log
                                    }))
                                    .child(
                                        div()
                                            .id(("terminal-select", tab.id))
                                            .px_2()
                                            .py_1()
                                            .cursor_pointer()
                                            .text_size(crate::theme::TEXT_XS)
                                            .child(tab.title.clone())
                                            .on_click(cx.listener(
                                                move |this, _: &ClickEvent, window, cx| {
                                                    if let Some(panel) = this
                                                        .project_terminals
                                                        .projects
                                                        .get_mut(&key)
                                                    {
                                                        if let Some(index) = panel
                                                            .tabs
                                                            .iter()
                                                            .position(|item| item.id == tab_id)
                                                        {
                                                            panel.active = index;
                                                            this.focus = Focus::Terminal;
                                                            this.ensure_focus(cx).focus(window);
                                                            cx.notify();
                                                        }
                                                    }
                                                },
                                            )),
                                    )
                                    .child(
                                        super::toolbar_button(
                                            ("terminal-close", tab.id),
                                            "×",
                                            "タブを閉じる",
                                            theme,
                                        )
                                        .on_click(
                                            cx.listener(move |this, _: &ClickEvent, _, cx| {
                                                if let Some(panel) = this
                                                    .project_terminals
                                                    .projects
                                                    .get_mut(&close_key)
                                                {
                                                    if let Some(index) = panel
                                                        .tabs
                                                        .iter()
                                                        .position(|item| item.id == tab_id)
                                                    {
                                                        let tab = panel.remove(index);
                                                        this.project_terminals.closing.insert(tab.id);
                                                        tab.worker.close();
                                                        if !panel.open {
                                                            this.focus_composer();
                                                        }
                                                        this.last_error = None;
                                                        cx.notify();
                                                    }
                                                }
                                            }),
                                        ),
                                    )
                            })),
                    )
                    .child(
                        super::toolbar_button("terminal-add", "+", "タブを追加", theme).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| {
                                let _ = this.dispatch("terminal.add");
                                this.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        ),
                    )
                    .child(div().flex_1())
                    .child(super::command_button(cx, "composer.citeTerminal", "端末抜粋を入れる", theme))
                    .child(
                        super::toolbar_button("terminal-hide", "—", "ターミナルを隠す", theme)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let _ = this.dispatch("terminal.toggle");
                                cx.notify();
                            })),
                    ),
            )
            .child(self.render_terminal_grid(tab, window, cx))
            .into_any_element()
    }

    fn render_terminal_grid(&self, tab: &Tab, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let cell = cell_size(window);
        let cursor_col = tab.grid.style.map_or(0, |style| style.cursor.col);
        let cursor_row = tab.grid.style.map_or(0, |style| style.cursor.row.max(0));
        let tab_id = tab.id;
        let focused = self.focus == Focus::Terminal && window.is_window_active();
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let prepaint_bounds = bounds.clone();
        let mouse_down_bounds = bounds.clone();
        let entity = cx.entity();

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .mx(px(OUTPUT_PADDING))
            .relative()
            .overflow_hidden()
            .id(("terminal-grid", tab.id))
            .cursor(CursorStyle::IBeam)
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                if let Some(tab) = this.visible_project_tab_mut().filter(|tab| tab.id == tab_id) {
                    let (row, col, right) = mouse_cell(event.position, mouse_down_bounds.get(), cell);
                    tab.selecting = true;
                    tab.worker.send(Command::Select(row, col, right, false));
                    this.focus = Focus::Terminal;
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                }
            }))
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, _| {
                if let Some(tab) = this.visible_project_tab_mut().filter(|tab| tab.id == tab_id) {
                    if tab.selecting && event.pressed_button == Some(MouseButton::Left) {
                        let (row, col, right) = mouse_cell(event.position, bounds.get(), cell);
                        tab.worker.send(Command::Select(row, col, right, true));
                    }
                }
            }))
            .on_scroll_wheel(cx.listener(move |this, event: &ScrollWheelEvent, _, cx| {
                if let Some(tab) = this.visible_project_tab_mut().filter(|tab| tab.id == tab_id) {
                    let row_height = f32::from(cell.height);
                    tab.wheel_pixels += f32::from(event.delta.pixel_delta(cell.height).y);
                    let lines = (tab.wheel_pixels / row_height) as i32;
                    tab.wheel_pixels -= lines as f32 * row_height;
                    if lines != 0 {
                        tab.worker.send(Command::Scroll(lines));
                    }
                    cx.stop_propagation();
                }
            }))
            .child(canvas(
                {
                    let prepaint_bounds = prepaint_bounds.clone();
                    move |bounds, _, _| prepaint_bounds.set(bounds)
                },
                move |bounds, (), window, cx| {
                    entity.update(cx, |root, cx| {
                        if let Some((_, tab)) = root.visible_project_terminal().filter(|(_, tab)| tab.id == tab_id) {
                            paint_grid(&tab.grid, theme, focused, bounds, cell, window, cx);
                        }
                    });
                },
            ).size_full())
            .when(self.focus == Focus::Terminal, |body| {
                let composing = self.is_composing();
                let cursor_x = cell.width * cursor_col as f32;
                let bounds_w = prepaint_bounds.get().size.width;
                let left = if composing && bounds_w > px(140.) {
                    cursor_x.min(bounds_w - px(140.))
                } else {
                    cursor_x
                };
                body.child(
                    div()
                        .absolute()
                        .left(left)
                        .top(cell.height * cursor_row as f32)
                        .max_w_full()
                        .when(composing, |overlay| {
                            overlay
                                .min_w(px(140.))
                                .px_1()
                                .rounded(px(4.))
                                .bg(rgb(theme.card))
                                .border_1()
                                .border_color(rgb(theme.ring))
                        })
                        .when(!composing, |overlay| overlay.right_0())
                        .font_family(terminal_font())
                        .text_size(TEXT_XS)
                        .line_height(ROW_HEIGHT)
                        .child(terminal_input_field(&self.text_input, "project", cx)),
                )
            })
    }
}

fn mouse_cell(position: Point<Pixels>, bounds: Bounds<Pixels>, cell: gpui::Size<Pixels>) -> (usize, usize, bool) {
    let x = (position.x - bounds.left()).max(px(0.)) / cell.width;
    let y = (position.y - bounds.top()).max(px(0.)) / cell.height;
    (y as usize, x as usize, x.fract() >= 0.5)
}

fn cell_size(window: &Window) -> gpui::Size<Pixels> {
    let text = window.text_system();
    let font = text.resolve_font(&gpui::font(terminal_font()));
    let rem = window.rem_size();
    let width = text.advance(font, TEXT_XS.to_pixels(rem), 'M')
        .map_or_else(|_| text_units(7.2).to_pixels(rem), |size| size.width.max(px(1.)));
    size(width, ROW_HEIGHT.to_pixels(rem))
}


fn terminal_font() -> &'static str {
    if cfg!(target_os = "windows") {
        "Consolas"
    } else if cfg!(target_os = "linux") {
        "DejaVu Sans Mono"
    } else {
        crate::theme::font_mono()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct TextStyle {
    color: u32,
    flags: TerminalFlags,
}

struct TextSpan {
    origin: Point<Pixels>,
    end_col: usize,
    style: TextStyle,
    ascii: bool,
    text: String,
}

fn paint_grid(
    grid: &Grid,
    theme: Theme,
    focused: bool,
    bounds: Bounds<Pixels>,
    cell_size: gpui::Size<Pixels>,
    window: &mut Window,
    cx: &mut App,
) {
    use TerminalCursorShape::*;

    let width = cell_size.width;
    let row_height = cell_size.height;
    let font_size = TEXT_XS.to_pixels(window.rem_size());
    let Some(grid_style) = grid.style else { return };
    let cursor = grid_style.cursor;
    let cursor_color = rgb(grid_style.cursor_color);
    let default_bg = grid_style.background;
    if default_bg != theme.log {
        window.paint_quad(fill(bounds, rgb(default_bg)));
    }
    let mut spans: Vec<TextSpan> = Vec::new();
    let mut cursor_outline = None;
    let mut cursor_fill = None;
    let cells = grid.rows.iter().enumerate().flat_map(|(row, cells)| {
        cells.iter().enumerate().map(move |(col, cell)| (row, col, cell))
    });
    for (row, col, cell) in cells {
        let origin = bounds.origin + point(width * col as f32, row_height * row as f32);
        let cell_bounds = Bounds::new(origin, cell_size);
        let flags = cell.flags;
        let (mut fg, bg) = if cell.selected { (theme.on_accent, theme.accent) } else { (cell.fg, cell.bg) };

        if bg != default_bg {
            window.paint_quad(fill(cell_bounds, rgb(bg)));
        }
        let wide = flags.contains(TerminalFlags::WIDE_CHAR);
        if row as i32 == cursor.row && col == cursor.col && cursor.shape != Hidden {
            let cursor_width = if wide { width * 2. } else { width };
            let cursor_bounds = Bounds::new(origin, size(cursor_width, row_height));
            match cursor.shape {
                Block if focused => {
                    cursor_fill = Some(cursor_bounds);
                    fg = bg;
                }
                Beam if focused => {
                    cursor_fill = Some(Bounds::new(origin, size(px(2.), row_height)));
                }
                Underline if focused => {
                    let bottom = origin + point(px(0.), row_height - px(2.));
                    cursor_fill = Some(Bounds::new(bottom, size(cursor_width, px(2.))));
                }
                _ => cursor_outline = Some(cursor_bounds),
            }
        }
        let decorations = TerminalFlags::ALL_UNDERLINES | TerminalFlags::STRIKEOUT;
        if flags.intersects(TerminalFlags::WIDE_CHAR_SPACER | TerminalFlags::LEADING_WIDE_CHAR_SPACER | TerminalFlags::HIDDEN)
            || (cell.text == ' ' && cell.marks.is_none() && !flags.intersects(decorations))
        {
            continue;
        }
        let style = TextStyle {
            color: fg,
            flags: flags & (TerminalFlags::BOLD_ITALIC | TerminalFlags::DIM | decorations),
        };
        let ascii = cell.text.is_ascii() && cell.marks.is_none();
        if let Some(last) = spans.last_mut().filter(|last| {
            ascii && last.ascii && last.end_col == col && last.origin.y == origin.y && last.style == style
        }) {
            last.text.push(cell.text);
            last.end_col += 1;
        } else {
            let mut text = String::from(cell.text);
            if let Some(marks) = &cell.marks {
                text.extend(marks.iter());
            }
            spans.push(TextSpan { origin, end_col: col + 1, style, ascii, text });
        }
    }

    if let Some(bounds) = cursor_fill {
        window.paint_quad(fill(bounds, cursor_color));
    }
    let mut font = gpui::font(terminal_font());
    font.features = FontFeatures::disable_ligatures();
    let text_system = window.text_system().clone();
    for span in spans {
        let flags = span.style.flags;
        let mut font = font.clone();
        if flags.contains(TerminalFlags::BOLD) {
            font.weight = FontWeight::BOLD;
        }
        if flags.contains(TerminalFlags::ITALIC) {
            font.style = FontStyle::Italic;
        }
        let mut color: gpui::Hsla = rgb(span.style.color).into();
        if flags.contains(TerminalFlags::DIM) {
            color.a = 0.66;
        }
        let run = TextRun {
            len: span.text.len(),
            font,
            color,
            background_color: None,
            underline: flags.intersects(TerminalFlags::ALL_UNDERLINES).then_some(UnderlineStyle {
                color: None,
                thickness: px(1.),
                wavy: flags.contains(TerminalFlags::UNDERCURL),
            }),
            strikethrough: flags.contains(TerminalFlags::STRIKEOUT).then_some(StrikethroughStyle {
                color: None,
                thickness: px(1.),
            }),
        };
        let line = text_system.shape_line(span.text.into(), font_size, &[run], span.ascii.then_some(width));
        let _ = line.paint(span.origin, row_height, window, cx);
    }
    if let Some(bounds) = cursor_outline {
        window.paint_quad(outline(bounds, cursor_color, gpui::BorderStyle::Solid));
    }
}

fn terminal_key(stroke: &str, application_cursor: bool) -> Option<Vec<u8>> {
    let (modifiers, key) = stroke.rsplit_once('-').unwrap_or(("", stroke));
    let mut shift = false;
    let mut alt = false;
    let mut ctrl = false;
    for modifier in modifiers.split('-').filter(|part| !part.is_empty()) {
        match modifier {
            "shift" => shift = true,
            "alt" => alt = true,
            "ctrl" => ctrl = true,
            _ => return None,
        }
    }
    let parameter = 1 + u8::from(shift) + 2 * u8::from(alt) + 4 * u8::from(ctrl);
    let letter = match key {
        "up" => Some('A'),
        "down" => Some('B'),
        "right" => Some('C'),
        "left" => Some('D'),
        "home" => Some('H'),
        "end" => Some('F'),
        "f1" => Some('P'),
        "f2" => Some('Q'),
        "f3" => Some('R'),
        "f4" => Some('S'),
        _ => None,
    };
    if let Some(letter) = letter {
        return Some(if parameter != 1 {
            format!("\x1b[1;{parameter}{letter}").into_bytes()
        } else if application_cursor || matches!(letter, 'P'..='S') {
            vec![b'\x1b', b'O', letter as u8]
        } else {
            vec![b'\x1b', b'[', letter as u8]
        });
    }

    let number = match key {
        "insert" => 2,
        "delete" => 3,
        "pageup" => 5,
        "pagedown" => 6,
        "f5" => 15,
        "f6" => 17,
        "f7" => 18,
        "f8" => 19,
        "f9" => 20,
        "f10" => 21,
        "f11" => 23,
        "f12" => 24,
        _ => 0,
    };
    if number != 0 {
        return Some(if parameter == 1 {
            format!("\x1b[{number}~").into_bytes()
        } else {
            format!("\x1b[{number};{parameter}~").into_bytes()
        });
    }

    let mut bytes = Vec::new();
    if alt {
        bytes.push(b'\x1b');
    }
    let byte = match key {
        "enter" => b'\r',
        "backspace" if ctrl => b'\x08',
        "backspace" => b'\x7f',
        "tab" if shift => {
            bytes.extend(b"\x1b[Z");
            return Some(bytes);
        }
        "tab" => b'\t',
        "escape" => b'\x1b',
        "space" if ctrl => 0,
        _ => match key.as_bytes() {
            [letter @ b'a'..=b'z'] if ctrl => letter - b'a' + 1,
            [letter @ b'a'..=b'z'] if alt && shift => letter.to_ascii_uppercase(),
            [letter @ b'a'..=b'z'] if alt => *letter,
            _ => return None,
        },
    };
    bytes.push(byte);
    Some(bytes)
}

fn max_height(window: &Window) -> f32 {
    (f32::from(window.viewport_size().height) * 0.65).max(MIN_HEIGHT)
}

#[cfg(test)]
mod tests {
    use std::sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    };

    use hisyocode_core::terminal::{MemoryShell, ShellIo};

    use super::*;
    use super::super::terminal_worker::Workers;

    fn push_test_tab(workers: &mut Workers, panel: &mut Panel, key: &str, title: &str, shell: impl ShellIo + Send + 'static) {
        let id = workers.id();
        let worker = workers.start(Target::Project(key.into(), id), move || {
            Ok((Backend::Project(Box::new(ProjectTerminal::new(Box::new(shell)))), None))
        }).unwrap();
        panel.push(id, worker, title.into(), None);
    }

    #[test]
    fn terminal_keys_encode_xterm_sequences() {
        let cases: &[(&str, bool, &[u8])] = &[
            ("up", false, b"\x1b[A"),
            ("down", true, b"\x1bOB"),
            ("left", true, b"\x1bOD"),
            ("right", false, b"\x1b[C"),
            ("ctrl-left", true, b"\x1b[1;5D"),
            ("alt-shift-right", false, b"\x1b[1;4C"),
            ("home", false, b"\x1b[H"),
            ("end", true, b"\x1bOF"),
            ("pageup", false, b"\x1b[5~"),
            ("pagedown", false, b"\x1b[6~"),
            ("f1", false, b"\x1bOP"),
            ("f4", false, b"\x1bOS"),
            ("f5", false, b"\x1b[15~"),
            ("shift-f12", true, b"\x1b[24;2~"),
            ("ctrl-c", false, b"\x03"),
            ("ctrl-k", false, b"\x0b"),
            ("ctrl-v", false, b"\x16"),
            ("alt-x", false, b"\x1bx"),
            ("alt-shift-x", false, b"\x1bX"),
            ("enter", false, b"\r"),
            ("tab", false, b"\t"),
            ("shift-tab", false, b"\x1b[Z"),
            ("backspace", false, b"\x7f"),
            ("escape", false, b"\x1b"),
        ];
        for &(key, application, expected) in cases {
            assert_eq!(terminal_key(key, application).as_deref(), Some(expected), "{key}");
        }
        assert!(terminal_key("a", false).is_none());
        assert!(terminal_key("日本語", false).is_none());
        assert!(terminal_key("cmd-c", false).is_none());
    }

    #[gpui::test]
    fn project_terminal_receives_control_keys_and_committed_ime_text(cx: &mut gpui::TestAppContext) {
        use gpui::{ElementInputHandler, InputHandler};
        use hisyocode_core::ui_prefs::TextSize;
        use std::sync::Mutex;

        struct InputSpy(Arc<Mutex<Vec<u8>>>);
        impl ShellIo for InputSpy {
            fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
                self.0.lock().unwrap().extend_from_slice(bytes);
                Ok(())
            }
            fn read(&mut self) -> Result<Vec<u8>, String> {
                Ok(Vec::new())
            }
            fn close(&mut self) -> Result<(), String> {
                Ok(())
            }
        }

        let written = Arc::new(Mutex::new(Vec::new()));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.new_thread.open = true;
            root.new_thread.cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
            root.focus = Focus::Terminal;
            let key = root.terminal_project().unwrap().key();
            let panel = root.project_terminals.projects.entry(key.clone()).or_default();
            push_test_tab(&mut root.terminal_workers, panel, &key, "sh", InputSpy(written.clone()));
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_keystrokes("a ctrl-k left");
        let cell_count = |root: &RootView| {
            root.visible_project_terminal().unwrap().1.grid.rows.iter().map(|row| row.len()).sum::<usize>()
        };
        let standard = view.update(cx, |root, _| {
            root.wait_for_terminal_test(|root| cell_count(root) > 0 && written.lock().unwrap().as_slice() == b"a\x0b\x1b[D");
            cell_count(root)
        });
        for text_size in TextSize::ALL {
            view.update(cx, |root, cx| {
                root.set_text_size(text_size).unwrap();
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear());
            view.update(cx, |root, _| root.wait_for_terminal_test(|root| match text_size {
                TextSize::Small => cell_count(root) > standard,
                TextSize::Standard => cell_count(root) == standard,
                TextSize::Large => cell_count(root) < standard,
            }));
        }

        let mut input = ElementInputHandler::new(Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "日本", None, window, cx);
            assert_eq!(written.lock().unwrap().as_slice(), b"a\x0b\x1b[D");
            input.replace_text_in_range(None, "日本語", window, cx);
        });
        view.update(cx, |root, _| {
            root.wait_for_terminal_test(|_| written.lock().unwrap().as_slice() == "a\x0b\x1b[D日本語".as_bytes());
        });
    }

    #[test]
    fn legacy_open_terminal_loads_closed_and_saves_only_height() {
        let home = super::super::tests::temp_home("terminal-panel-prefs");
        let path = home.join(".hisyocode/project-terminals.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"project":{"open":true,"height":312.0}}"#).unwrap();

        let mut terminals = ProjectTerminals::load(&home);
        let panel = terminals.projects.get_mut("project").unwrap();
        assert!(!panel.open);
        assert!(panel.tabs.is_empty());
        assert_eq!(panel.prefs.height, 312.);
        push_test_tab(&mut Workers::default(), panel, "project", "shell", MemoryShell::default());
        assert!(panel.open);
        terminals.save(&home).unwrap();

        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({"project": {"height": 312.0}}));
        assert!(!ProjectTerminals::load(&home).projects["project"].open);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn remote_project_targets_keep_host_paths_and_separate_terminal_tabs() {
        let mut root = RootView::with_sessions(Vec::new());
        for id in ["first", "second"] {
            root.remotes.push(crate::remote::RemotePanel::new(hisyocode_core::links::Remote {
                id: id.into(), name: id.into(), origin: "http://127.0.0.1:1".into(), token: String::new(),
            }));
        }
        root.new_thread.open = true;
        root.new_thread.cwd = r"C:\work\project".into();
        root.new_thread.remote = Some("first".into());
        let first = root.project_target().unwrap();
        let ProjectTarget::Remote { directory, .. } = &first else { panic!("remote project expected") };
        assert_eq!(directory.cwd, Path::new(r"C:\work\project"));
        let key = first.key();
        let panel = root.project_terminals.projects.entry(key.clone()).or_default();
        push_test_tab(&mut root.terminal_workers, panel, &key, "first shell", MemoryShell::default());

        root.new_thread.remote = Some("second".into());
        assert_ne!(root.project_target().unwrap().key(), key);
        assert!(!root.project_terminal_open());
        root.new_thread.remote = Some("first".into());
        assert_eq!(root.visible_project_terminal().unwrap().1.title, "first shell");
    }

    #[test]
    fn threads_and_fresh_view_share_the_same_project_terminal() {
        let mut first = super::super::tests::session("first", "端末", hisyocode_core::session::TurnStatus::Completed);
        first.cwd = Some("/project/one".into());
        let mut second = first.clone();
        second.id.0 = "second".into();
        let mut other = second.clone();
        other.id.0 = "other".into();
        other.cwd = Some("/project/two".into());

        let mut root = RootView::with_sessions(vec![first, second, other]);
        root.list.select(0);
        let key = root.terminal_project().unwrap().key();
        let panel = root.project_terminals.projects.entry(key.clone()).or_default();
        push_test_tab(&mut root.terminal_workers, panel, &key, "shared", MemoryShell::default());

        root.list.select(1);
        assert_eq!(root.visible_project_terminal().unwrap().1.title, "shared");
        root.dispatch("thread.settle").unwrap();
        assert_eq!(root.visible_project_terminal().unwrap().1.title, "shared");
        root.list.select(2);
        assert!(!root.project_terminal_open());
        root.new_thread.open = true;
        root.new_thread.cwd = "/project/one".into();
        assert_eq!(root.visible_project_terminal().unwrap().1.title, "shared");
        root.handle_key("ctrl-`").unwrap();
        assert!(!root.project_terminal_open());
        root.handle_key("ctrl-`").unwrap();
        assert_eq!(root.visible_project_terminal().unwrap().1.title, "shared");
    }

    #[test]
    fn closing_a_tab_closes_its_shell_and_selects_a_neighbor() {
        struct CloseSpy(Arc<AtomicBool>);
        impl ShellIo for CloseSpy {
            fn write(&mut self, _: &[u8]) -> Result<(), String> {
                Ok(())
            }
            fn read(&mut self) -> Result<Vec<u8>, String> {
                Ok(Vec::new())
            }
            fn close(&mut self) -> Result<(), String> {
                self.0.store(true, Ordering::Relaxed);
                Ok(())
            }
        }

        let mut workers = Workers::default();
        let mut panel = Panel::default();
        let closed = Arc::new(AtomicBool::new(false));
        push_test_tab(&mut workers, &mut panel, "test", "sh", CloseSpy(closed.clone()));
        push_test_tab(&mut workers, &mut panel, "test", "zsh", MemoryShell::default());
        // Ensure the first shell exists before asking to close it.
        panel.tabs[0].worker.draw();
        assert!(matches!(workers.events.recv_timeout(std::time::Duration::from_secs(5)).unwrap().event, Event::Frame(_)));
        assert_eq!(panel.tabs[panel.active].title, "zsh");
        let first = panel.remove(0);
        first.worker.close();
        assert!(matches!(workers.events.recv_timeout(std::time::Duration::from_secs(5)).unwrap().event, Event::Closed(Ok(()))));
        assert!(closed.load(Ordering::Relaxed));
        assert_eq!(panel.tabs[panel.active].title, "zsh");
        panel.remove(0).worker.close();
        assert!(!panel.open);
        assert!(panel.tabs.is_empty());
    }

    #[test]
    fn replaced_login_drops_delayed_start_failure() {
        use std::sync::mpsc;
        use std::time::Duration;

        let mut root = RootView::new();
        let (entered, started) = mpsc::channel();
        let (release, unblock) = mpsc::channel();
        root.start_login_worker(move || {
            entered.send(()).unwrap();
            unblock.recv_timeout(Duration::from_secs(5)).unwrap();
            Err("old startup failed".into())
        }).unwrap();
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        let old = root.active_login_terminal_ref().unwrap().id;

        root.start_login_worker(|| {
            let mut terminal = hisyocode_core::terminal::Terminal::new("login:replacement", None);
            terminal.feed(b"new output");
            Ok((Backend::Login(terminal), Some(Started::Login {
                key: "login:replacement".into(),
                note: None,
                git: false,
            })))
        }).unwrap();
        root.wait_for_terminal_test(|root| {
            root.login_terminals.get("login:replacement").is_some_and(|terminal| {
                terminal.lines.iter().any(|line| line == "new output")
            })
        });
        release.send(()).unwrap();
        loop {
            let message = root.terminal_workers.events.recv_timeout(Duration::from_secs(5)).unwrap();
            let old_failure = message.target == Target::Login(old) && matches!(message.event, Event::StartFailed(_));
            assert!(!root.apply_terminal_update(message, |_| panic!("stale clipboard")));
            if old_failure {
                break;
            }
        }
        assert!(root.last_error.is_none());
        assert_eq!(root.active_login_terminal.as_deref(), Some("login:replacement"));
    }

    #[test]
    fn closed_project_tab_drops_queued_view_and_clipboard_results() {
        use std::time::Duration;

        let mut root = RootView::new();
        root.new_thread.open = true;
        root.new_thread.cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
        let key = root.terminal_project().unwrap().key();
        let panel = root.project_terminals.projects.entry(key.clone()).or_default();
        push_test_tab(&mut root.terminal_workers, panel, &key, "old", MemoryShell::default());
        panel.tabs[0].worker.draw();
        let frame = root.terminal_workers.events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(frame.event, Event::Frame(_)));

        panel.remove(0).worker.close();
        push_test_tab(&mut root.terminal_workers, panel, &key, "new", MemoryShell::default());
        assert!(!root.apply_terminal_update(Message {
            target: frame.target.clone(),
            event: Event::Selection(Some("stale".into())),
        }, |_| panic!("stale clipboard")));
        assert!(!root.apply_terminal_update(frame, drop));
        let (_, tab) = root.visible_project_terminal().unwrap();
        assert_eq!(tab.title, "new");
        assert!(tab.grid.rows.is_empty());
    }

    #[test]
    fn failed_project_start_restores_the_previously_selected_tab() {
        use std::time::Duration;

        let mut root = RootView::new();
        root.new_thread.open = true;
        root.new_thread.cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
        let key = root.terminal_project().unwrap().key();
        let panel = root.project_terminals.projects.entry(key.clone()).or_default();
        push_test_tab(&mut root.terminal_workers, panel, &key, "first", MemoryShell::default());
        push_test_tab(&mut root.terminal_workers, panel, &key, "second", MemoryShell::default());
        panel.active = 0;

        let failed = root.terminal_workers.id();
        let worker = root.terminal_workers.start(Target::Project(key, failed), || Err("cannot start shell".into())).unwrap();
        let starting = TabStart { active: Some(panel.tabs[0].id), open: true, focus: root.focus };
        panel.push(failed, worker, String::new(), Some(starting));
        root.focus = Focus::Terminal;
        let message = root.terminal_workers.events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(root.apply_terminal_update(message, drop));
        assert_eq!(root.last_error.as_deref(), Some("cannot start shell"));
        assert_eq!(root.visible_project_terminal().unwrap().1.title, "first");
        assert_ne!(root.focus, Focus::Terminal);
    }

    #[test]
    fn project_visibility_and_height_round_trip_separately() {
        let home =
            std::env::temp_dir().join(format!("hisyocode-terminal-prefs-{}", std::process::id()));
        let mut state = ProjectTerminals::default();
        let first = state.projects.entry("native:/one".into()).or_default();
        first.open = true;
        first.prefs.height = 333.;
        state
            .projects
            .entry("native:/two".into())
            .or_default()
            .prefs
            .height = 456.;
        state.save(&home).unwrap();
        let restored = ProjectTerminals::load(&home);
        std::fs::remove_dir_all(home).unwrap();
        assert!(!restored.projects["native:/one"].open);
        assert_eq!(restored.projects["native:/one"].prefs.height, 333.);
        assert!(!restored.projects["native:/two"].open);
        assert_eq!(restored.projects["native:/two"].prefs.height, 456.);
    }
}
