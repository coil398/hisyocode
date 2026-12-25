use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use gpui::prelude::*;
use gpui::{
    canvas, div, fill, outline, point, px, rgb, size, Animation, AnimationExt, Bounds, ClickEvent, Context, CursorStyle,
    FontFeatures, FontStyle, FontWeight, Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels,
    Point, ScrollWheelEvent, Size, StrikethroughStyle, TextRun, UnderlineStyle, Window,
};
use hisyocode_core::agent::location::{HostOs, Location};
use hisyocode_core::project::project_actions::ProjectAction;
use hisyocode_core::terminal::{
    spawn_shell, ProjectDirectory, ProjectTerminal, SearchOptions, ShellChoice, TerminalCursorShape, TerminalFlags,
    TerminalLink, TerminalMode,
};
use hisyocode_server::rpc::agent_rpc::RemoteDirectory;
use serde::{Deserialize, Serialize};

use super::terminal_worker::{self, Command, Event, Frame, Grid, Handle, Mark, Message, Started, Target};
use super::{terminal_input_field, Focus, InputField, RootView};
use crate::remote::RemoteAgent;
use crate::theme::{CONTROL_H, TEXT_XS, Theme, text_units};

mod grid;
mod menu_search;
mod target;
mod view;

use grid::{
    CellMetrics, GridPaintStats, PaintCache, TextStyle, cached_cell_size, grid_dimensions,
    max_height, mouse_button, mouse_cell, paint_grid, terminal_font, terminal_key,
    terminal_path_text, terminal_tab_title,
};
pub(in crate::root) use grid::is_terminal_only;
pub(crate) use target::CheckpointFolders;
pub(in crate::root) use target::{ProjectTarget, repo_targets};

const MIN_HEIGHT: f32 = 112.;
const ROW_HEIGHT: gpui::Rems = text_units(18.);
const RESIZE_HANDLE_HEIGHT: f32 = 4.;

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
pub(in crate::root) struct ProjectTerminals {
    projects: BTreeMap<String, Panel>,
    independent: Panel,
    independent_drawer: bool,
    fullscreen: Option<Fullscreen>,
    drag: Option<(String, Pixels, f32)>,
    closing: BTreeSet<usize>,
    pub(in crate::root) search: Option<TermSearch>,
    menu: Option<TerminalMenu>,
    cell_size: Cell<Option<CellMetrics>>,
}

/// 出力の検索バー。開いているタブの出力を探す。
pub(in crate::root) struct TermSearch {
    tab_id: usize,
    pub(in crate::root) query: String,
    options: SearchOptions,
    status: Option<(usize, usize)>,
    invalid: bool,
}

/// タブ列の「＋」の隣のメニュー。シェルとフォルダの保存したコマンド。
struct TerminalMenu {
    shells: Vec<ShellChoice>,
    actions: Vec<ProjectAction>,
    default: Option<String>,
    loading: bool,
}

/// フォルダの実行を許可したあとに続ける操作。
pub(in crate::root) enum ActionStart {
    Resident(String),
    TerminalTab(String),
    TerminalPresets,
}

/// 新しいタブで動かすもの。
enum TabLaunch {
    Shell(Option<String>),
    Action(ProjectAction),
    GitLogin { query: String, cwd: Option<PathBuf> },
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
    split: Option<Split>,
}

fn should_restore_project_scrollback(panel: Option<&Panel>) -> bool {
    panel.is_none_or(|panel| panel.tabs.is_empty())
}

/// 並べて表示する二つ目のタブ。`vertical` は上下、そうでなければ左右。
struct Split {
    id: usize,
    vertical: bool,
    second: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum TerminalUpdate {
    None,
    TerminalOnly,
    Root,
}

impl From<bool> for TerminalUpdate {
    fn from(changed: bool) -> Self {
        if changed { Self::Root } else { Self::None }
    }
}

struct Tab {
    id: usize,
    title: String,
    worker: Handle,
    grid: Grid,
    frame_pending: bool,
    paint_cache: PaintCache,
    starting: Option<TabStart>,
    colors: Option<(u32, u32)>,
    selecting: bool,
    wheel_pixels: f32,
    size: Option<(gpui::Size<Pixels>, Pixels)>,
    hover: Option<(usize, usize)>,
    wsl: bool,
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
            frame_pending: false,
            paint_cache: PaintCache::default(),
            starting,
            colors: None,
            selecting: false,
            wheel_pixels: 0.,
            size: None,
            hover: None,
            wsl: false,
        });
        self.active = self.tabs.len() - 1;
        self.open = true;
        self.closed_at = None;
    }

    fn remove(&mut self, index: usize) -> Tab {
        let was_active = index == self.active;
        let tab = self.tabs.remove(index);
        self.active =
            (self.active - usize::from(index < self.active)).min(self.tabs.len().saturating_sub(1));
        self.open = self.open && !self.tabs.is_empty();
        if let Some(split) = &self.split {
            let second = self.tabs.iter().position(|tab| tab.id == split.id);
            match second {
                Some(second) if was_active => self.active = second,
                Some(second) if second != self.active => return tab,
                _ => {}
            }
            self.split = None;
        }
        tab
    }

    fn split_index(&self) -> Option<usize> {
        let split = self.split.as_ref()?;
        self.tabs.iter().position(|tab| tab.id == split.id).filter(|index| *index != self.active)
    }

    /// 入力が届くタブ。
    fn focused(&self) -> usize {
        match (self.split_index(), self.split.as_ref()) {
            (Some(index), Some(split)) if split.second => index,
            _ => self.active,
        }
    }

    /// 画面に出ているタブ。一つ目が先。
    fn visible_ids(&self) -> Vec<usize> {
        let mut ids: Vec<usize> = self.tabs.get(self.active).map(|tab| tab.id).into_iter().collect();
        ids.extend(self.split_index().map(|index| self.tabs[index].id));
        ids
    }

    fn focus(&mut self, id: usize) {
        if let Some(split) = &mut self.split {
            split.second = split.id == id;
        }
    }

    /// タブ列から選んだタブを、入力の届く側に出す。
    fn select(&mut self, id: usize) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == id) else { return };
        if self.visible_ids().contains(&id) {
            self.focus(id);
        } else if self.split_index().is_some() && self.focused() != self.active {
            if let Some(split) = &mut self.split {
                split.id = id;
            }
        } else {
            self.active = index;
        }
    }
}

pub(crate) struct LoginTerminal {
    pub(in crate::root) id: usize,
    pub(in crate::root) worker: Handle,
    title: String,
    pub(in crate::root) grid: Grid,
    paint_cache: PaintCache,
    size: Option<(Size<Pixels>, Pixels)>,
    colors: Option<(u32, u32)>,
    selecting: bool,
    hover: Option<(usize, usize)>,
    wheel_pixels: f32,
    frame_pending: bool,
    detected_url: Option<String>,
    copied_url_at: Option<Instant>,
}

impl LoginTerminal {
    pub(in crate::root) fn new(id: usize, worker: Handle, title: String) -> Self {
        Self {
            id,
            worker,
            title,
            grid: Grid::default(),
            paint_cache: PaintCache::default(),
            size: None,
            colors: None,
            selecting: false,
            hover: None,
            wheel_pixels: 0.,
            frame_pending: false,
            detected_url: None,
            copied_url_at: None,
        }
    }
}

pub(in crate::root) struct PendingLogin {
    pub terminal: LoginTerminal,
    pub previous_focus: Focus,
    pub palette_query: Option<String>,
}

#[derive(PartialEq, Eq)]
pub(in crate::root) struct CitationDestination {
    pub(in crate::root) thread: Option<hisyocode_core::threads::ThreadKey>,
    pub(in crate::root) remote: Option<(String, super::ThreadId)>,
    pub(in crate::root) fresh: bool,
    pub(in crate::root) project: Option<String>,
}

impl ProjectTerminals {
    pub(in crate::root) fn load(home: &Path) -> Self {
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

    pub(crate) fn fullscreen_terminal(&self) -> bool {
        self.project_terminals.fullscreen.is_some()
    }

    pub(in crate::root) fn terminal_tab_project(&self) -> Result<Option<ProjectTarget>, String> {
        if let Some(full) = &self.project_terminals.fullscreen {
            return Ok(full.project.clone());
        }
        match self.project_target() {
            Err(_) if self.project_terminals.independent_drawer => Ok(None),
            project => project.map(Some),
        }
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
        Some((panel, panel.tabs.get(panel.focused())?))
    }

    /// 画面に出ているタブの id。
    fn visible_tab_ids(&self) -> Vec<usize> {
        self.visible_project_terminal().map(|(panel, _)| panel.visible_ids()).unwrap_or_default()
    }

    /// 画面に出ているタブのうち `id` のもの。並べたタブの入力が届かない側も含む。
    fn terminal_tab_mut(&mut self, id: usize) -> Option<&mut Tab> {
        let key = self.terminal_tab_project().ok()?.map(|project| project.key());
        let panel = self.project_terminals.panel_mut(key.as_deref())?;
        if !panel.open || !panel.visible_ids().contains(&id) {
            return None;
        }
        panel.tabs.iter_mut().find(|tab| tab.id == id)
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
        let focused = panel.focused();
        panel.tabs.get_mut(focused)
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

    pub(in crate::root) fn terminal_input_focused(&self) -> bool {
        self.pending_confirm.is_none() && self.input_target() == Some(InputField::Terminal)
    }

    fn input_terminal(&self) -> Option<&Handle> {
        if self.focus == Focus::LoginTerminal {
            self.active_login_terminal_ref().map(|terminal| &terminal.worker)
        } else {
            self.visible_project_terminal().map(|(_, tab)| &tab.worker)
        }
    }

    pub(in crate::root) fn write_terminal_key(&mut self, key: &str) -> Result<(), String> {
        let bytes = terminal_key(key, false).ok_or("unbound")?;
        if let Some(worker) = self.input_terminal() {
            worker.send(Command::Key(bytes));
        }
        Ok(())
    }

    pub(in crate::root) fn write_terminal_input(&mut self, bytes: &[u8]) {
        if let Some(worker) = self.input_terminal() {
            worker.send(Command::Write(bytes.to_vec()));
        }
    }

    pub(in crate::root) fn paste_project_terminal(&mut self, text: String) {
        if let Some((_, tab)) = self.visible_project_terminal() {
            tab.worker.send(Command::Paste(text));
        }
    }

    pub(in crate::root) fn copy_project_terminal(&self) {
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

    pub(in crate::root) fn leave_fullscreen_terminal(&mut self) {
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

    pub(in crate::root) fn toggle_fullscreen_terminal(&mut self, maximize_drawer: bool) -> Result<(), String> {
        if self.fullscreen_terminal() {
            self.leave_fullscreen_terminal();
            return Ok(());
        }
        let project = if maximize_drawer {
            self.terminal_tab_project()?
        } else {
            if self.project_terminals.independent.tabs.is_empty() {
                self.spawn_shell_tab(None, TabLaunch::Shell(None), None)?;
            }
            None
        };
        let key = project.as_ref().map(ProjectTarget::key);
        if let Some(panel) = self.project_terminals.panel_mut(key.as_deref()) {
            panel.open = true;
            panel.closed_at = None;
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

    pub(in crate::root) fn toggle_project_terminal(&mut self) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        let panel = match &project {
            Some(project) => self.project_terminals.projects.entry(project.key()).or_default(),
            None => &mut self.project_terminals.independent,
        };
        if panel.open {
            panel.open = false;
            panel.closed_at = Some(Instant::now());
            panel.motion_revision = panel.motion_revision.wrapping_add(1);
            self.focus_composer();
        } else {
            if panel.tabs.is_empty() {
                if let Some(project) = project {
                    self.open_project_tabs(project)?;
                } else {
                    self.spawn_shell_tab(None, TabLaunch::Shell(None), None)?;
                }
            } else {
                panel.open = true;
                panel.closed_at = None;
                panel.motion_revision = panel.motion_revision.wrapping_add(1);
            }
            self.focus = Focus::Terminal;
        }
        Ok(())
    }

    pub(in crate::root) fn add_project_terminal(&mut self) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        self.spawn_shell_tab(project, TabLaunch::Shell(None), None)?;
        self.focus = Focus::Terminal;
        Ok(())
    }

    /// 新しい端末タブを開き、コマンドを実行する。
    pub(in crate::root) fn open_terminal_command(&mut self, project: ProjectDirectory, command: String) -> Result<(), String> {
        let project = ProjectTarget::Local(project);
        let primary = self.primary_project_target()?;
        let key = project.key();
        self.spawn_shell_tab(Some(project.clone()), TabLaunch::Shell(None), None)?;
        self.select_project_repo(&primary, &project);
        self.switch_diff_repo();
        if let Some(fullscreen) = &mut self.project_terminals.fullscreen {
            fullscreen.project = Some(project);
        }
        self.focus = Focus::Terminal;
        if let Some(tab) = self.project_terminals.panel(Some(&key)).and_then(|panel| panel.tabs.last()) {
            tab.worker.send(Command::Write(format!("{command}\r").into_bytes()));
        }
        Ok(())
    }

    /// そのフォルダで最初にターミナルを開いたとき、登録したタブがあればそれを並べ、なければシェルを一つ開く。
    /// 登録があっても実行を許可していないフォルダでは、シェルを開いたうえで許可を聞く。
    fn open_project_tabs(&mut self, project: ProjectTarget) -> Result<(), String> {
        let ProjectTarget::Local(local) = &project else {
            return self.spawn_shell_tab(Some(project), TabLaunch::Shell(None), None);
        };
        let local = local.clone();
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let registered = !Self::registered_tabs(&local).is_empty();
        match hisyocode_core::project::project_actions::permission(&home, &local) {
            Ok(Some(true)) if registered => self.open_preset_tabs(local),
            Ok(None) if registered => {
                self.spawn_shell_tab(Some(project), TabLaunch::Shell(None), None)?;
                self.ask_action_permission(local, Some(ActionStart::TerminalPresets));
                Ok(())
            }
            _ => self.spawn_shell_tab(Some(project), TabLaunch::Shell(None), None),
        }
    }

    /// 実行タイミングを `terminal` にしたアクション。
    fn registered_tabs(project: &ProjectDirectory) -> Vec<ProjectAction> {
        hisyocode_core::project::project_actions::config_root(project).map(|root| {
            hisyocode_core::project::project_actions::for_when(&hisyocode_core::project::project_actions::load(&root), "terminal")
        }).unwrap_or_default()
    }

    /// 登録したタブを並べる。先頭のタブを表に出す。
    pub(in crate::root) fn open_preset_tabs(&mut self, project: ProjectDirectory) -> Result<(), String> {
        let key = ProjectTarget::Local(project.clone()).key();
        let before = self.project_terminals.projects.get(&key).map_or(0, |panel| panel.tabs.len());
        for action in Self::registered_tabs(&project) {
            self.spawn_shell_tab(Some(ProjectTarget::Local(project.clone())), TabLaunch::Action(action), None)?;
        }
        if let Some(panel) = self.project_terminals.projects.get_mut(&key) {
            panel.active = before.min(panel.tabs.len().saturating_sub(1));
        }
        Ok(())
    }

    /// 許可のあとに、保存したコマンドを新しいタブで動かす。
    pub(in crate::root) fn start_terminal_action(&mut self, project: ProjectDirectory, id: &str) -> Result<(), String> {
        let root = hisyocode_core::project::project_actions::config_root(&project)?;
        let list = hisyocode_core::project::project_actions::load(&root);
        let action = hisyocode_core::project::project_actions::find(&list, id).ok_or("アクションがありません")?.clone();
        self.spawn_shell_tab(Some(ProjectTarget::Local(project)), TabLaunch::Action(action), None)?;
        self.focus = Focus::Terminal;
        Ok(())
    }

    pub(in crate::root) fn split_project_terminal(&mut self, vertical: bool) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        let key = project.as_ref().map(ProjectTarget::key);
        if !self.project_terminals.panel(key.as_deref()).is_some_and(|panel| panel.open) {
            return Err("ターミナルを開いてください".into());
        }
        self.spawn_shell_tab(project, TabLaunch::Shell(None), Some(vertical))?;
        self.focus = Focus::Terminal;
        Ok(())
    }

    /// 並べたターミナルの間で入力先を移す。
    pub(in crate::root) fn focus_next_terminal_pane(&mut self) -> Result<(), String> {
        let key = self.terminal_tab_project()?.map(|project| project.key());
        let panel = self.project_terminals.panel_mut(key.as_deref()).ok_or("ターミナルを開いてください")?;
        if let (Some(_), Some(split)) = (panel.split_index(), &mut panel.split) {
            split.second = !split.second;
        }
        self.focus = Focus::Terminal;
        Ok(())
    }

    fn focus_terminal_pane(&mut self, id: usize) {
        if let Ok(project) = self.terminal_tab_project() {
            let key = project.map(|project| project.key());
            if let Some(panel) = self.project_terminals.panel_mut(key.as_deref()) {
                panel.focus(id);
            }
        }
    }

    pub(in crate::root) fn start_git_login_tab(&mut self, query: String, cwd: Option<PathBuf>) -> Result<(), String> {
        let project = self.terminal_tab_project().ok().flatten();
        self.spawn_shell_tab(project, TabLaunch::GitLogin { query, cwd }, None)
    }

    fn spawn_shell_tab(
        &mut self,
        project: Option<ProjectTarget>,
        launch: TabLaunch,
        split: Option<bool>,
    ) -> Result<(), String> {
        let key = project.as_ref().map(ProjectTarget::key);
        let id = self.terminal_workers.id();
        let persisted_home = self.term_base.clone();
        let home = persisted_home.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let restore_first_tab = should_restore_project_scrollback(self.project_terminals.panel(key.as_deref()));
        let restore_key = key.clone().filter(|_| matches!(&launch, TabLaunch::Shell(_)) && restore_first_tab);
        let persist_project = restore_key.clone().zip(persisted_home.clone());
        let restore_home = persisted_home.clone();
        let project_wsl = HostOs::current() == HostOs::Windows
            && matches!(&project, Some(ProjectTarget::Local(project)) if matches!(project.location, Location::Wsl { .. }));
        let worker = self.terminal_workers.start(Target::Panel(key.clone(), id), move || {
            if let TabLaunch::GitLogin { query, cwd } = launch {
                use hisyocode_core::git::githost;
                let host = if let Some(named) = githost::host_from_name(&query) {
                    named
                } else if let Some(cwd) = &cwd {
                    let remotes = githost::remotes(cwd)?;
                    remotes.iter().find(|item| item.name == "origin")
                        .or_else(|| remotes.first())
                        .map(|item| item.host.clone())
                        .ok_or("リモートがありません")?
                } else {
                    return Err("フォルダがありません".into());
                };
                let cmd = githost::login_cmd(&host)?;
                if !githost::login_available(&cmd) {
                    let name = match host {
                        githost::GitHost::GitHub => "gh",
                        githost::GitHost::GitLab => "glab",
                        _ => cmd.program.rsplit('/').next().unwrap_or(cmd.program.as_str()),
                    };
                    return Err(format!("{name} がありません"));
                }
                let launch = hisyocode_core::agent::location::LaunchSpec {
                    program: cmd.program,
                    args: cmd.args,
                    cwd,
                    env: Vec::new(),
                };
                let io = hisyocode_core::terminal::spawn_command(&launch)?;
                return Ok((ProjectTerminal::new(io), Some(Started::GitLogin(cmd.label))));
            }
            let preferred = match &launch {
                TabLaunch::Shell(Some(shell)) => Some(shell.clone()),
                TabLaunch::Shell(None) => hisyocode_core::terminal::default_shell(&home),
                TabLaunch::Action(_) => None,
                TabLaunch::GitLogin { .. } => unreachable!("handled before shell startup"),
            };
            let mut env = Vec::new();
            let (choice, cwd) = match (project, &launch) {
                (Some(ProjectTarget::Local(project)), TabLaunch::Action(action)) => {
                    let io = hisyocode_core::project::project_actions::open_terminal(&project, action)?;
                    return Ok((ProjectTerminal::new(io), Some(Started::Project(action.label.clone(), project_wsl))));
                }
                (Some(ProjectTarget::Local(project)), _) => {
                    env = hisyocode_core::project::project_ports::project_env(&home, &project);
                    (project.shell_with(preferred.as_deref())?, Some(project.cwd))
                }
                (Some(ProjectTarget::Remote { directory, agent, .. }), _) => {
                    let (io, title) = agent.open_terminal(&directory)?;
                    let mut terminal = ProjectTerminal::new(io);
                    if let (Some(home), Some(key)) = (&restore_home, &restore_key) {
                        if let Some(saved) = hisyocode_core::terminal::load_project_scrollback(home, key) { terminal.restore_scrollback(&saved); }
                    }
                    return Ok((terminal, Some(Started::Project(title, false))));
                }
                (None, TabLaunch::Action(_)) => return Err("フォルダを選んでください".into()),
                (None, _) => hisyocode_core::terminal::home_shell(preferred.as_deref())?,
            };
            let io = spawn_shell(&choice, cwd.as_deref(), HostOs::current(), &env)?;
            let wsl = HostOs::current() == HostOs::Windows && matches!(choice.location, Location::Wsl { .. });
            let title = if matches!(choice.location, Location::Wsl { .. }) {
                choice.label
            } else {
                choice.id
            };
            let mut terminal = ProjectTerminal::new(io);
            if let (Some(home), Some(key)) = (&restore_home, &restore_key) {
                if let Some(saved) = hisyocode_core::terminal::load_project_scrollback(home, key) { terminal.restore_scrollback(&saved); }
            }
            Ok((terminal, Some(Started::Project(title, wsl))))
        })?;
        if let Some((key, home)) = persist_project {
            worker.send(Command::PersistProject { home, key });
        }
        let panel = match key {
            Some(key) => self.project_terminals.projects.entry(key).or_default(),
            None => &mut self.project_terminals.independent,
        };
        let starting = TabStart {
            active: panel.tabs.get(panel.active).map(|tab| tab.id),
            open: panel.open,
            focus: self.focus,
        };
        let previous = (!panel.tabs.is_empty()).then_some(panel.active);
        panel.push(id, worker, String::new(), Some(starting));
        if let (Some(vertical), Some(previous)) = (split, previous) {
            panel.active = previous;
            panel.split = Some(Split { id, vertical, second: true });
        }
        Ok(())
    }

    pub(in crate::root) fn start_login_worker(
        &mut self,
        start: impl FnOnce() -> Result<(ProjectTerminal, Option<Started>), String> + Send + 'static,
    ) -> Result<(), String> {
        let id = self.terminal_workers.id();
        let worker = self.terminal_workers.start(Target::Login(id), start)?;
        let previous_focus = self.pending_login.as_ref().map_or(self.focus, |pending| pending.previous_focus);
        self.pending_login = Some(PendingLogin {
            terminal: LoginTerminal::new(id, worker, String::new()),
            previous_focus,
            palette_query: None,
        });
        if self.login_terminal_visible() && !self.palette.open {
            self.focus = Focus::LoginTerminal;
        }
        Ok(())
    }

    pub(in crate::root) fn login_terminal_visible(&self) -> bool {
        self.settings.open && self.settings.page() == crate::settings::Page::Providers
    }

    pub(crate) fn attach_update_terminal(&mut self, key: String, terminal: ProjectTerminal, title: String) -> Result<(), String> {
        let id = self.terminal_workers.id();
        let worker = self.terminal_workers.start(Target::Login(id), move || Ok((terminal, None)))?;
        self.login_terminals.insert(key, LoginTerminal::new(id, worker, title));
        Ok(())
    }

    pub fn apply_terminal_updates(&mut self, cx: &mut Context<Self>) -> bool {
        let _span = crate::ui_diagnostics::span("terminal.apply");
        let update = self.drain_terminal_updates(|text| {
            cx.write_to_clipboard(gpui::ClipboardItem::new_string(text));
        });
        self.drain_provider_logout_reprobes(cx);
        if !self.desktop_services || self.unread.focused || !self.visible_tab_ids().is_empty() {
            self.request_terminal_frames();
        }
        if update == TerminalUpdate::TerminalOnly {
            self.notify_terminal(cx);
        }
        update == TerminalUpdate::Root
    }

    fn drain_terminal_updates(&mut self, mut copy: impl FnMut(String)) -> TerminalUpdate {
        let mut update = TerminalUpdate::None;
        while let Ok(message) = self.terminal_workers.events.try_recv() {
            update = update.max(self.apply_terminal_update(message, &mut copy));
        }
        update
    }

    pub(in crate::root) fn request_terminal_frames(&mut self) {
        if !self.settings.open && !self.usage_page.open {
            for id in self.visible_tab_ids() {
                if let Some(tab) = self.terminal_tab_mut(id) {
                    tab.worker.draw();
                }
            }
        }
        if self.login_terminal_visible() {
            if let Some(terminal) = self.active_login_terminal_mut() {
                terminal.worker.draw();
            }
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

    fn apply_terminal_update(&mut self, message: Message, copy: impl FnOnce(String)) -> TerminalUpdate {
        match message.target {
            Target::Panel(key, id) => {
                if let Event::Closed(result) = message.event {
                    if self.project_terminals.closing.remove(&id) {
                        if let Err(error) = result {
                            self.last_error = Some(error);
                            return TerminalUpdate::Root;
                        }
                    }
                    return TerminalUpdate::None;
                }
                let visible = !self.settings.open && !self.usage_page.open && self.visible_tab_ids().contains(&id);
                let event_driven = self.terminal_workers.event_driven;
                let Some(panel) = self.project_terminals.panel_mut(key.as_deref()) else {
                    return TerminalUpdate::None;
                };
                let Some(index) = panel.tabs.iter().position(|tab| tab.id == id) else {
                    return TerminalUpdate::None;
                };
                let tab = &mut panel.tabs[index];
                match message.event {
                    Event::Started(Started::Project(title, wsl)) => {
                        tab.title = title;
                        tab.wsl = wsl;
                        tab.starting = None;
                        tab.worker.draw();
                    }
                    Event::Started(Started::GitLogin(title)) => {
                        tab.title = title.clone();
                        tab.starting = None;
                        panel.select(id);
                        panel.open = true;
                        if key.is_none() {
                            self.project_terminals.independent_drawer = true;
                        }
                        self.palette.close();
                        if self.settings.open {
                            self.close_settings();
                        }
                        self.usage_page.open = false;
                        self.focus = Focus::Terminal;
                        self.fill.note(format!("{title} を起動しました"));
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
                        self.fill.announce_error(error.lines().next().unwrap_or(&error));
                        self.last_error = Some(error);
                    }
                    Event::Frame(Frame::Grid(patch)) => {
                        tab.frame_pending = visible && event_driven;
                        if !tab.frame_pending {
                            tab.worker.drew();
                        }
                        tab.grid.apply(patch);
                        return if visible { TerminalUpdate::TerminalOnly } else { TerminalUpdate::None };
                    }
                    Event::Error(error) => self.last_error = Some(error),
                    Event::Selection(Some(text)) if visible => {
                        copy(text);
                        return TerminalUpdate::None;
                    }
                    Event::Excerpt(result) if visible => return self.finish_terminal_excerpt(result).into(),
                    Event::Search { status, invalid } => {
                        let Some(search) = self.project_terminals.search.as_mut().filter(|search| search.tab_id == id) else {
                            return TerminalUpdate::None;
                        };
                        search.status = status;
                        search.invalid = invalid;
                        return TerminalUpdate::TerminalOnly;
                    }
                    Event::Link(link) if visible => {
                        self.open_terminal_link(link);
                    }
                    _ => return TerminalUpdate::None,
                }
                TerminalUpdate::Root
            }
            Target::Login(id) => {
                let visible = self.login_terminal_visible()
                    && self.active_login_terminal_ref().is_some_and(|terminal| terminal.id == id);
                let pending = self.pending_login.as_ref().is_some_and(|pending| pending.terminal.id == id);
                let account_finished = matches!(&message.event, Event::Exited(_) | Event::Closed(_))
                    && self.settings.account_login_finished(id);
                let logout_finished = matches!(&message.event, Event::Exited(_) | Event::Closed(_))
                    && self.settings.provider_logout_finished(id);
                match message.event {
                    Event::Exited(0) => {
                        if !self.login_terminals.values().any(|terminal| terminal.id == id) {
                            return (account_finished || logout_finished).into();
                        }
                        let was_active = self.active_login_terminal.as_ref().is_some_and(|key| {
                            self.login_terminals.get(key).is_some_and(|terminal| terminal.id == id)
                        });
                        self.login_terminals.retain(|_, terminal| terminal.id != id);
                        if was_active {
                            self.active_login_terminal = None;
                            if self.pending_login.is_none() && self.focus == Focus::LoginTerminal {
                                self.focus = if self.settings.open { Focus::Settings } else { Focus::Composer };
                                self.settings.focus_nav = self.settings.open;
                            }
                        }
                        return TerminalUpdate::Root;
                    }
                    Event::Started(Started::Login { key, title, note }) if pending => {
                        let mut pending = self.pending_login.take().expect("matching login");
                        pending.terminal.title = title;
                        self.login_terminals.insert(key.clone(), pending.terminal);
                        self.active_login_terminal = Some(key);
                        if let Some(note) = note {
                            self.settings.provider_status_loaded = false;
                            self.fill.note(note);
                        }
                        let palette_login = self.palette.open
                            && self.palette.argument.is_some_and(|(id, _)| id == "provider.login")
                            && pending.palette_query.as_deref() == Some(self.palette.query.trim());
                        if palette_login {
                            self.palette.close();
                            self.clear_diff_comment_target();
                            self.open_settings();
                            self.settings.select_page(crate::settings::Page::Providers);
                            self.remember_settings_page();
                            self.focus = Focus::LoginTerminal;
                        }
                    }
                    Event::StartFailed(error) if pending => {
                        let logout = self.settings.provider_logout_discard(id);
                        let pending = self.pending_login.take().expect("matching login");
                        if self.focus == Focus::LoginTerminal {
                            self.focus = pending.previous_focus;
                        }
                        let logout_key = logout.and_then(|(kind, location)| {
                            hisyocode_core::providers::provider_status::providers()
                                .find(|(_, provider)| *provider == kind)
                                .map(|(display_name, _)| crate::root::provider_updates::terminal_key(display_name, &location))
                        });
                        if let Some(key) = logout_key {
                            self.settings.provider_logout_errors.insert(key, error);
                        } else {
                            self.fill.announce_error(error.lines().next().unwrap_or(&error));
                            self.last_error = Some(error);
                        }
                    }
                    Event::Frame(Frame::Grid(patch)) => {
                        let event_driven = self.terminal_workers.event_driven;
                        let terminal = if pending {
                            self.pending_login.as_mut().map(|pending| &mut pending.terminal)
                        } else {
                            self.login_terminals.values_mut().find(|terminal| terminal.id == id)
                        };
                        let Some(terminal) = terminal else { return TerminalUpdate::None };
                        terminal.frame_pending = visible && event_driven;
                        if !terminal.frame_pending {
                            terminal.worker.drew();
                        }
                        terminal.grid.apply(patch);
                        return visible.into();
                    }
                    Event::LoginUrl(url) => {
                        let terminal = if pending {
                            self.pending_login.as_mut().map(|pending| &mut pending.terminal)
                        } else {
                            self.login_terminals.values_mut().find(|terminal| terminal.id == id)
                        };
                        if let Some(terminal) = terminal {
                            terminal.detected_url = url;
                            terminal.copied_url_at = None;
                        }
                        return visible.into();
                    }
                    Event::Selection(Some(text)) if visible => {
                        copy(text);
                        return TerminalUpdate::None;
                    }
                    Event::Link(link) if visible => self.open_terminal_link(link),
                    Event::Error(error) if visible => self.last_error = Some(error),
                    Event::Excerpt(result) if visible => return self.finish_terminal_excerpt(result).into(),
                    _ => return (account_finished || logout_finished).into(),
                }
                TerminalUpdate::Root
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

    fn fullscreen_terminal_height(&self, window: &Window) -> gpui::Pixels {
        (window.viewport_size().height - self.app_control_bar_height(window)).max(px(0.))
    }

    pub(in crate::root) fn resize_project_terminal(&mut self, window: &Window, chat_width: f32) {
        let fullscreen_height = self.fullscreen_terminal().then(|| self.fullscreen_terminal_height(window));
        let Ok(project) = self.terminal_tab_project() else {
            return;
        };
        let key = project.map(|project| project.key());
        let cell = cached_cell_size(&self.project_terminals.cell_size, window);
        let Some(panel) = self.project_terminals.panel_mut(key.as_deref()) else {
            return;
        };
        if !panel.open {
            return;
        }
        let rem = window.rem_size();
        let area_height = fullscreen_height.unwrap_or_else(|| {
            px(panel.prefs.height.clamp(MIN_HEIGHT, max_height(window)) - RESIZE_HANDLE_HEIGHT)
        }) - CONTROL_H.to_pixels(rem);
        let divider = px(1.);
        let ids = panel.visible_ids();
        let vertical = ids.len() == 2 && panel.split.as_ref().is_some_and(|split| split.vertical);
        let (pane_width, pane_height) = match (ids.len(), vertical) {
            (2, true) => (px(chat_width), (area_height - divider) / 2.),
            (2, false) => ((px(chat_width) - divider) / 2., area_height),
            _ => (px(chat_width), area_height),
        };
        let width = pane_width - crate::theme::SP_3 * 2.;
        let height = pane_height - crate::theme::SP_2;
        let theme = Theme::current();
        let colors = (theme.fg[0], theme.log);
        let layout = (size(width, height), rem);
        for tab in panel.tabs.iter_mut().filter(|tab| ids.contains(&tab.id)) {
            let new_size = (width > px(0.) && tab.size != Some(layout)).then(|| {
                tab.size = Some(layout);
                grid_dimensions(layout.0, cell)
            });
            if new_size.is_some() || tab.colors != Some(colors) {
                tab.colors = Some(colors);
                tab.worker.send(Command::Layout { colors, size: new_size });
            }
        }
    }

    pub(in crate::root) fn render_terminal_toggle(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = Theme::current();
        if self.terminal_tab_project().is_err() {
            return div().into_any_element();
        }
        let open = self.visible_project_terminal().is_some();
        crate::ui::command_icon_button(
            "project-terminal-toggle", crate::ui::Icon::Terminal, self.label("ターミナル"), "terminal.toggle",
            crate::ui::ButtonVariant::Ghost, open, true, theme,
        )
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                let _ = this.dispatch("terminal.toggle");
                this.ensure_focus(cx).focus(window);
                cx.notify();
            }))
            .into_any_element()
    }

    pub(in crate::root) fn drag_terminal(&mut self, event: &MouseMoveEvent, window: &Window) -> bool {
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

    pub(in crate::root) fn finish_terminal_drag(&mut self) {
        if let Some(tab) = self.visible_project_tab_mut() {
            tab.selecting = false;
        }
        if let Some(terminal) = self.active_login_terminal_mut() {
            terminal.selecting = false;
        }
        if self.project_terminals.drag.take().is_some() {
            if let Err(err) = self.save_project_terminals() {
                self.last_error = Some(err);
            }
        }
    }

    fn closing_project_terminal(&self) -> Option<(&Panel, &Tab)> {
        let key = self.project_target().ok()?.key();
        let panel = self.project_terminals.projects.get(&key)?;
        (!panel.open && panel.closed_at.is_some_and(|closed| closed.elapsed() < crate::theme::MOTION_FAST))
            .then(|| panel.tabs.get(panel.active).map(|tab| (panel, tab))).flatten()
    }

    pub(in crate::root) fn project_terminal_drawing(&self, window: &Window, cx: &gpui::App) -> bool {
        self.project_terminal_open() || window.is_window_active() && !crate::theme::reduce_motion(cx)
            && self.closing_project_terminal().is_some()
    }

    fn terminal_repo_label(&self, project: &ProjectTarget) -> Option<String> {
        let candidates = self.project_repo_candidates(&self.primary_project_target().ok()?);
        if candidates.len() < 2 { return None; }
        let index = candidates.iter().position(|repo| repo.key() == project.key())?;
        repo_targets(candidates.iter().map(|repo| repo.cwd().to_owned()).collect())
            .into_iter().nth(index).map(|repo| repo.label)
    }

}

#[cfg(test)]
mod tests;
