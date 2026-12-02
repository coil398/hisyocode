use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::rc::Rc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, outline, point, px, rgb, size, Animation, AnimationExt, App, Bounds, ClickEvent, Context, CursorStyle,
    FontFeatures, FontStyle, FontWeight, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels,
    Point, ScrollWheelEvent, StrikethroughStyle, TextRun, UnderlineStyle, Window,
};
use hisyocode_core::agent::location::{HostOs, Location};
use hisyocode_core::terminal::{
    spawn_shell, ProjectDirectory, ProjectTerminal, TerminalCursorShape, TerminalFlags, TerminalMode,
};
use hisyocode_server::agent_rpc::RemoteDirectory;
use serde::{Deserialize, Serialize};

use super::terminal_worker::{self, Backend, Command, Event, Frame, Grid, Handle, Message, Started, Target};
use super::{terminal_input_field, Focus, InputField, RootView};
use crate::remote::RemoteAgent;
use crate::theme::{CONTROL_H, TEXT_XS, Theme, text_units};

const MIN_HEIGHT: f32 = 112.;
const ROW_HEIGHT: gpui::Rems = text_units(18.);
const RESIZE_HANDLE_HEIGHT: f32 = 4.;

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
    independent: Panel,
    fullscreen: Option<Fullscreen>,
    drag: Option<(String, Pixels, f32)>,
    closing: BTreeSet<usize>,
}

struct Fullscreen {
    project: Option<ProjectTarget>,
    focus: Focus,
    settings: bool,
    usage: bool,
    menu: Option<super::ComposerMenu>,
    editor: Option<super::workspaces::WorkspaceEditor>,
}

#[derive(Default)]
struct Panel {
    open: bool,
    motion_revision: u64,
    closed_at: Option<Instant>,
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
        if !self.open {
            self.motion_revision = self.motion_revision.wrapping_add(1);
        }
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
        self.closed_at = None;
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

    fn panel(&self, key: Option<&str>) -> Option<&Panel> {
        match key {
            Some(key) => self.projects.get(key),
            None => Some(&self.independent),
        }
    }

    fn panel_mut(&mut self, key: Option<&str>) -> Option<&mut Panel> {
        match key {
            Some(key) => self.projects.get_mut(key),
            None => Some(&mut self.independent),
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
        .ok_or("フォルダを選んでください")?;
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

    pub(crate) fn fullscreen_terminal(&self) -> bool {
        self.project_terminals.fullscreen.is_some()
    }

    fn terminal_tab_project(&self) -> Result<Option<ProjectTarget>, String> {
        if let Some(full) = &self.project_terminals.fullscreen {
            return Ok(full.project.clone());
        }
        self.project_target().map(Some)
    }

    fn visible_project_terminal(&self) -> Option<(&Panel, &Tab)> {
        if !self.fullscreen_terminal() && self.displaying_web_plugin() {
            return None;
        }
        let key = self.terminal_tab_project().ok()?.map(|project| project.key());
        let panel = self.project_terminals.panel(key.as_deref())?;
        if !panel.open {
            return None;
        }
        Some((panel, panel.tabs.get(panel.active)?))
    }

    pub(crate) fn project_terminal_open(&self) -> bool {
        self.visible_project_terminal().is_some()
    }

    fn visible_project_tab_mut(&mut self) -> Option<&mut Tab> {
        let key = self.terminal_tab_project().ok()?.map(|project| project.key());
        let panel = self.project_terminals.panel_mut(key.as_deref())?;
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

    pub(super) fn leave_fullscreen_terminal(&mut self) {
        if let Some(full) = self.project_terminals.fullscreen.take() {
            let key = full.project.as_ref().map(ProjectTarget::key);
            if let Some(panel) = self.project_terminals.panel_mut(key.as_deref()) {
                panel.motion_revision = panel.motion_revision.wrapping_add(1);
            }
            self.focus = full.focus;
            self.settings.open = full.settings;
            self.usage_page.open = full.usage;
            self.composer_menu = full.menu;
            self.workspace_editor = full.editor;
        }
    }

    pub(super) fn toggle_fullscreen_terminal(&mut self, maximize_drawer: bool) -> Result<(), String> {
        if self.fullscreen_terminal() {
            self.leave_fullscreen_terminal();
            return Ok(());
        }
        let project = if maximize_drawer {
            Some(self.project_target()?)
        } else {
            if self.project_terminals.independent.tabs.is_empty() {
                self.spawn_shell_tab(None)?;
            }
            None
        };
        let key = project.as_ref().map(ProjectTarget::key);
        if let Some(panel) = self.project_terminals.panel_mut(key.as_deref()) {
            panel.motion_revision = panel.motion_revision.wrapping_add(1);
        }
        if self.palette.open || self.focus == Focus::Palette {
            self.palette.close();
            self.focus = if self.settings.open { Focus::Settings } else { self.settings.return_focus };
        }
        self.project_terminals.fullscreen = Some(Fullscreen {
            project,
            focus: self.focus,
            settings: std::mem::take(&mut self.settings.open),
            usage: std::mem::take(&mut self.usage_page.open),
            menu: self.composer_menu.take(),
            editor: self.workspace_editor.take(),
        });
        self.focus = Focus::Terminal;
        Ok(())
    }

    pub(super) fn toggle_project_terminal(&mut self) -> Result<(), String> {
        let project = self.project_target()?;
        let panel = self.project_terminals.projects.entry(project.key()).or_default();
        if panel.open {
            panel.open = false;
            panel.closed_at = Some(Instant::now());
            panel.motion_revision = panel.motion_revision.wrapping_add(1);
            self.focus_composer();
        } else {
            if panel.tabs.is_empty() {
                self.spawn_shell_tab(Some(project))?;
            } else {
                panel.open = true;
                panel.closed_at = None;
                panel.motion_revision = panel.motion_revision.wrapping_add(1);
            }
            self.focus = Focus::Terminal;
        }
        Ok(())
    }

    pub(super) fn add_project_terminal(&mut self) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        self.spawn_shell_tab(project)?;
        self.focus = Focus::Terminal;
        Ok(())
    }

    /// 新しい端末タブを開き、コマンドを実行する。
    pub(super) fn open_terminal_command(&mut self, command: String) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        let key = project.as_ref().map(ProjectTarget::key);
        self.spawn_shell_tab(project)?;
        self.focus = Focus::Terminal;
        let panel = match &key {
            Some(key) => self.project_terminals.projects.get(key),
            None => Some(&self.project_terminals.independent),
        };
        if let Some(tab) = panel.and_then(|panel| panel.tabs.last()) {
            tab.worker.send(Command::Write(format!("{command}\r").into_bytes()));
        }
        Ok(())
    }

    fn spawn_shell_tab(&mut self, project: Option<ProjectTarget>) -> Result<(), String> {
        let key = project.as_ref().map(ProjectTarget::key);
        let id = self.terminal_workers.id();
        let worker = self.terminal_workers.start(Target::Panel(key.clone(), id), move || {
            let (choice, cwd) = match project {
                Some(ProjectTarget::Local(project)) => (project.shell()?, Some(project.cwd)),
                Some(ProjectTarget::Remote { directory, agent, .. }) => {
                    let (io, title) = agent.open_terminal(&directory)?;
                    return Ok((Backend::Project(Box::new(ProjectTerminal::new(io))), Some(Started::Project(title))));
                }
                None => hisyocode_core::terminal::home_shell()?,
            };
            let io = spawn_shell(&choice, cwd.as_deref(), HostOs::current())?;
            let title = if matches!(choice.location, Location::Wsl { .. }) {
                choice.label
            } else {
                choice.id
            };
            Ok((Backend::Project(Box::new(ProjectTerminal::new(io))), Some(Started::Project(title))))
        })?;
        let panel = match key {
            Some(key) => self.project_terminals.projects.entry(key).or_default(),
            None => &mut self.project_terminals.independent,
        };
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
        if !self.desktop_services || self.unread.focused {
            self.request_terminal_frames();
        }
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
        if !self.settings.open && !self.usage_page.open {
            if let Some(tab) = self.visible_project_tab_mut() {
                tab.worker.draw();
            }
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
            Target::Panel(key, id) => {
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
                let Some(panel) = self.project_terminals.panel_mut(key.as_deref()) else {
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
                        if visible && !panel.open {
                            self.leave_fullscreen_terminal();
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
                let account_finished = matches!(&message.event, Event::Exited | Event::Closed(_))
                    && self.settings.account_login_finished(id);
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
                    _ => return account_finished,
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
        let fullscreen = self.fullscreen_terminal();
        let Ok(project) = self.terminal_tab_project() else {
            return;
        };
        let key = project.map(|project| project.key());
        let Some(panel) = self.project_terminals.panel_mut(key.as_deref()) else {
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
        let width = px(chat_width) - crate::theme::SP_3 * 2.;
        let height = if fullscreen {
            window.viewport_size().height
        } else {
            px(panel.prefs.height.clamp(MIN_HEIGHT, max_height(window)) - RESIZE_HANDLE_HEIGHT)
        } - CONTROL_H.to_pixels(rem) - crate::theme::SP_2;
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

    fn closing_project_terminal(&self) -> Option<(&Panel, &Tab)> {
        let key = self.terminal_project().ok()?.key();
        let panel = self.project_terminals.projects.get(&key)?;
        (!panel.open && panel.closed_at.is_some_and(|closed| closed.elapsed() < crate::theme::MOTION_FAST))
            .then(|| panel.tabs.get(panel.active).map(|tab| (panel, tab))).flatten()
    }

    pub(super) fn project_terminal_drawing(&self, window: &Window, cx: &gpui::App) -> bool {
        self.project_terminal_open() || window.is_window_active() && !crate::theme::reduce_motion(cx)
            && self.closing_project_terminal().is_some()
    }

    pub(super) fn render_project_terminal(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let visible = self.visible_project_terminal();
        let Some((panel, tab)) = visible.or_else(|| self.closing_project_terminal()) else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let fullscreen = self.fullscreen_terminal();
        let viewport_height = window.viewport_size().height;
        let widths = self.window_widths(window);
        let drawer_width = px(widths.conversation + widths.panel);
        let key = self.terminal_tab_project().expect("visible terminal").map(|project| project.key());
        let drag_key = key.clone();
        let height = panel.prefs.height.clamp(MIN_HEIGHT, max_height(window));
        let drawer_height = px(height);
        let motion_revision = panel.motion_revision;
        let closing = visible.is_none();

        let body = div()
            .id("project-terminal")
            .debug_selector(|| "project-terminal".into())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .when(fullscreen, |body| body.flex_shrink_0().h(viewport_height).w(drawer_width))
            .when(!fullscreen, |body| body.h(drawer_height).w(drawer_width))
            .bg(rgb(theme.log))
            .when_some(drag_key.filter(|_| !fullscreen), |body, drag_key| body.child(
                div()
                    .id("terminal-resize")
                    .h(crate::theme::SP_1)
                    .flex_shrink_0()
                    .border_t_1()
                    .border_color(rgb(theme.line_strong))
                    .cursor(CursorStyle::ResizeUpDown)
                    .hover(|bar| bar.bg(rgb(theme.bg[2])))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, _| {
                            this.project_terminals.drag =
                                Some((drag_key.clone(), event.position.y, height));
                        }),
                    ),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .h(CONTROL_H)
                    .flex_shrink_0()
                    .gap_1()
                    .px(crate::theme::SP_3)
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child({
                        let tabs = crate::ui::tabs("terminal-tabs", theme);
                        tabs.row(panel.tabs.iter().enumerate().map(|(index, tab)| {
                                let key = key.clone();
                                let close_key = key.clone();
                                let tab_id = tab.id;
                                let tab_width = crate::theme::TEXT_SM.to_pixels(window.rem_size())
                                    * tab.title.chars().count() as f32
                                    + crate::theme::CONTROL_SM_H.to_pixels(window.rem_size())
                                    + crate::theme::SP_4;
                                let tab = div()
                                    .id(("terminal-tab", tab.id))
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(tabs.item(
                                        ("terminal-select", tab.id),
                                        tab.title.clone(),
                                        panel.active == index,
                                        true,
                                    )
                                            .on_click(cx.listener(
                                                move |this, _: &ClickEvent, window, cx| {
                                                    if let Some(panel) = this
                                                        .project_terminals
                                                        .panel_mut(key.as_deref())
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
                                            )))
                                    .child(crate::ui::icon_close_button(("terminal-close", tab.id), "タブを閉じる", theme)
                                        .on_click(
                                            cx.listener(move |this, _: &ClickEvent, _, cx| {
                                                if let Some(panel) = this
                                                    .project_terminals
                                                    .panel_mut(close_key.as_deref())
                                                {
                                                    if let Some(index) = panel
                                                        .tabs
                                                        .iter()
                                                        .position(|item| item.id == tab_id)
                                                    {
                                                        let tab = panel.remove(index);
                                                        let empty = !panel.open;
                                                        this.project_terminals.closing.insert(tab.id);
                                                        tab.worker.close();
                                                        if empty {
                                                            if this.fullscreen_terminal() {
                                                                this.leave_fullscreen_terminal();
                                                            } else {
                                                                this.focus_composer();
                                                            }
                                                        }
                                                        this.last_error = None;
                                                        cx.notify();
                                                    }
                                                }
                                            }),
                                        ));
                                if crate::theme::reduce_motion(cx) {
                                    tab.into_any_element()
                                } else {
                                    tab.with_animation(("terminal-tab-entry", tab_id), Animation::new(crate::theme::MOTION_FAST)
                                        .with_easing(crate::theme::ease_out), move |tab, progress| {
                                            tab.max_w(tab_width * progress).opacity(progress).overflow_hidden()
                                        }).into_any_element()
                                }
                            }))
                            .min_w_0()
                            .overflow_x_scroll()
                    })
                    .child(
                        crate::ui::icon_button("terminal-add", crate::ui::Icon::Plus, "タブを追加",
                            crate::ui::ButtonVariant::Ghost, false, true, theme).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| {
                                let _ = this.dispatch("terminal.add");
                                this.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        ),
                    )
                    .child(div().flex_1())
                    .when(!fullscreen, |bar| bar.child(crate::ui::icon_button(
                        "terminal-cite", crate::ui::Icon::Copy, "会話に貼る",
                        crate::ui::ButtonVariant::Ghost, false, true, theme,
                    ).on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        let _ = this.dispatch("composer.citeTerminal");
                        cx.notify();
                    }))))
                    .child(crate::ui::icon_button(
                        "terminal-maximize", if fullscreen { crate::ui::Icon::Minimize2 } else { crate::ui::Icon::Maximize2 },
                        if fullscreen { "元の表示に戻す" } else { "全画面" },
                        crate::ui::ButtonVariant::Ghost, fullscreen, true, theme,
                    ).on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.last_error = this.toggle_fullscreen_terminal(true).err();
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
                    .when(!fullscreen, |bar| bar.child(
                        crate::ui::icon_close_button("terminal-hide", "閉じる", theme)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let _ = this.dispatch("terminal.toggle");
                                cx.notify();
                            })),
                    )),
            )
            .child(self.render_terminal_grid(tab, window, cx));
        if crate::theme::reduce_motion(cx) || !window.is_window_active() {
            body.into_any_element()
        } else {
            div()
                .id(("project-terminal-motion-mask", motion_revision))
                .flex()
                .flex_col()
                .flex_shrink_0()
                .min_w_0()
                .overflow_hidden()
                .when(fullscreen, |mask| mask.flex_1().min_w_0())
                .when(!fullscreen, |mask| mask.w(drawer_width))
                .h(if fullscreen || closing { drawer_height } else { px(0.) })
                .mt(if fullscreen { viewport_height - drawer_height } else { px(0.) })
                .child(body)
                .when(closing, |mask| mask.child(div().absolute().inset_0().occlude()))
                .with_animation(("project-terminal-drawer", motion_revision),
                    Animation::new(if closing { crate::theme::MOTION_FAST } else { crate::theme::MOTION_BASE })
                        .with_easing(if closing { crate::theme::ease_exit } else { crate::theme::ease_out }),
                    move |body, progress| {
                    let height = if closing {
                        drawer_height * (1. - progress)
                    } else if fullscreen {
                        drawer_height + (viewport_height - drawer_height) * progress
                    } else {
                        drawer_height * progress
                    };
                    let offset = if fullscreen { viewport_height * (1. - progress) } else { px(0.) };
                    body.mt(offset).h(height).opacity(if closing { 1. - progress } else { progress })
                }).into_any_element()
        }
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
        let mouse_up_bounds = bounds.clone();
        let scroll_bounds = bounds.clone();
        let mouse = tab.grid.style.map_or(TerminalMode::empty(), |style| style.mouse);
        let reporting = mouse.intersects(TerminalMode::MOUSE_MODE);
        let entity = cx.entity();

        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .mx(crate::theme::SP_3)
            .mt(crate::theme::SP_2)
            .relative()
            .overflow_hidden()
            .id(("terminal-grid", tab.id))
            .debug_selector(|| "terminal-grid".into())
            .cursor(CursorStyle::IBeam)
            .on_any_mouse_down(cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                if let Some(tab) = this.visible_project_tab_mut().filter(|tab| tab.id == tab_id) {
                    let (row, col, right) = mouse_cell(event.position, mouse_down_bounds.get(), cell);
                    if reporting {
                        if let Some(button) = mouse_button(event.button) {
                            tab.report_mouse(mouse, button, false, event.modifiers, row, col);
                        }
                    } else if event.button == MouseButton::Left {
                        tab.selecting = true;
                        tab.worker.send(Command::Select(row, col, right, false));
                    }
                    this.focus = Focus::Terminal;
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                }
            }))
            .when(reporting, |grid| grid.capture_any_mouse_up(cx.listener(move |this, event: &gpui::MouseUpEvent, _, _| {
                if let Some(tab) = this.visible_project_tab_mut().filter(|tab| tab.id == tab_id) {
                    if let Some(button) = mouse_button(event.button) {
                        let (row, col, _) = mouse_cell(event.position, mouse_up_bounds.get(), cell);
                        tab.report_mouse(mouse, button, true, event.modifiers, row, col);
                    }
                }
            })))
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, _| {
                if let Some(tab) = this.visible_project_tab_mut().filter(|tab| tab.id == tab_id) {
                    if mouse.contains(TerminalMode::MOUSE_MOTION)
                        || (mouse.contains(TerminalMode::MOUSE_DRAG) && event.pressed_button.is_some())
                    {
                        let (row, col, _) = mouse_cell(event.position, bounds.get(), cell);
                        let button = event.pressed_button.and_then(mouse_button).unwrap_or(3);
                        tab.report_mouse(mouse, 32 + button, false, event.modifiers, row, col);
                    } else if tab.selecting && event.pressed_button == Some(MouseButton::Left) {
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
                    if reporting {
                        let (row, col, _) = mouse_cell(event.position, scroll_bounds.get(), cell);
                        for _ in 0..lines.unsigned_abs() {
                            tab.report_mouse(mouse, if lines > 0 { 64 } else { 65 }, false, event.modifiers, row, col);
                        }
                    } else if lines != 0 {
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

fn mouse_button(button: MouseButton) -> Option<u8> {
    match button {
        MouseButton::Left => Some(0),
        MouseButton::Middle => Some(1),
        MouseButton::Right => Some(2),
        MouseButton::Navigate(_) => None,
    }
}

impl Tab {
    fn report_mouse(&self, mode: TerminalMode, button: u8, release: bool, mods: Modifiers, row: usize, col: usize) {
        let row = row.min(self.grid.rows.len().saturating_sub(1));
        let col = col.min(self.grid.rows.first().map_or(0, |cells| cells.len().saturating_sub(1)));
        let modifiers = 4 * u8::from(mods.shift) + 8 * u8::from(mods.alt) + 16 * u8::from(mods.control);
        let bytes = if mode.contains(TerminalMode::SGR_MOUSE) {
            let ending = if release { 'm' } else { 'M' };
            format!("\x1b[<{};{};{}{ending}", button + modifiers, col + 1, row + 1).into_bytes()
        } else {
            let button = if release { 3 } else { button };
            let mut bytes = vec![27, b'[', b'M', 32 + button + modifiers];
            for coord in [col, row] {
                if mode.contains(TerminalMode::UTF8_MOUSE) && coord < 2015 {
                    let ch = char::from_u32(33 + coord as u32).unwrap();
                    bytes.extend_from_slice(ch.encode_utf8(&mut [0; 4]).as_bytes());
                } else if coord < 223 {
                    bytes.push(33 + coord as u8);
                } else {
                    return;
                }
            }
            bytes
        };
        self.worker.send(Command::Write(bytes));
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
    let (modifiers, key) = if let Some(prefix) = stroke.strip_suffix("--") {
        (prefix, "-")
    } else {
        stroke.rsplit_once('-').unwrap_or(("", stroke))
    };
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
        "space" | "@" | "2" if ctrl => 0,
        "[" | "3" if ctrl => 27,
        "\\" | "4" if ctrl => 28,
        "]" | "5" if ctrl => 29,
        "^" | "6" if ctrl => 30,
        "_" | "-" | "7" if ctrl => 31,
        "?" | "8" if ctrl => 127,
        "space" if alt => b' ',
        _ => match key.as_bytes() {
            [letter @ b'a'..=b'z'] if ctrl => letter - b'a' + 1,
            [letter @ b'a'..=b'z'] if alt && shift => letter.to_ascii_uppercase(),
            [byte] if alt && byte.is_ascii_graphic() => *byte,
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
        let worker = workers.start(Target::Panel(Some(key.into()), id), move || {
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

    struct InputSpy(Arc<std::sync::Mutex<Vec<u8>>>, Vec<u8>);
    impl ShellIo for InputSpy {
        fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(())
        }
        fn read(&mut self) -> Result<Vec<u8>, String> {
            Ok(std::mem::take(&mut self.1))
        }
        fn close(&mut self) -> Result<(), String> {
            Ok(())
        }
    }

    #[gpui::test]
    fn project_terminal_receives_control_keys_and_committed_ime_text(cx: &mut gpui::TestAppContext) {
        use gpui::{ElementInputHandler, InputHandler};
        use hisyocode_core::ui_prefs::TextSize;
        use std::sync::Mutex;

        let written = Arc::new(Mutex::new(Vec::new()));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.new_thread.open = true;
            root.new_thread.cwd = std::env::current_dir().unwrap().to_string_lossy().into_owned();
            root.focus = Focus::Terminal;
            let key = root.terminal_project().unwrap().key();
            let panel = root.project_terminals.projects.entry(key.clone()).or_default();
            push_test_tab(&mut root.terminal_workers, panel, &key, "sh", InputSpy(written.clone(), Vec::new()));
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

    #[gpui::test]
    fn project_terminal_drawer_sits_below_composer_and_spans_right_panel(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.new_thread.open = true;
            root.new_thread.cwd = std::env::temp_dir().display().to_string();
            let key = root.terminal_project().unwrap().key();
            let panel = root.project_terminals.projects.entry(key.clone()).or_default();
            push_test_tab(
                &mut root.terminal_workers,
                panel,
                &key,
                "sh",
                MemoryShell::default(),
            );
            root.show_panel_tab(crate::root::right_panel::PanelTab::Diff);
            root
        });
        cx.simulate_resize(size(px(1280.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        let terminal = cx.debug_bounds("project-terminal").expect("terminal drawer");
        let composer = cx.debug_bounds("composer").expect("composer");
        let sidebar_resize = cx.debug_bounds("sidebar-resize").expect("sidebar edge");
        let right_panel = cx.debug_bounds("right-panel").expect("right panel");
        assert!(terminal.top() > composer.bottom());
        assert!(right_panel.bottom() <= terminal.top());
        assert!((terminal.left() - sidebar_resize.right()).abs() <= px(1.));
        assert_eq!(terminal.right(), px(1280.));
        assert_eq!(
            terminal.size.width,
            right_panel.size.width + (right_panel.left() - terminal.left())
        );

        let tab_id = view.update(cx, |root, cx| {
            let id = root.visible_project_terminal().unwrap().1.id;
            root.toggle_fullscreen_terminal(true).unwrap();
            cx.notify();
            id
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let maximized = cx.debug_bounds("project-terminal").unwrap();
        assert_eq!((maximized.top(), maximized.bottom()), (px(0.), px(720.)));
        assert_eq!(maximized.left(), terminal.left());
        assert_eq!(maximized.right(), terminal.right());

        let home = tempfile::tempdir().unwrap();
        let project = cx.update(|window, cx| {
            view.update(cx, |root, cx| {
                root.term_base = Some(home.path().to_owned());
                root.allow_project_actions().unwrap();
                root.ensure_focus(cx).focus(window);
                cx.notify();
                root.action_project().unwrap()
            })
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("confirm-no").is_some());
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |root, _| assert!(root.pending_confirm.is_none()));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(cx.debug_bounds("project-terminal"), Some(maximized));
        assert_eq!(hisyocode_core::project_actions::permission(home.path(), &project).unwrap(), Some(false));

        view.update(cx, |root, cx| {
            assert_eq!(root.visible_project_terminal().unwrap().1.id, tab_id);
            assert!(root.project_terminals.independent.tabs.is_empty());
            root.dispatch("terminal.fullscreen").unwrap();
            assert_eq!(root.visible_project_terminal().unwrap().1.id, tab_id);
            root.term_base = None;
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(cx.debug_bounds("project-terminal").unwrap(), terminal);

        view.update(cx, |root, cx| {
            root.fill.prefs.right_panel.open = false;
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let terminal = cx.debug_bounds("project-terminal").expect("terminal drawer without right panel");
        let composer = cx.debug_bounds("composer").expect("composer without right panel");
        assert!(terminal.top() > composer.bottom());
        assert!((terminal.left() - sidebar_resize.right()).abs() <= px(1.));
        assert_eq!(terminal.right(), px(1280.));
    }

    #[gpui::test]
    fn independent_fullscreen_owns_the_workspace_and_routes_input(cx: &mut gpui::TestAppContext) {
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            assert!(root.terminal_project().is_err());
            let id = root.terminal_workers.id();
            let spy = InputSpy(written.clone(), b"\x1b[?1002h\x1b[?1006h\x1b[38;5;196;48;2;1;2;3mX".to_vec());
            let worker = root.terminal_workers.start(Target::Panel(None, id), move || {
                Ok((Backend::Project(Box::new(ProjectTerminal::new(Box::new(spy)))), None))
            }).unwrap();
            root.project_terminals.independent.push(id, worker, "sh".into(), None);
            root.show_panel_tab(crate::root::right_panel::PanelTab::Diff);
            root
        });
        cx.simulate_resize(size(px(1280.), px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let composer = cx.debug_bounds("composer").unwrap();
        let panel = cx.debug_bounds("right-panel").unwrap();
        let shortcut = crate::keys::FULLSCREEN_TERMINAL;
        cx.simulate_keystrokes(shortcut);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let body = cx.debug_bounds("project-terminal").unwrap();
        let edge = cx.debug_bounds("sidebar-resize").unwrap().right();
        assert_eq!(body.left(), edge + px(1.)); // サイドバーの右罫線
        assert_eq!((body.top(), body.right(), body.bottom()), (px(0.), px(1280.), px(720.)));
        assert!(body.contains(&composer.center()) && body.contains(&panel.center()));

        cx.simulate_keystrokes("a escape tab ctrl-c ctrl-d ctrl-z ctrl-[ f5 up alt-x ctrl-k");
        let dims = |root: &RootView| {
            let rows = &root.visible_project_terminal().unwrap().1.grid.rows;
            (rows.first().map_or(0, |row| row.len()), rows.len())
        };
        let before = view.update(cx, |root, _| {
            root.wait_for_terminal_test(|root| written.lock().unwrap().as_slice()
                == b"a\x1b\t\x03\x04\x1a\x1b\x1b[15~\x1b[A\x1bx\x0b" && dims(root).1 > 24);
            dims(root)
        });
        view.update(cx, |root, _| {
            root.wait_for_terminal_test(|root| {
                let grid = &root.visible_project_terminal().unwrap().1.grid;
                grid.style.is_some_and(|s| s.mouse.contains(TerminalMode::SGR_MOUSE))
                    && grid.rows[0][0].fg == 0xff0000 && grid.rows[0][0].bg == 0x010203
            });
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let corner = cx.debug_bounds("terminal-grid").unwrap().origin + point(px(1.), px(1.));
        cx.simulate_click(corner, Modifiers::default());
        view.update(cx, |root, _| {
            root.wait_for_terminal_test(|_| written.lock().unwrap().ends_with(b"\x1b[<0;1;1M\x1b[<0;1;1m"));
        });
        cx.simulate_resize(size(px(1500.), px(900.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.update(cx, |root, _| root.wait_for_terminal_test(|root| {
            let after = dims(root);
            after.0 > before.0 && after.1 > before.1
        }));
        cx.simulate_keystrokes(shortcut);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| assert!(!root.project_terminal_open()));
        assert!(cx.debug_bounds("composer").is_some());
        cx.simulate_keystrokes(shortcut);
        cx.simulate_keystrokes("b");
        view.update(cx, |root, _| root.wait_for_terminal_test(|_| written.lock().unwrap().ends_with(b"b")));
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
        let worker = root.terminal_workers.start(Target::Panel(Some(key), failed), || Err("cannot start shell".into())).unwrap();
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
