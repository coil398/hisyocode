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
use hisyocode_core::project_actions::ProjectAction;
use hisyocode_core::terminal::{
    spawn_shell, ProjectDirectory, ProjectTerminal, SearchOptions, ShellChoice, TerminalCursorShape, TerminalFlags,
    TerminalLink, TerminalMode,
};
use hisyocode_server::agent_rpc::RemoteDirectory;
use serde::{Deserialize, Serialize};

use super::terminal_worker::{self, Command, Event, Frame, Grid, Handle, Mark, Message, Started, Target};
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
    fn cwd(&self) -> &Path {
        match self {
            Self::Local(project) => &project.cwd,
            Self::Remote { directory, .. } => &directory.cwd,
        }
    }

    fn location(&self) -> &Location {
        match self {
            Self::Local(project) => &project.location,
            Self::Remote { directory, .. } => &directory.location,
        }
    }

    fn with_cwd(&self, cwd: &Path) -> Result<Self, String> {
        match self {
            Self::Local(project) => ProjectDirectory::with_default_location(cwd, project.location.clone()).map(Self::Local),
            Self::Remote { host, directory, agent } => Ok(Self::Remote {
                host: host.clone(),
                directory: match hisyocode_core::agent::location::unc_linux(&cwd.to_string_lossy()) {
                    Some((distro, _)) => RemoteDirectory { cwd: cwd.to_owned(), location: Location::Wsl { distro } },
                    None => RemoteDirectory { cwd: cwd.to_owned(), location: directory.location.clone() },
                },
                agent: agent.clone(),
            }),
        }
    }

    pub(super) fn key(&self) -> String {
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

#[derive(Clone, Default)]
pub(crate) struct CheckpointFolders {
    configured_at: Option<PathBuf>,
    additional: Vec<PathBuf>,
}

impl CheckpointFolders {
    pub(crate) fn load(&self, cwd: &Path, location: &Location) -> Vec<PathBuf> {
        if cwd.as_os_str().is_empty() { return Vec::new(); }
        let config = self.configured_at.clone().or_else(|| {
            ProjectDirectory::new(cwd, location.clone()).ok()
                .and_then(|project| hisyocode_core::project_files::filesystem_root(&project).ok())
        });
        unique_folders(std::iter::once(cwd.to_owned()).chain(self.additional.iter().cloned())
            .chain(config.into_iter().flat_map(|path| hisyocode_core::project_repos::configured_roots(&path)))
            .filter_map(|path| ProjectDirectory::with_default_location(&path, location.clone()).ok()
                .map(|dir| if dir.location == *location { dir.cwd } else { path })), location)
    }
}

fn unique_folders(paths: impl IntoIterator<Item = PathBuf>, location: &Location) -> Vec<PathBuf> {
    let mut unique: Vec<PathBuf> = Vec::new();
    for path in paths {
        let duplicate = unique.iter().any(|other| other == &path
            || hisyocode_core::workspaces::same_folder(&other.to_string_lossy(), &path.to_string_lossy(), location));
        if !duplicate { unique.push(path); }
    }
    unique
}

pub(super) fn repo_targets(paths: Vec<PathBuf>) -> Vec<hisyocode_core::checkpoint::RepoTarget> {
    fn basename(path: &Path) -> String {
        // リモート側の区切り文字はこの PC と違うことがある。
        path.to_string_lossy().trim_end_matches(['/', '\\']).rsplit(['/', '\\']).next()
            .filter(|name| !name.is_empty()).map_or_else(|| path.display().to_string(), str::to_owned)
    }
    let names: Vec<_> = paths.iter().map(|path| basename(path)).collect();
    let short_labels: Vec<_> = paths.iter().zip(&names).map(|(path, name)| {
        if names.iter().filter(|other| *other == name).count() == 1 { return name.clone(); }
        let text = path.to_string_lossy();
        let mut parts = text.trim_end_matches(['/', '\\']).rsplit(['/', '\\']);
        parts.next();
        parts.next().filter(|parent| !parent.is_empty()).map_or_else(|| text.to_string(), |parent| format!("{parent}/{name}"))
    }).collect();
    paths.into_iter().zip(&short_labels).map(|(repo, label)| {
        let label = if short_labels.iter().filter(|other| *other == label).count() == 1 {
            label.clone()
        } else { repo.display().to_string() };
        hisyocode_core::checkpoint::RepoTarget { repo, label }
    }).collect()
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
    independent_drawer: bool,
    fullscreen: Option<Fullscreen>,
    drag: Option<(String, Pixels, f32)>,
    closing: BTreeSet<usize>,
    pub(super) search: Option<TermSearch>,
    menu: Option<TerminalMenu>,
    cell_size: Cell<Option<CellMetrics>>,
}

/// 出力の検索バー。開いているタブの出力を探す。
pub(super) struct TermSearch {
    tab_id: usize,
    pub(super) query: String,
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
pub(super) enum ActionStart {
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
    pub(super) id: usize,
    pub(super) worker: Handle,
    title: String,
    pub(super) grid: Grid,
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
    pub(super) fn new(id: usize, worker: Handle, title: String) -> Self {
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

pub(super) struct PendingLogin {
    pub terminal: LoginTerminal,
    pub previous_focus: Focus,
    pub palette_query: Option<String>,
}

#[derive(PartialEq, Eq)]
pub(super) struct CitationDestination {
    pub(super) thread: Option<hisyocode_core::threads::ThreadKey>,
    pub(super) remote: Option<(String, super::ThreadId)>,
    pub(super) fresh: bool,
    pub(super) project: Option<String>,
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

    pub(super) fn primary_project(&self) -> Result<ProjectDirectory, String> {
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

    pub(super) fn thread_project(&self) -> Result<ProjectDirectory, String> {
        if self.terminal_remote() {
            return Err("この PC のフォルダを選ぶ".into());
        }
        if !self.new_thread.open && !self.displaying_web_plugin() && !self.displaying_hermes() {
            if let Some(session) = self.list.selected_session() {
                let cwd = session.cwd.as_deref().ok_or("フォルダを選んでください")?;
                return Self::local_project(cwd, self.live.session_location(session));
            }
        }
        self.primary_project()
    }

    fn primary_project_target(&self) -> Result<ProjectTarget, String> {
        if !self.terminal_remote() {
            return self.primary_project().map(ProjectTarget::Local);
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
            .ok_or("つないだ PC が見つかりません")?;
        let workspace = if let Some(thread) = thread {
            self.workspace_for_key(&remote.key(thread))
        } else {
            self.current_workspace()
        };
        let (cwd, location) = if let Some(workspace) = workspace.filter(|ws| ws.remote.as_ref() == host) {
            (Path::new(&workspace.folder), workspace.location.clone())
        } else if let Some(thread) = thread {
            let session = remote.session(thread).ok_or("スレッドが見つかりません")?;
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

    pub(super) fn project_repo_config_path(&self) -> Option<PathBuf> {
        hisyocode_core::project_files::filesystem_root(&self.primary_project().ok()?).ok()
    }

    pub(crate) fn checkpoint_folders(&self, key: Option<&super::ThreadKey>, cwd: &Path) -> CheckpointFolders {
        let workspace = if let Some(key) = key { self.workspace_for_key(key) } else { self.current_workspace() };
        let Some(workspace) = workspace.filter(|workspace| workspace.remote.is_none()) else {
            return CheckpointFolders::default();
        };
        let additional = if workspace.additional_folders.iter().any(|path| hisyocode_core::workspaces::same_folder(path, &cwd.to_string_lossy(), &workspace.location)) {
            workspace.folders().map(PathBuf::from).collect()
        } else {
            workspace.additional_folders.iter().map(PathBuf::from).collect()
        };
        let configured_at = Self::local_project(Path::new(&workspace.folder), workspace.location.clone()).ok()
            .and_then(|project| hisyocode_core::project_files::filesystem_root(&project).ok());
        CheckpointFolders { configured_at, additional }
    }

    fn project_repo_candidates(&self, primary: &ProjectTarget) -> Vec<ProjectTarget> {
        let mut candidates = vec![primary.clone()];
        if self.displaying_web_plugin() { return candidates; }
        let mut add = |target: ProjectTarget| {
            if !candidates.iter().any(|candidate| candidate.key() == target.key()
                || candidate.location() == target.location() && hisyocode_core::workspaces::same_folder(
                    &candidate.cwd().to_string_lossy(), &target.cwd().to_string_lossy(), target.location(),
                ))
            {
                candidates.push(target);
            }
        };
        if matches!(primary, ProjectTarget::Local(_)) && !self.new_thread.open {
            if let Some(session) = self.list.selected_session() {
                if let Some(cwd) = &session.cwd {
                    if let Ok(project) = Self::local_project(cwd, self.live.session_location(session)) {
                        add(ProjectTarget::Local(project));
                    }
                }
            }
        }
        if let Some(workspace) = self.current_workspace() {
            for path in &workspace.additional_folders {
                if let Ok(target) = primary.with_cwd(Path::new(path)) { add(target); }
            }
        }
        if let Some((path, roots)) = &self.refresh.frame.repo_roots {
            if self.project_repo_config_path().as_ref() == Some(path) {
                for root in roots {
                    if let Ok(target) = primary.with_cwd(root) { add(target); }
                }
            }
        }
        candidates
    }

    fn repo_selection_key(&self, primary: &ProjectTarget) -> (Option<super::ThreadKey>, String) {
        ((!self.new_thread.open).then(|| self.displayed_key()).flatten(), primary.key())
    }

    fn select_project_repo(&mut self, primary: &ProjectTarget, selected: &ProjectTarget) {
        let key = self.repo_selection_key(primary);
        if selected.key() == primary.key() {
            self.selected_repos.remove(&key);
        } else {
            self.selected_repos.insert(key, selected.key());
        }
    }

    pub(super) fn project_target(&self) -> Result<ProjectTarget, String> {
        let primary = self.primary_project_target()?;
        if let Some(selected) = self.selected_repos.get(&self.repo_selection_key(&primary)) {
            if let Some(candidate) = self.project_repo_candidates(&primary).into_iter().find(|candidate| candidate.key() == *selected) {
                return Ok(candidate);
            }
        }
        Ok(primary)
    }

    pub(super) fn terminal_project(&self) -> Result<ProjectDirectory, String> {
        match self.project_target()? {
            ProjectTarget::Local(project) => Ok(project),
            ProjectTarget::Remote { .. } => Err("この PC のフォルダを選ぶ".into()),
        }
    }

    pub(super) fn cycle_project_repo(&mut self) -> Result<(), String> {
        let primary = self.primary_project_target()?;
        let candidates = self.project_repo_candidates(&primary);
        if candidates.len() < 2 { return Ok(()); }
        let current = self.project_target()?;
        let index = candidates.iter().position(|repo| repo.key() == current.key()).unwrap_or(0);
        let next = &candidates[(index + 1) % candidates.len()];
        let keep_terminal = self.project_terminal_open() && self.terminal_tab_project().is_ok_and(|project| project.is_some());
        self.select_project_repo(&primary, next);
        self.switch_diff_repo();
        if keep_terminal {
            let panel = self.project_terminals.projects.entry(next.key()).or_default();
            if panel.tabs.is_empty() {
                self.open_project_tabs(next.clone())?;
            } else {
                panel.open = true;
                panel.closed_at = None;
            }
            if let Some(fullscreen) = &mut self.project_terminals.fullscreen {
                fullscreen.project = Some(next.clone());
            }
        }
        Ok(())
    }

    pub(super) fn render_repo_switch(&self, id: &'static str, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let candidates = self.project_repo_candidates(&self.primary_project_target().ok()?);
        if candidates.len() < 2 { return None; }
        let current = self.project_target().ok()?;
        let index = candidates.iter().position(|repo| repo.key() == current.key())?;
        let candidates = repo_targets(candidates.iter().map(|repo| repo.cwd().to_owned()).collect());
        let next = &candidates[(index + 1) % candidates.len()].label;
        let theme = Theme::current();
        Some(super::toolbar_button(id, &candidates[index].label, &format!("次のリポジトリ（{next}）"), theme)
            .max_w(CONTROL_H * 5.)
            .child(crate::ui::icon(crate::ui::Icon::ChevronRight, crate::theme::SP_3, theme.fg[1]))
            .debug_selector(move || id.into())
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.last_error = root.cycle_project_repo().err();
                cx.notify();
            }))
            .into_any_element())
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

    pub(super) fn terminal_tab_project(&self) -> Result<Option<ProjectTarget>, String> {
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

    pub(super) fn toggle_project_terminal(&mut self) -> Result<(), String> {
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

    pub(super) fn add_project_terminal(&mut self) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        self.spawn_shell_tab(project, TabLaunch::Shell(None), None)?;
        self.focus = Focus::Terminal;
        Ok(())
    }

    /// 新しい端末タブを開き、コマンドを実行する。
    pub(super) fn open_terminal_command(&mut self, project: ProjectDirectory, command: String) -> Result<(), String> {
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
        match hisyocode_core::project_actions::permission(&home, &local) {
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
        hisyocode_core::project_actions::config_root(project).map(|root| {
            hisyocode_core::project_actions::for_when(&hisyocode_core::project_actions::load(&root), "terminal")
        }).unwrap_or_default()
    }

    /// 登録したタブを並べる。先頭のタブを表に出す。
    pub(super) fn open_preset_tabs(&mut self, project: ProjectDirectory) -> Result<(), String> {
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
    pub(super) fn start_terminal_action(&mut self, project: ProjectDirectory, id: &str) -> Result<(), String> {
        let root = hisyocode_core::project_actions::config_root(&project)?;
        let list = hisyocode_core::project_actions::load(&root);
        let action = hisyocode_core::project_actions::find(&list, id).ok_or("アクションがありません")?.clone();
        self.spawn_shell_tab(Some(ProjectTarget::Local(project)), TabLaunch::Action(action), None)?;
        self.focus = Focus::Terminal;
        Ok(())
    }

    pub(super) fn split_project_terminal(&mut self, vertical: bool) -> Result<(), String> {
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
    pub(super) fn focus_next_terminal_pane(&mut self) -> Result<(), String> {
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

    pub(super) fn start_git_login_tab(&mut self, query: String, cwd: Option<PathBuf>) -> Result<(), String> {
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
                use hisyocode_core::githost;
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
                    let io = hisyocode_core::project_actions::open_terminal(&project, action)?;
                    return Ok((ProjectTerminal::new(io), Some(Started::Project(action.label.clone(), project_wsl))));
                }
                (Some(ProjectTarget::Local(project)), _) => {
                    env = hisyocode_core::project_ports::project_env(&home, &project);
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

    pub(super) fn start_login_worker(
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

    pub(super) fn login_terminal_visible(&self) -> bool {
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

    pub(super) fn request_terminal_frames(&mut self) {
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
                            hisyocode_core::provider_status::providers()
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

    pub(super) fn resize_project_terminal(&mut self, window: &Window, chat_width: f32) {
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

    pub(super) fn render_terminal_toggle(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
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

    pub(super) fn project_terminal_drawing(&self, window: &Window, cx: &gpui::App) -> bool {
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
        let fullscreen_height = self.fullscreen_terminal_height(window);
        let widths = self.window_widths(window);
        let drawer_width = px(widths.available - widths.sidebar);
        let project = self.terminal_tab_project().expect("visible terminal");
        let key = project.as_ref().map(ProjectTarget::key);
        let repo = project.as_ref().and_then(|project| self.terminal_repo_label(project));
        let drag_key = key.clone();
        let height = panel.prefs.height.clamp(MIN_HEIGHT, max_height(window));
        let drawer_height = px(height);
        let motion_revision = panel.motion_revision;
        let closing = visible.is_none();
        let visible_ids = panel.visible_ids();
        let menu_open = self.project_terminals.menu.is_some();

        let body = div()
            .id("project-terminal")
            .debug_selector(|| "project-terminal".into())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .min_w_0()
            .w_full()
            .overflow_hidden()
            .when(fullscreen, |body| body.flex_shrink_0().h(fullscreen_height).w(drawer_width))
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
                    .children(key.as_ref().and_then(|_| self.render_repo_switch("terminal-repo-switch", cx)))
                    .child({
                        let tabs = crate::ui::tabs("terminal-tabs", theme);
                        tabs.row(panel.tabs.iter().enumerate().map(|(index, tab)| {
                                let title = terminal_tab_title(repo.as_deref(), index, &tab.title);
                                let key = key.clone();
                                let close_key = key.clone();
                                let tab_id = tab.id;
                                let tab_width = crate::theme::TEXT_SM.to_pixels(window.rem_size())
                                    * title.chars().count() as f32
                                    + crate::theme::CONTROL_SM_H.to_pixels(window.rem_size())
                                    + crate::theme::SP_4;
                                let tab = div()
                                    .id(("terminal-tab", tab.id))
                                    .flex()
                                    .items_center()
                                    .flex_shrink_0()
                                    .child(tabs.item(
                                        ("terminal-select", tab.id),
                                        title,
                                        visible_ids.contains(&tab.id),
                                        true,
                                    )
                                            .on_click(cx.listener(
                                                move |this, _: &ClickEvent, window, cx| {
                                                    if let Some(panel) = this
                                                        .project_terminals
                                                        .panel_mut(key.as_deref())
                                                    {
                                                        if panel.tabs.iter().any(|item| item.id == tab_id) {
                                                            let focus_changed = this.focus != Focus::Terminal;
                                                            panel.select(tab_id);
                                                            this.project_terminals.menu = None;
                                                            this.focus = Focus::Terminal;
                                                            this.ensure_focus(cx).focus(window);
                                                            if focus_changed { cx.notify(); } else { this.notify_terminal(cx); }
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
                    .child(self.render_terminal_menu(menu_open, theme, cx))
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
            .when_some(self.last_error.clone().filter(|_| fullscreen), |body, error| body.child(self.render_terminal_error(error, theme, cx)))
            .child(self.render_terminal_panes(panel, tab.id, window, cx));
        if crate::theme::reduce_motion(cx) {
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
                .mt(if fullscreen { fullscreen_height - drawer_height } else { px(0.) })
                .child(body)
                .when(closing, |mask| mask.child(div().absolute().inset_0().occlude()))
                .with_animation(("project-terminal-drawer", motion_revision),
                    Animation::new(if closing { crate::theme::MOTION_FAST } else { crate::theme::MOTION_BASE })
                        .with_easing(if closing { crate::theme::ease_exit } else { crate::theme::ease_out }),
                    move |body, progress| {
                    let height = if closing {
                        drawer_height * (1. - progress)
                    } else if fullscreen {
                        drawer_height + (fullscreen_height - drawer_height) * progress
                    } else {
                        drawer_height * progress
                    };
                    let offset = if fullscreen { fullscreen_height * (1. - progress) } else { px(0.) };
                    body.mt(offset).h(height).opacity(if closing { 1. - progress } else { progress })
                }).into_any_element()
        }
    }

    pub(crate) fn render_login_terminal(&self, window: &Window, cx: &mut Context<Self>) -> gpui::AnyElement {
        use crate::theme::{R_MD, SP_2, SP_3, SP_HALF};
        use crate::ui::{self, ButtonVariant, Icon};

        const COPIED_DURATION: std::time::Duration = std::time::Duration::from_secs(2);

        let Some(terminal) = self.active_login_terminal_ref() else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let id = terminal.id;
        let focused = self.focus == Focus::LoginTerminal;
        let paint_cursor = focused && window.is_window_active();
        let title = if terminal.title.is_empty() { self.label("端末") } else { &terminal.title };
        let hint = if !focused {
            self.label("クリックして入力")
        } else if cfg!(target_os = "macos") {
            self.label("入力中 · Cmd+V で貼り付け")
        } else {
            self.label("入力中 · Ctrl+V で貼り付け")
        };
        let copy_label = if terminal.copied_url_at.is_some_and(|at| at.elapsed() < COPIED_DURATION) {
            self.label("コピーしました")
        } else {
            self.label("URL をコピー")
        };
        let cell = cached_cell_size(&self.project_terminals.cell_size, window);
        let bounds = Rc::new(Cell::new(Bounds::default()));
        let prepaint_bounds = bounds.clone();
        let mouse_down_bounds = bounds.clone();
        let entity = cx.entity();

        div()
            .id("login-terminal-pane")
            .mt_3()
            .w_full()
            .min_w_0()
            .rounded(R_MD)
            .bg(rgb(theme.log))
            .border_1()
            .border_color(rgb(if focused { theme.ring } else { theme.line_strong }))
            .overflow_hidden()
            .flex()
            .flex_col()
            .child(
                div()
                    .h(CONTROL_H)
                    .px(SP_3)
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div().flex().items_center().min_w_0().gap_2()
                            .child(ui::icon(Icon::Terminal, SP_3 + SP_HALF, theme.fg[1]))
                            .child(div().truncate().text_size(TEXT_XS).text_color(rgb(theme.fg[0])).child(title.to_owned()))
                            .child(div().truncate().text_size(TEXT_XS).text_color(rgb(theme.fg[1])).child(hint)),
                    )
                    .child(
                        div().flex().flex_shrink_0().items_center().gap_2()
                            .when_some(terminal.detected_url.clone(), |bar, url| {
                                let browser_url = url.clone();
                                bar.child(ui::compact_button(
                                    "login-terminal-open-url", self.label("ブラウザで開く"), ButtonVariant::Primary, false, true, theme,
                                ).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    if let Err(error) = hisyocode_core::sys::open_url(&browser_url) {
                                        root.last_error = Some(error);
                                        cx.notify();
                                    }
                                })))
                                .child(ui::compact_button(
                                    "login-terminal-copy-url", copy_label, ButtonVariant::Secondary, false, true, theme,
                                ).debug_selector(|| "login-terminal-copy-url".into())
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                                    let copied = Instant::now();
                                    terminal.copied_url_at = Some(copied);
                                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(url.clone()));
                                    cx.notify();
                                    cx.spawn(async move |this, cx| {
                                        cx.background_executor().timer(COPIED_DURATION).await;
                                        let _ = this.update(cx, |root, cx| {
                                            if let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| {
                                                terminal.id == id && terminal.copied_url_at == Some(copied)
                                            }) {
                                                terminal.copied_url_at = None;
                                                if root.login_terminal_visible() {
                                                    cx.notify();
                                                }
                                            }
                                        });
                                    }).detach();
                                })))
                            })
                            .child(ui::icon_close_button("login-terminal-close", self.label("閉じる"), theme)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    if root.active_login_terminal_ref().is_some_and(|terminal| terminal.id == id) {
                                        root.close_provider_terminal();
                                        cx.notify();
                                    }
                                }))),
                    ),
            )
            .child(
                div().id("login-terminal-grid")
                    .h(px(260.))
                    .px(SP_3)
                    .py(SP_2)
                    .overflow_hidden()
                    .cursor(CursorStyle::IBeam)
                    .on_mouse_down(MouseButton::Left, cx.listener(move |root, event: &MouseDownEvent, window, cx| {
                        let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                        let (row, col, right) = mouse_cell(event.position, mouse_down_bounds.get(), cell);
                        if event.modifiers.secondary() {
                            terminal.worker.send(Command::OpenLink(row, col));
                        } else {
                            terminal.selecting = true;
                            terminal.worker.send(Command::Select(row, col, right, false));
                        }
                        if root.focus != Focus::LoginTerminal {
                            root.focus = Focus::LoginTerminal;
                            cx.notify();
                        }
                        root.ensure_focus(cx).focus(window);
                    }))
                    .on_mouse_move(cx.listener(move |root, event: &MouseMoveEvent, _, _| {
                        let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                        let (row, col, right) = mouse_cell(event.position, bounds.get(), cell);
                        if terminal.selecting && event.pressed_button == Some(MouseButton::Left) {
                            terminal.worker.send(Command::Select(row, col, right, true));
                        }
                        let hover = (event.modifiers.secondary() && bounds.get().contains(&event.position)).then_some((row, col));
                        if terminal.hover != hover {
                            terminal.hover = hover;
                            terminal.worker.send(Command::Hover(hover));
                        }
                    }))
                    .on_scroll_wheel(cx.listener(move |root, event: &ScrollWheelEvent, _, cx| {
                        let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                        let row_height = f32::from(cell.height);
                        terminal.wheel_pixels += f32::from(event.delta.pixel_delta(cell.height).y);
                        let lines = (terminal.wheel_pixels / row_height) as i32;
                        terminal.wheel_pixels -= lines as f32 * row_height;
                        if lines != 0 {
                            terminal.worker.send(Command::Scroll(lines));
                        }
                        cx.stop_propagation();
                    }))
                    .child(
                        div().relative().size_full()
                            .child(canvas(
                                move |bounds, _, _| prepaint_bounds.set(bounds),
                                move |bounds, (), window, cx| {
                                    entity.update(cx, |root, _| {
                                        let pace_by_paint = !root.desktop_services || root.unread.focused;
                                        let Some(terminal) = root.active_login_terminal_mut().filter(|terminal| terminal.id == id) else { return };
                                        let layout = (bounds.size, window.rem_size());
                                        let new_size = (bounds.size.width > px(0.) && terminal.size != Some(layout)).then(|| {
                                            terminal.size = Some(layout);
                                            grid_dimensions(bounds.size, cell)
                                        });
                                        let colors = (theme.fg[0], theme.log);
                                        if new_size.is_some() || terminal.colors != Some(colors) {
                                            terminal.colors = Some(colors);
                                            terminal.worker.send(Command::Layout { colors, size: new_size });
                                        }
                                        paint_grid(&terminal.grid, &mut terminal.paint_cache, theme, paint_cursor, bounds, cell, window);
                                        if std::mem::take(&mut terminal.frame_pending) {
                                            terminal.worker.drew();
                                        }
                                        if pace_by_paint {
                                            terminal.worker.draw();
                                        }
                                    });
                                },
                            ).size_full())
                            .when(focused, |body| {
                                let width = terminal.size.map_or(px(0.), |(size, _)| size.width);
                                body.child(self.terminal_cursor_input(&terminal.grid, width, cell, "login", theme, cx))
                            }),
                    ),
            )
            .into_any_element()
    }

    fn terminal_cursor_input(
        &self, grid: &Grid, width: Pixels, cell: Size<Pixels>, id: &'static str, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let cursor_col = grid.style.map_or(0, |style| style.cursor.col);
        let cursor_row = grid.style.map_or(0, |style| style.cursor.row.max(0));
        let composing = self.is_composing();
        let cursor_x = cell.width * cursor_col as f32;
        let left = if composing && width > px(140.) {
            cursor_x.min(width - px(140.))
        } else {
            cursor_x
        };
        div()
            .absolute()
            .left(left)
            .top(cell.height * cursor_row as f32)
            .max_w_full()
            .when(composing, |overlay| {
                overlay
                    .min_w(px(140.))
                    .px_1()
                    .rounded(crate::theme::R_SM)
                    .bg(rgb(theme.card))
                    .border_1()
                    .border_color(rgb(theme.ring))
            })
            .when(!composing, |overlay| overlay.right_0())
            .font_family(terminal_font())
            .text_size(TEXT_XS)
            .line_height(ROW_HEIGHT)
            .child(terminal_input_field(&self.text_input, id, cx))
    }

    fn render_terminal_grid(
        &self,
        tab: &Tab,
        pane_focused: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let cell = cached_cell_size(&self.project_terminals.cell_size, window);
        let tab_id = tab.id;
        let remote_terminal = self.terminal_remote();
        let active = window.is_window_active();
        static LAST_ACTIVE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);
        if LAST_ACTIVE.swap(active, std::sync::atomic::Ordering::Relaxed) != active {
            hisyocode_core::dlog::kv("terminal.window_active", &[("active", if active { "true" } else { "false" })]);
        }
        let focused = pane_focused && self.focus == Focus::Terminal && active;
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
            .can_drop(move |value, _, _| !remote_terminal && value.downcast_ref::<gpui::ExternalPaths>().is_some())
            .drag_over::<gpui::ExternalPaths>(move |style, _, _, _| style.border_1().border_color(rgb(theme.ring)))
            .on_drop(cx.listener(move |this, paths: &gpui::ExternalPaths, window, cx| {
                this.drop_into_terminal(tab_id, paths.paths());
                this.focus = Focus::Terminal;
                this.ensure_focus(cx).focus(window);
                cx.notify();
            }))
            .on_any_mouse_down(cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                if this.terminal_tab_mut(tab_id).is_some() {
                    let focus_changed = this.focus != Focus::Terminal;
                    let pane_changed = this.visible_project_terminal().is_some_and(|(_, tab)| tab.id != tab_id);
                    this.focus_terminal_pane(tab_id);
                    let menu_closed = this.project_terminals.menu.take().is_some();
                    let Some(tab) = this.terminal_tab_mut(tab_id) else { return };
                    let (row, col, right) = mouse_cell(event.position, mouse_down_bounds.get(), cell);
                    if event.button == MouseButton::Left && event.modifiers.secondary() && !reporting {
                        tab.worker.send(Command::OpenLink(row, col));
                    } else if reporting {
                        if let Some(button) = mouse_button(event.button) {
                            tab.report_mouse(mouse, button, false, event.modifiers, row, col);
                        }
                    } else if event.button == MouseButton::Left {
                        tab.selecting = true;
                        tab.worker.send(Command::Select(row, col, right, false));
                    }
                    this.focus = Focus::Terminal;
                    this.ensure_focus(cx).focus(window);
                    if focus_changed {
                        cx.notify();
                    } else if pane_changed || menu_closed {
                        this.notify_terminal(cx);
                    }
                }
            }))
            .when(reporting, |grid| grid.capture_any_mouse_up(cx.listener(move |this, event: &gpui::MouseUpEvent, _, _| {
                if let Some(tab) = this.terminal_tab_mut(tab_id) {
                    if let Some(button) = mouse_button(event.button) {
                        let (row, col, _) = mouse_cell(event.position, mouse_up_bounds.get(), cell);
                        tab.report_mouse(mouse, button, true, event.modifiers, row, col);
                    }
                }
            })))
            .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, _| {
                if let Some(tab) = this.terminal_tab_mut(tab_id) {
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
                    let hover = (event.modifiers.secondary() && !reporting).then(|| {
                        let (row, col, _) = mouse_cell(event.position, bounds.get(), cell);
                        (row, col)
                    });
                    if tab.hover != hover {
                        tab.hover = hover;
                        tab.worker.send(Command::Hover(hover));
                    }
                }
            }))
            .on_scroll_wheel(cx.listener(move |this, event: &ScrollWheelEvent, _, cx| {
                if let Some(tab) = this.terminal_tab_mut(tab_id) {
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
                    entity.update(cx, |root, _| {
                        let pace_by_paint = !root.desktop_services || root.unread.focused;
                        if let Some(tab) = root.terminal_tab_mut(tab_id) {
                            paint_grid(&tab.grid, &mut tab.paint_cache, theme, focused, bounds, cell, window);
                            if std::mem::take(&mut tab.frame_pending) {
                                tab.worker.drew();
                            }
                            if pace_by_paint {
                                tab.worker.draw();
                            }
                        }
                    });
                },
            ).size_full())
            .when(self.focus == Focus::Terminal && pane_focused, |body| {
                body.child(self.terminal_cursor_input(&tab.grid, prepaint_bounds.get().size.width, cell, "project", theme, cx))
            })
    }

    /// 画面に出ているタブ。二つあるときは区切り線を挟んで並べる。
    fn render_terminal_panes(
        &self,
        panel: &Panel,
        focused_id: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let theme = Theme::current();
        let ids = panel.visible_ids();
        let vertical = ids.len() == 2 && panel.split.as_ref().is_some_and(|split| split.vertical);
        let search = self.project_terminals.search.as_ref().filter(|search| ids.contains(&search.tab_id));
        let mut area = div()
            .flex()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .relative()
            .when(vertical, |area| area.flex_col());
        for (index, id) in ids.iter().enumerate() {
            let Some(tab) = panel.tabs.iter().find(|tab| tab.id == *id) else { continue };
            if index > 0 {
                area = area.child(div().flex_shrink_0().bg(rgb(theme.line)).when(vertical, |bar| bar.h(px(1.)).w_full())
                    .when(!vertical, |bar| bar.w(px(1.)).h_full()));
            }
            area = area.child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_h_0()
                    .min_w_0()
                    .child(self.render_terminal_grid(tab, *id == focused_id, window, cx)),
            );
        }
        area.when_some(search, |area, search| area.child(self.render_terminal_search(search, theme, cx)))
            .into_any_element()
    }

    /// 全画面では会話のエラー欄が出ないので、ターミナルの上に同じ形で出す。
    fn render_terminal_error(&self, error: String, theme: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        let lang = self.fill.prefs.language;
        let (message, detail) = error.split_once('\n').unwrap_or((error.as_str(), error.as_str()));
        let has_detail = message != detail;
        let expanded = self.expanded_error.as_ref() == Some(&error);
        let key = error.clone();
        div().flex().flex_col().flex_shrink_0().mx(crate::theme::SP_3).mt(crate::theme::SP_2)
            .child(
                crate::ui::error_banner_shell(theme)
                    .id("terminal-error")
                    .child(div().flex_1().min_w_0().child(hisyocode_core::i18n::format_error(lang, message)))
                    .when(has_detail, |banner| banner.child(
                        crate::ui::compact_button("terminal-error-details", hisyocode_core::i18n::ui_label(lang, "詳細"), crate::ui::ButtonVariant::Ghost, expanded, true, theme)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.expanded_error = (!expanded).then(|| key.clone());
                                cx.notify();
                            })),
                    ))
                    .child(crate::ui::icon_close_button("terminal-error-close", hisyocode_core::i18n::ui_label(lang, "エラーを閉じる"), theme)
                        .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.last_error = None;
                            this.expanded_error = None;
                            cx.notify();
                        }))),
            )
            .when(has_detail && expanded, |banner| banner.child(crate::ui::error_banner_details(hisyocode_core::i18n::format_error(lang, detail), theme)))
            .into_any_element()
    }

}

impl RootView {
    pub(super) fn terminal_menu_open(&self) -> bool {
        self.project_terminals.menu.is_some()
    }

    /// タブ列のメニューを開閉する。シェルとコマンドの一覧は裏で読む。
    pub(super) fn toggle_terminal_menu(&mut self, cx: &mut Context<Self>) {
        if self.project_terminals.menu.take().is_some() {
            return;
        }
        let target = self.terminal_tab_project().ok().flatten();
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        self.project_terminals.menu = Some(TerminalMenu {
            shells: Vec::new(),
            actions: Vec::new(),
            default: hisyocode_core::terminal::default_shell(&home),
            loading: true,
        });
        cx.spawn(async move |this, cx| {
            let (shells, actions, fallback) = cx.background_spawn(async move {
                let fallback = target.is_none()
                    .then(|| hisyocode_core::terminal::home_shell(None).ok().map(|(shell, _)| shell.id))
                    .flatten();
                let (shells, actions) = match target {
                    Some(ProjectTarget::Local(project)) => (
                        project.shells().unwrap_or_default(),
                        hisyocode_core::project_actions::config_root(&project)
                            .map(|root| hisyocode_core::project_actions::load(&root).actions)
                            .unwrap_or_default(),
                    ),
                    Some(ProjectTarget::Remote { .. }) => (Vec::new(), Vec::new()),
                    None => (hisyocode_core::terminal::home_shells(), Vec::new()),
                };
                (shells, actions, fallback)
            }).await;
            let _ = this.update(cx, |root, cx| {
                if let Some(menu) = &mut root.project_terminals.menu {
                    menu.shells = shells;
                    menu.actions = actions;
                    menu.default = menu.default.take().or(fallback);
                    menu.loading = false;
                    root.notify_terminal(cx);
                }
            });
        }).detach();
    }

    fn open_shell_tab(&mut self, shell: String) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        self.spawn_shell_tab(project, TabLaunch::Shell(Some(shell)), None)?;
        self.focus = Focus::Terminal;
        Ok(())
    }

    fn set_default_terminal_shell(&mut self, shell: String) -> Result<(), String> {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let saved = shell.clone();
        self.save_state_file("preferences.terminal.shell", move || hisyocode_core::terminal::set_default_shell(&home, &saved))?;
        if let Some(menu) = &mut self.project_terminals.menu {
            menu.default = Some(shell);
        }
        Ok(())
    }

    /// 保存したコマンドを新しいタブで動かす。フォルダの実行を許可していないときは先に確認する。
    fn run_terminal_action(&mut self, action: ProjectAction) -> Result<(), String> {
        let project = self.terminal_tab_project()?;
        let Some(ProjectTarget::Local(local)) = &project else {
            return Err("この PC のフォルダを選んでください".into());
        };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        match hisyocode_core::project_actions::permission(&home, local)? {
            Some(true) => {
                self.spawn_shell_tab(project, TabLaunch::Action(action), None)?;
                self.focus = Focus::Terminal;
                Ok(())
            }
            None => {
                let (local, id) = (local.clone(), action.id);
                self.ask_action_permission(local, Some(ActionStart::TerminalTab(id)));
                Ok(())
            }
            Some(false) => Err("設定の「フォルダ」でこのフォルダを許可してください".into()),
        }
    }

    fn render_terminal_menu(&self, open: bool, theme: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        use crate::ui::{self, ButtonVariant, Icon};

        let button = ui::trigger_icon_button("terminal-menu", Icon::ChevronDown, "シェルとコマンド", open, theme)
            .relative()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.toggle_terminal_menu(cx);
                this.notify_terminal(cx);
            }));
        let Some(menu) = self.project_terminals.menu.as_ref().filter(|_| open) else {
            return button.into_any_element();
        };
        let divider = || div().h(px(1.)).my(crate::theme::SP_1).bg(rgb(theme.line));
        let effective = menu.default.clone().or_else(|| menu.shells.first().map(|shell| shell.id.clone()));
        let shells = menu.shells.iter().enumerate().map(|(index, shell)| {
            let (open_id, default_id) = (shell.id.clone(), shell.id.clone());
            let is_default = effective.as_deref() == Some(shell.id.as_str());
            div().flex().items_center().gap_1()
                .child(ui::menu_row(("terminal-shell", index), None, shell.label.clone(), false, true, theme)
                    .flex_1().min_w_0()
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.project_terminals.menu = None;
                        this.last_error = this.open_shell_tab(open_id.clone()).err();
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
                .child(ui::icon_button(
                    ("terminal-shell-default", index),
                    if is_default { Icon::StarFilled } else { Icon::Star },
                    if is_default { "既定のシェル" } else { "既定にする" },
                    ButtonVariant::Ghost, is_default, true, theme,
                ).on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.last_error = this.set_default_terminal_shell(default_id.clone()).err();
                    cx.notify();
                })))
                .into_any_element()
        });
        let split = |id: &'static str, label: &'static str, key: String, vertical: bool| {
            ui::menu_row(id, None, label, false, true, theme)
                .child(ui::kbd_badge(key, theme))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    this.project_terminals.menu = None;
                    this.last_error = this.split_project_terminal(vertical).err();
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                }))
                .into_any_element()
        };
        let rows = shells
            .chain([divider().into_any_element()])
            .chain([
                split("terminal-split-right", "左右に分割",
                    if cfg!(target_os = "macos") { crate::keys::plus("D") } else { crate::keys::plus_shift("D") }, false),
                split("terminal-split-down", "上下に分割",
                    if cfg!(target_os = "macos") { crate::keys::plus_shift("D") } else { crate::keys::plus_shift("O") }, true),
            ])
            .chain((!menu.actions.is_empty()).then(|| divider().into_any_element()))
            .chain(menu.actions.iter().enumerate().map(|(index, action)| {
                let action = action.clone();
                ui::menu_row(("terminal-action", index), None, action.label.clone(), false, true, theme)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        cx.stop_propagation();
                        this.project_terminals.menu = None;
                        this.last_error = this.run_terminal_action(action.clone()).err();
                        this.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))
                    .into_any_element()
            }));
        button.child(ui::trigger_popover(
            gpui::Corner::TopLeft,
            ui::popover_surface(theme).id("terminal-menu-surface")
                .w(crate::theme::MENU_W_MIN).p(crate::theme::SP_1)
                .flex().flex_col().overflow_y_scroll()
                .children(rows),
            None,
        )).into_any_element()
    }

    /// 出力の検索を開く。開いているタブの検索語を引き継ぐ。
    pub(super) fn open_terminal_search(&mut self) -> Result<(), String> {
        let id = self.visible_project_terminal().map(|(_, tab)| tab.id).ok_or("ターミナルを開いてください")?;
        let stale = self.project_terminals.search.as_ref().filter(|search| search.tab_id != id).map(|search| search.tab_id);
        if let Some(old) = stale {
            if let Some(tab) = self.terminal_tab_mut(old) {
                tab.worker.send(Command::SearchClear);
            }
            self.project_terminals.search = None;
        }
        let search = self.project_terminals.search.get_or_insert_with(|| TermSearch {
            tab_id: id,
            query: String::new(),
            options: SearchOptions::default(),
            status: None,
            invalid: false,
        });
        let (query, options) = (search.query.clone(), search.options);
        if !query.is_empty() {
            if let Some(tab) = self.terminal_tab_mut(id) {
                tab.worker.send(Command::Search(query, options));
            }
        }
        self.focus = Focus::TerminalSearch;
        Ok(())
    }

    pub(super) fn close_terminal_search(&mut self) {
        if let Some(search) = self.project_terminals.search.take() {
            if let Some(tab) = self.terminal_tab_mut(search.tab_id) {
                tab.worker.send(Command::SearchClear);
            }
        }
        if self.focus == Focus::TerminalSearch {
            self.focus = Focus::Terminal;
        }
    }

    pub(super) fn set_terminal_search_query(&mut self, query: String) {
        let Some(search) = &mut self.project_terminals.search else { return };
        search.query = query.clone();
        let (id, options) = (search.tab_id, search.options);
        if query.is_empty() {
            search.status = None;
            search.invalid = false;
        }
        if let Some(tab) = self.terminal_tab_mut(id) {
            tab.worker.send(Command::Search(query, options));
        }
    }

    fn toggle_terminal_search_option(&mut self, regex: bool) {
        let Some(search) = &mut self.project_terminals.search else { return };
        if regex {
            search.options.regex = !search.options.regex;
        } else {
            search.options.case_sensitive = !search.options.case_sensitive;
        }
        let query = search.query.clone();
        self.set_terminal_search_query(query);
    }

    fn step_terminal_search(&mut self, forward: bool) {
        let Some(id) = self.project_terminals.search.as_ref().map(|search| search.tab_id) else { return };
        if let Some(tab) = self.terminal_tab_mut(id) {
            tab.worker.send(Command::SearchStep(forward));
        }
    }

    /// 検索欄にフォーカスがあるときのキー。ほかのキーは入力欄が受ける。
    /// ターミナルを操作中だけ効く、分割・検索のキー。
    pub(super) fn terminal_shortcut(&self, stroke: &str) -> Option<String> {
        if !(self.fullscreen_terminal() || self.terminal_input_focused()) {
            return None;
        }
        let command = self.lookup_key(stroke)?;
        match command.as_str() {
            command if is_terminal_only(command) => Some(command.to_owned()),
            "find.open" if stroke == "cmd-f" => Some("terminal.search".into()),
            _ => None,
        }
    }

    pub(super) fn terminal_search_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if self.focus != Focus::TerminalSearch || self.project_terminals.search.is_none() {
            return None;
        }
        match key {
            "enter" | "f3" => self.step_terminal_search(true),
            "shift-enter" | "shift-f3" => self.step_terminal_search(false),
            "escape" => self.close_terminal_search(),
            "backspace" => {
                let mut query = self.project_terminals.search.as_ref().map(|search| search.query.clone()).unwrap_or_default();
                query.pop();
                self.set_terminal_search_query(query);
            }
            _ => return None,
        }
        Some(Ok(()))
    }

    fn render_terminal_search(&self, search: &TermSearch, theme: Theme, cx: &mut Context<Self>) -> gpui::AnyElement {
        use crate::ui::{self, ButtonVariant, Icon};

        let focused = self.focus == Focus::TerminalSearch;
        let status = if search.invalid {
            Some(("正規表現が正しくありません".to_owned(), theme.danger))
        } else {
            (!search.query.is_empty()).then(|| {
                let (current, total) = search.status.unwrap_or((0, 0));
                (format!("{current}/{total}"), theme.fg[1])
            })
        };
        let case_button = ui::compact_button("terminal-search-case", "Aa", ButtonVariant::Ghost, search.options.case_sensitive, true, theme)
            .font_family(crate::theme::font_mono())
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                let focus_changed = this.focus != Focus::TerminalSearch;
                this.toggle_terminal_search_option(false);
                this.focus = Focus::TerminalSearch;
                this.ensure_focus(cx).focus(window);
                if focus_changed { cx.notify(); } else { this.notify_terminal(cx); }
            }));
        let regex_button = ui::compact_button("terminal-search-regex", ".*", ButtonVariant::Ghost, search.options.regex, true, theme)
            .font_family(crate::theme::font_mono())
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                let focus_changed = this.focus != Focus::TerminalSearch;
                this.toggle_terminal_search_option(true);
                this.focus = Focus::TerminalSearch;
                this.ensure_focus(cx).focus(window);
                if focus_changed { cx.notify(); } else { this.notify_terminal(cx); }
            }));
        let previous = ui::icon_button("terminal-search-prev", Icon::ArrowUp, "前の一致", ButtonVariant::Ghost, false, true, theme)
            .on_click(cx.listener(|this, _: &ClickEvent, _, _| {
                this.step_terminal_search(false);
            }));
        let next = ui::icon_button("terminal-search-next", Icon::ArrowDown, "次の一致", ButtonVariant::Ghost, false, true, theme)
            .on_click(cx.listener(|this, _: &ClickEvent, _, _| {
                this.step_terminal_search(true);
            }));
        ui::popover_surface(theme)
            .id("terminal-search")
            .debug_selector(|| "terminal-search".into())
            .absolute()
            .top(crate::theme::SP_2)
            .right(crate::theme::SP_4)
            .flex()
            .items_center()
            .gap_1()
            .p(crate::theme::SP_1)
            .child(
                ui::input_shell("terminal-search-field", focused, true, theme)
                    .flex()
                    .items_center()
                    .w(px(200.))
                    .h(crate::theme::CONTROL_SM_H)
                    .px(crate::theme::SP_2)
                    .child(super::input_field(
                        &self.text_input, InputField::TerminalSearch, &search.query, "検索", cx,
                    ).flex_1().min_w_0())
                    .on_mouse_down(MouseButton::Left, cx.listener(|this, _: &MouseDownEvent, window, cx| {
                        if this.focus != Focus::TerminalSearch {
                            this.focus = Focus::TerminalSearch;
                            this.ensure_focus(cx).focus(window);
                            cx.notify();
                        }
                    })),
            )
            .children(status.map(|(text, color)| {
                div().flex_shrink_0().px_1().text_size(TEXT_XS).text_color(rgb(color)).child(text)
            }))
            .child(case_button)
            .child(regex_button)
            .child(previous)
            .child(next)
            .child(ui::icon_close_button("terminal-search-close", "検索を閉じる", theme)
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.close_terminal_search();
                    this.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            .into_any_element()
    }

    /// 端末に出た URL はブラウザ、パスはプレビューで開く。
    fn open_terminal_link(&mut self, link: TerminalLink) {
        let result = match link {
            TerminalLink::Url(url) => hisyocode_core::sys::open_url(&url),
            TerminalLink::Path { path, line } => {
                let (cwd, location) = match self.terminal_tab_project() {
                    Ok(Some(ProjectTarget::Local(project))) => (Some(project.cwd), project.location),
                    _ => (None, Location::Native),
                };
                self.leave_fullscreen_terminal();
                self.open_transcript_file(&path, line, cwd.as_deref(), &location)
            }
        };
        self.last_error = result.err();
    }

    /// 落としたファイルや画像のパスを、動いているプログラムへ入力する。
    fn drop_into_terminal(&mut self, id: usize, paths: &[std::path::PathBuf]) {
        if self.terminal_remote() {
            self.last_error = Some("つないだ PC のターミナルにはファイルを渡せませんでした".into());
            return;
        }
        let Some(tab) = self.terminal_tab_mut(id) else { return };
        let text = paths.iter().map(|path| terminal_path_text(path, tab.wsl)).collect::<Vec<_>>().join(" ");
        if !text.is_empty() {
            tab.worker.send(Command::Paste(text));
        }
        self.focus_terminal_pane(id);
    }

    /// 貼り付け。文字があれば文字を、画像だけなら保存してパスを入力する。
    pub(super) fn paste_terminal_clipboard(&mut self, cx: &mut Context<Self>) {
        let Some(item) = cx.read_from_clipboard() else { return };
        if let Some(text) = item.text() {
            self.paste_project_terminal(text);
            return;
        }
        let Some((id, wsl)) = self.visible_project_terminal().map(|(_, tab)| (tab.id, tab.wsl)) else { return };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let image = item.into_entries().find_map(|entry| match entry {
            gpui::ClipboardEntry::Image(image) => Some(image),
            _ => None,
        });
        let Some(image) = image else { return };
        if self.terminal_remote() {
            self.last_error = Some("つないだ PC のターミナルにはファイルを渡せませんでした".into());
            return;
        }
        cx.spawn(async move |this, cx| {
            let saved = cx.background_spawn(async move {
                crate::composer::Attachment::save_image(&home, image.format, image.bytes, true)
            }).await;
            let _ = this.update(cx, |root, cx| {
                match saved {
                    Ok(attachment) => {
                        if let Some(tab) = root.terminal_tab_mut(id) {
                            tab.worker.send(Command::Paste(terminal_path_text(&attachment.path, wsl)));
                        }
                    }
                    Err(error) => root.last_error = Some(error),
                }
                cx.notify();
            });
        }).detach();
    }
}

/// ターミナルを操作中だけキーで動かす command。パレットからは常に呼べる。
pub(super) fn is_terminal_only(command: &str) -> bool {
    matches!(command, "terminal.split" | "terminal.splitDown" | "terminal.focusNext" | "terminal.search")
}

/// シェルへそのまま渡せる形にしたパス。WSL のタブでは Linux のパスに直す。
fn terminal_path_text(path: &Path, wsl: bool) -> String {
    let raw = path.to_string_lossy().into_owned();
    let quote = |text: &str| {
        if text.chars().all(|ch| ch.is_ascii_alphanumeric() || "/._-~:@%+=,".contains(ch)) {
            text.to_owned()
        } else {
            format!("'{}'", text.replace('\'', "'\\''"))
        }
    };
    if HostOs::current() != HostOs::Windows {
        return quote(&raw);
    }
    if wsl {
        if let Some((_, linux)) = hisyocode_core::agent::location::unc_linux(&raw) {
            return quote(&linux);
        }
        let mut chars = raw.chars();
        if let (Some(drive), Some(':'), Some('\\' | '/')) = (chars.next(), chars.next(), chars.next()) {
            let rest: String = raw[3..].replace('\\', "/");
            return quote(&format!("/mnt/{}/{rest}", drive.to_ascii_lowercase()));
        }
    }
    if raw.contains(' ') { format!("\"{raw}\"") } else { raw }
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

fn grid_dimensions(bounds: Size<Pixels>, cell: Size<Pixels>) -> (u16, u16, u16, u16) {
    let cols = (bounds.width / cell.width).floor().clamp(2., 32767.) as u16;
    let rows = (bounds.height / cell.height).floor().clamp(1., 32767.) as u16;
    (cols, rows, f32::from(cell.width).round() as u16, f32::from(cell.height).round() as u16)
}

fn mouse_cell(position: Point<Pixels>, bounds: Bounds<Pixels>, cell: gpui::Size<Pixels>) -> (usize, usize, bool) {
    let x = (position.x - bounds.left()).max(px(0.)) / cell.width;
    let y = (position.y - bounds.top()).max(px(0.)) / cell.height;
    (y as usize, x as usize, x.fract() >= 0.5)
}

type CellMetrics = ((Pixels, Pixels), gpui::Size<Pixels>);

fn cached_cell_size(cache: &Cell<Option<CellMetrics>>, window: &Window) -> gpui::Size<Pixels> {
    let rem = window.rem_size();
    let font_size = TEXT_XS.to_pixels(rem);
    let key = (font_size, rem);
    if let Some((_, cell)) = cache.get().filter(|(cached_key, _)| *cached_key == key) {
        return cell;
    }
    let text = window.text_system();
    let font = text.resolve_font(&gpui::font(terminal_font()));
    let width = text.advance(font, font_size, 'M')
        .map_or_else(|_| text_units(7.2).to_pixels(rem), |size| size.width.max(px(1.)));
    let cell = size(width, ROW_HEIGHT.to_pixels(rem));
    cache.set(Some((key, cell)));
    cell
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
    start: usize,
    end: usize,
    style: TextStyle,
    ascii: bool,
    text: String,
}

#[derive(Clone, Copy, PartialEq)]
struct PaintParams {
    accent: u32,
    on_accent: u32,
    background: u32,
    font_size: Pixels,
    cell: gpui::Size<Pixels>,
}

#[derive(Default)]
struct PaintCache {
    params: Option<PaintParams>,
    rows: Vec<(Arc<[terminal_worker::Cell]>, RowPaint)>,
    block_row: Option<(Arc<[terminal_worker::Cell]>, usize, RowPaint)>,
    characters: HashMap<(char, bool, bool, u32), Arc<ShapedText>>,
    #[cfg(test)]
    row_builds: usize,
}

#[derive(Default)]
struct RowPaint {
    backgrounds: Vec<(usize, usize, gpui::Rgba)>,
    text: Vec<PaintText>,
    underlines: Vec<Decoration<UnderlineStyle>>,
    strikes: Vec<Decoration<StrikethroughStyle>>,
}

struct PaintText {
    x: Pixels,
    baseline: Pixels,
    color: gpui::Hsla,
    shaped: Arc<ShapedText>,
}

struct ShapedText {
    layout: Arc<gpui::LineLayout>,
    glyph_sizes: Vec<gpui::Size<Pixels>>,
}

struct Decoration<T> {
    origin: Point<Pixels>,
    end: Pixels,
    style: T,
}

fn push_decoration<T: PartialEq>(runs: &mut Vec<Decoration<T>>, origin: Point<Pixels>, end: Pixels, style: T) {
    if let Some(last) = runs.last_mut().filter(|last| {
        last.style == style && last.origin.y == origin.y && (last.end - origin.x).abs() < px(0.001)
    }) {
        last.end = end;
    } else {
        runs.push(Decoration { origin, end, style });
    }
}

struct TerminalShaper<'a> {
    text_system: &'a gpui::WindowTextSystem,
    params: PaintParams,
    characters: &'a mut HashMap<(char, bool, bool, u32), Arc<ShapedText>>,
}

impl TerminalShaper<'_> {
    fn shape(&mut self, span: &TextSpan) -> Arc<ShapedText> {
        let mut chars = span.text.chars();
        let first = chars.next().unwrap();
        let bold = span.style.flags.contains(TerminalFlags::BOLD);
        let italic = span.style.flags.contains(TerminalFlags::ITALIC);
        let key = (!span.ascii && chars.next().is_none())
            .then_some((first, bold, italic, f32::from(self.params.font_size).to_bits()));
        if let Some(shaped) = key.and_then(|key| self.characters.get(&key)) {
            return shaped.clone();
        }
        let mut font = gpui::font(terminal_font());
        font.features = FontFeatures::disable_ligatures();
        if bold {
            font.weight = FontWeight::BOLD;
        }
        if italic {
            font.style = FontStyle::Italic;
        }
        let run = TextRun {
            len: span.text.len(),
            font,
            color: gpui::black(),
            background_color: None,
            underline: None,
            strikethrough: None,
        };
        let layout = self.text_system.layout_line(
            &span.text, self.params.font_size, &[run], span.ascii.then_some(self.params.cell.width),
        );
        let glyph_sizes = layout.runs.iter().map(|run| {
            self.text_system.bounding_box(run.font_id, layout.font_size).size
        }).collect();
        let shaped = Arc::new(ShapedText { layout, glyph_sizes });
        if let Some(key) = key {
            if self.characters.len() == 4096 {
                self.characters.clear();
            }
            self.characters.insert(key, shaped.clone());
        }
        shaped
    }

    fn row(&mut self, cells: &[terminal_worker::Cell], block_col: Option<usize>) -> RowPaint {
        let mut row = RowPaint::default();
        let mut spans: Vec<TextSpan> = Vec::new();
        for (col, cell) in cells.iter().enumerate() {
            let flags = if cell.mark == Mark::Link { cell.flags | TerminalFlags::UNDERLINE } else { cell.flags };
            let (mut fg, bg) = if cell.selected {
                (self.params.on_accent, self.params.accent)
            } else {
                (cell.fg, cell.bg)
            };
            let background = match cell.mark {
                Mark::Found if !cell.selected => Some(Theme::mix(self.params.accent, bg, 32)),
                Mark::Current if !cell.selected => {
                    fg = self.params.on_accent;
                    Some(rgb(self.params.accent))
                }
                _ => (bg != self.params.background).then(|| rgb(bg)),
            };
            if let Some(color) = background {
                if let Some(last) = row.backgrounds.last_mut().filter(|last| last.1 == col && last.2 == color) {
                    last.1 += 1;
                } else {
                    row.backgrounds.push((col, col + 1, color));
                }
            }
            let decorations = TerminalFlags::ALL_UNDERLINES | TerminalFlags::STRIKEOUT;
            if flags.intersects(TerminalFlags::WIDE_CHAR_SPACER | TerminalFlags::LEADING_WIDE_CHAR_SPACER | TerminalFlags::HIDDEN)
                || (cell.text == ' ' && cell.marks.is_none() && !flags.intersects(decorations))
            {
                continue;
            }
            let style = TextStyle {
                color: if block_col == Some(col) { bg } else { fg },
                flags: flags & (TerminalFlags::BOLD_ITALIC | TerminalFlags::DIM | decorations),
            };
            let ascii = cell.text.is_ascii() && cell.marks.is_none();
            if let Some(last) = spans.last_mut().filter(|last| ascii && last.ascii && last.end == col && last.style == style) {
                last.text.push(cell.text);
                last.end += 1;
            } else {
                let mut text = String::from(cell.text);
                if let Some(marks) = &cell.marks {
                    text.extend(marks.iter());
                }
                spans.push(TextSpan { start: col, end: col + 1, style, ascii, text });
            }
        }
        for span in spans {
            let shaped = self.shape(&span);
            let layout = &shaped.layout;
            let x = self.params.cell.width * span.start as f32;
            let baseline = (self.params.cell.height - layout.ascent - layout.descent) / 2. + layout.ascent;
            let flags = span.style.flags;
            let mut color: gpui::Hsla = rgb(span.style.color).into();
            if flags.contains(TerminalFlags::DIM) {
                color.a = 0.66;
            }
            if flags.intersects(TerminalFlags::ALL_UNDERLINES | TerminalFlags::STRIKEOUT) {
                // Match the origins and the zero-width fallback in GPUI's paint_line.
                if let Some(first) = layout.runs.first().and_then(|run| run.glyphs.first()) {
                    let left = x + first.position.x;
                    let right = left + layout.width;
                    let left = if left == right {
                        left - shaped.glyph_sizes.last().unwrap().width / 2.
                    } else {
                        left
                    };
                    if flags.intersects(TerminalFlags::ALL_UNDERLINES) {
                        push_decoration(&mut row.underlines, point(left, baseline + layout.descent * 0.618), right,
                            UnderlineStyle { color: Some(color), thickness: px(1.), wavy: flags.contains(TerminalFlags::UNDERCURL) });
                    }
                    if flags.contains(TerminalFlags::STRIKEOUT) {
                        push_decoration(&mut row.strikes, point(left, (layout.ascent * 0.5 + baseline) * 0.5), right,
                            StrikethroughStyle { color: Some(color), thickness: px(1.) });
                    }
                }
            }
            row.text.push(PaintText { x, baseline, color, shaped });
        }
        row
    }
}

impl PaintCache {
    fn prepare(&mut self, grid: &Grid, params: PaintParams, block: Option<(usize, usize)>, window: &Window) {
        if self.params != Some(params) {
            self.rows.clear();
            self.block_row = None;
            self.params = Some(params);
        }
        self.rows.truncate(grid.rows.len());
        let mut shaper = TerminalShaper { text_system: window.text_system(), params, characters: &mut self.characters };
        for (index, cells) in grid.rows.iter().enumerate() {
            if let Some((source, row)) = self.rows.get_mut(index) {
                if !Arc::ptr_eq(source, cells) {
                    #[cfg(test)]
                    { self.row_builds += 1; }
                    *row = shaper.row(cells, None);
                    *source = cells.clone();
                }
            } else {
                #[cfg(test)]
                { self.row_builds += 1; }
                self.rows.push((cells.clone(), shaper.row(cells, None)));
            }
        }
        if let Some((row, col)) = block {
            let cells = &grid.rows[row];
            if self.block_row.as_ref().is_none_or(|(source, old_col, _)| !Arc::ptr_eq(source, cells) || *old_col != col) {
                self.block_row = Some((cells.clone(), col, shaper.row(cells, Some(col))));
            }
        }
    }
}

fn paint_grid(
    grid: &Grid,
    cache: &mut PaintCache,
    theme: Theme,
    focused: bool,
    bounds: Bounds<Pixels>,
    cell_size: gpui::Size<Pixels>,
    window: &mut Window,
) -> GridPaintStats {
    use TerminalCursorShape::*;
    let Some(style) = grid.style else { return GridPaintStats::default() };
    let width = cell_size.width;
    let row_height = cell_size.height;
    let cursor = style.cursor;
    let cursor_cell = (cursor.shape != Hidden).then(|| usize::try_from(cursor.row).ok())
        .flatten().and_then(|row| Some((row, grid.rows.get(row)?.get(cursor.col)?)));
    let block = cursor_cell.filter(|_| cursor.shape == Block && focused).map(|(row, _)| (row, cursor.col));
    cache.prepare(grid, PaintParams {
        accent: theme.accent,
        on_accent: theme.on_accent,
        background: style.background,
        font_size: TEXT_XS.to_pixels(window.rem_size()),
        cell: cell_size,
    }, block, window);

    let mut stats = GridPaintStats::default();
    if style.background != theme.log {
        window.paint_quad(fill(bounds, rgb(style.background)));
        stats.quad();
    }
    if cache.rows.iter().any(|(_, row)| !row.backgrounds.is_empty()) {
        stats.layer();
        window.paint_layer(bounds, |window| {
            for (index, (_, row)) in cache.rows.iter().enumerate() {
                let y = row_height * index as f32;
                for &(start, end, color) in &row.backgrounds {
                    let origin = bounds.origin + point(width * start as f32, y);
                    window.paint_quad(fill(Bounds::new(origin, size(width * (end - start) as f32, row_height)), color));
                    stats.quad();
                }
            }
        });
    }

    let cursor_bounds = cursor_cell.map(|(row, cell)| {
        let origin = bounds.origin + point(width * cursor.col as f32, row_height * row as f32);
        let width = if cell.flags.contains(TerminalFlags::WIDE_CHAR) { width * 2. } else { width };
        Bounds::new(origin, size(width, row_height))
    });
    let cursor_color = rgb(style.cursor_color);
    let mask = window.content_mask().bounds;
    stats.layer();
    window.paint_layer(bounds, |window| {
        if let Some(mut cursor_bounds) = cursor_bounds.filter(|_| focused) {
            match cursor.shape {
                Beam => cursor_bounds.size.width = px(2.),
                Underline => {
                    cursor_bounds.origin.y += row_height - px(2.);
                    cursor_bounds.size.height = px(2.);
                }
                _ => {}
            }
            window.paint_quad(fill(cursor_bounds, cursor_color));
            stats.quad();
        }
        for (index, (_, row)) in cache.rows.iter().enumerate() {
            let row = if block.is_some_and(|(row, _)| index == row) {
                &cache.block_row.as_ref().unwrap().2
            } else {
                row
            };
            let origin = bounds.origin + point(px(0.), row_height * index as f32);
            for run in &row.underlines {
                window.paint_underline(origin + run.origin, run.end - run.origin.x, &run.style);
            }
            for run in &row.strikes {
                window.paint_strikethrough(origin + run.origin, run.end - run.origin.x, &run.style);
            }
            for text in &row.text {
                let layout = &text.shaped.layout;
                for (run, &glyph_size) in layout.runs.iter().zip(&text.shaped.glyph_sizes) {
                    for glyph in &run.glyphs {
                        let base = origin + point(text.x + glyph.position.x, px(0.));
                        if !Bounds::new(base, glyph_size).intersects(&mask) {
                            continue;
                        }
                        let glyph_origin = base + point(px(0.), text.baseline);
                        let _ = if glyph.is_emoji {
                            window.paint_emoji(glyph_origin, run.font_id, glyph.id, layout.font_size)
                        } else {
                            window.paint_glyph(glyph_origin, run.font_id, glyph.id, layout.font_size, text.color)
                        };
                    }
                }
            }
        }
    });
    if let Some(cursor_bounds) = cursor_bounds.filter(|_| !focused) {
        window.paint_quad(outline(cursor_bounds, cursor_color, gpui::BorderStyle::Solid));
        stats.quad();
    }
    stats
}

#[derive(Default)]
struct GridPaintStats {
    #[cfg(test)]
    layers: usize,
    #[cfg(test)]
    quads: usize,
}

impl GridPaintStats {
    fn layer(&mut self) {
        #[cfg(test)]
        { self.layers += 1; }
    }

    fn quad(&mut self) {
        #[cfg(test)]
        { self.quads += 1; }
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

fn terminal_tab_title(repo: Option<&str>, index: usize, label: &str) -> String {
    let Some(repo) = repo else { return label.into(); };
    let title = if index == 0 { repo.to_owned() } else { format!("{repo} {}", index + 1) };
    if label.is_empty() { title } else { format!("{title} · {label}") }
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

    #[test]
    fn project_scrollback_restores_only_for_first_tab() {
        assert!(should_restore_project_scrollback(None));
        let panel = Panel::default();
        assert!(should_restore_project_scrollback(Some(&panel)));
        let mut workers = Workers::default();
        let mut panel = Panel::default();
        push_test_tab(&mut workers, &mut panel, "k", "first", MemoryShell::default());
        assert!(!should_restore_project_scrollback(Some(&panel)));
        for tab in panel.tabs.drain(..) { tab.worker.close(); }
    }

    fn push_test_tab(workers: &mut Workers, panel: &mut Panel, key: &str, title: &str, shell: impl ShellIo + Send + 'static) {
        let id = workers.id();
        let worker = workers.start(Target::Panel(Some(key.into()), id), move || {
            Ok((ProjectTerminal::new(Box::new(shell)), None))
        }).unwrap();
        panel.push(id, worker, title.into(), None);
    }

    #[test]
    fn split_keeps_two_tabs_visible_and_collapses_when_one_closes() {
        let mut workers = Workers::default();
        let mut panel = Panel::default();
        for title in ["a", "b", "c"] {
            push_test_tab(&mut workers, &mut panel, "k", title, MemoryShell::default());
        }
        let ids: Vec<usize> = panel.tabs.iter().map(|tab| tab.id).collect();
        panel.active = 0;
        panel.split = Some(Split { id: ids[1], vertical: false, second: true });
        assert_eq!(panel.visible_ids(), [ids[0], ids[1]]);
        assert_eq!(panel.focused(), 1);
        panel.select(ids[2]);
        assert_eq!(panel.visible_ids(), [ids[0], ids[2]]);
        panel.select(ids[0]);
        assert_eq!(panel.focused(), 0);
        panel.remove(0);
        assert!(panel.split.is_none());
        assert_eq!(panel.tabs[panel.active].id, ids[2]);
    }

    #[cfg(unix)]
    #[test]
    fn dropped_paths_are_quoted_for_the_shell() {
        assert_eq!(terminal_path_text(Path::new("/tmp/shot.png"), false), "/tmp/shot.png");
        assert_eq!(terminal_path_text(Path::new("/tmp/a b's.png"), false), "'/tmp/a b'\\''s.png'");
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

    /// 最初の出力を返し、続きは合図があるまで返さない。最初のフレームを描いたあとに届く出力を作る。
    struct LateOutput(Option<Vec<u8>>, Arc<std::sync::atomic::AtomicBool>, Vec<u8>);
    impl ShellIo for LateOutput {
        fn write(&mut self, _: &[u8]) -> Result<(), String> {
            Ok(())
        }
        fn read(&mut self) -> Result<Vec<u8>, String> {
            if let Some(first) = self.0.take() {
                return Ok(first);
            }
            if self.1.load(std::sync::atomic::Ordering::Acquire) {
                return Ok(std::mem::take(&mut self.2));
            }
            Ok(Vec::new())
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
    fn project_terminal_frames_and_input_keep_background_regions_cached(cx: &mut gpui::TestAppContext) {
        use crate::root::test_session;
        use crate::ui_diagnostics::{draw_for_bounds, measure_frame};
        use hisyocode_core::session::{TurnItem, TurnStatus};
        use std::time::Duration;

        let folder = tempfile::tempdir().unwrap();
        let mut session = test_session("terminal-cache", "端末の計測", TurnStatus::Running);
        session.cwd = Some(folder.path().to_owned());
        session.turns[0].items.extend((0..300).map(|i| TurnItem::AssistantMessage {
            text: format!("## 作業 {i}\n\n会話の本文です。"),
        }));
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (layer, cx) = cx.add_window_view(|_, cx| {
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.show_panel_tab(super::super::right_panel::PanelTab::Diff);
            let key = root.project_target().unwrap().key();
            let panel = root.project_terminals.projects.entry(key.clone()).or_default();
            push_test_tab(&mut root.terminal_workers, panel, &key, "sh",
                InputSpy(written.clone(), b"READY".to_vec()));
            root.focus = Focus::Terminal;
            let root = cx.new(|cx| {
                super::super::start_terminal_wakeup(&mut root, cx);
                root
            });
            super::super::TurnSpinnerWindow::new(root, cx)
        });
        let view = layer.read_with(cx, |layer, _| layer.root.clone());
        cx.simulate_resize(size(px(1600.), px(1000.)));
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("right-panel").is_some());
        assert!(cx.debug_bounds("sidebar-resize").is_some());
        let rows = view.read_with(cx, |root, _| root.detail_list.item_count());
        assert!(rows >= 250, "transcript rows: {rows}");

        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, app| window.draw(app).clear());
        let wait_for_patch = |cx: &mut gpui::VisualTestContext, ready: &dyn Fn(&Tab) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                cx.run_until_parked();
                if view.read_with(cx, |root, _| ready(root.visible_project_terminal().unwrap().1)) {
                    break;
                }
                assert!(Instant::now() < deadline, "terminal wakeup timed out");
                std::thread::sleep(Duration::from_millis(1));
            }
        };
        wait_for_patch(cx, &|tab| tab.grid.rows.first().is_some_and(|row| row[0].text == 'R'));
        draw(cx);
        // GPUI refreshes the window once when changing from pointer to keyboard navigation.
        cx.simulate_keystrokes("a");
        draw(cx);

        for (fullscreen, background) in [(false, 0x223344), (true, 0x334455)] {
            if fullscreen {
                view.update(cx, |root, cx| {
                    root.toggle_fullscreen_terminal(true).unwrap();
                    cx.notify();
                });
                draw(cx);
            }
            let spans = measure_frame(|| {
                view.update(cx, |root, _| {
                    root.visible_project_terminal().unwrap().1.worker.send(Command::Layout {
                        colors: (0xeeeeee, background),
                        size: None,
                    });
                });
                wait_for_patch(cx, &|tab| tab.grid.style.is_some_and(|style| style.background == background));
                draw(cx);
            });
            assert!(spans.iter().any(|&(name, _)| name == "render.terminal"));
            let input = measure_frame(|| {
                cx.simulate_keystrokes("a ctrl-k tab");
                draw(cx);
            });
            for (phase, sample) in [("patch", spans), ("input", input)] {
                for (name, _) in &sample {
                    assert!(!name.starts_with("render.transcript") && !name.starts_with("render.sidebar")
                        && *name != "render.right_panel", "fullscreen={fullscreen} {phase}: {sample:?}");
                }
            }
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while written.lock().unwrap().as_slice() != b"aa\x0b\ta\x0b\t" {
            assert!(Instant::now() < deadline, "terminal keys did not reach the worker");
            std::thread::sleep(Duration::from_millis(1));
        }
        eprintln!("terminal region cache rows={rows} drawer_background_renders=0 fullscreen_sidebar_renders=0");
    }

    #[cfg(target_os = "linux")]
    const BENCH_COLUMNS: usize = 120;
    #[cfg(target_os = "linux")]
    const BENCH_ROWS: usize = 40;

    #[cfg(target_os = "linux")]
    fn benchmark_row(phase: usize) -> Arc<[terminal_worker::Cell]> {
        (0..BENCH_COLUMNS).map(|col| {
            let group = col / 12;
            let text = match col % 12 {
                0 => ['日', '本', '語'][phase % 3],
                1 => ' ',
                2..=7 => ['─', '│', '╭', '╮', '╰', '╯'][col % 12 - 2],
                8 => 'e',
                9 => '→',
                _ => 'A',
            };
            let flags = match col % 12 {
                0 => TerminalFlags::WIDE_CHAR,
                1 => TerminalFlags::WIDE_CHAR_SPACER,
                _ => TerminalFlags::empty(),
            } | if group % 2 == 0 { TerminalFlags::BOLD | TerminalFlags::UNDERCURL } else {
                TerminalFlags::ITALIC | TerminalFlags::DIM | TerminalFlags::STRIKEOUT
            };
            terminal_worker::Cell {
                text,
                marks: (col % 12 == 8).then(|| vec!['\u{301}'].into_boxed_slice()),
                fg: if group % 2 == 0 { 0xffd700 } else { 0x7cdfff },
                bg: if group % 2 == 0 { 0x172946 } else { 0x50353a },
                flags,
                selected: group == 2,
                mark: match group { 3 => Mark::Found, 4 => Mark::Current, 5 => Mark::Link, _ => Mark::None },
            }
        }).collect()
    }

    #[cfg(target_os = "linux")]
    struct GridBenchmark {
        grid: Grid,
        cache: PaintCache,
        stats: GridPaintStats,
    }

    #[cfg(target_os = "linux")]
    impl Render for GridBenchmark {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let entity = cx.entity();
            canvas(|_, _, _| (), move |bounds, (), window, cx| {
                entity.update(cx, |bench, _| {
                    bench.stats = paint_grid(&bench.grid, &mut bench.cache, Theme::current(), true,
                        bounds, size(px(8.), px(18.)), window);
                });
            }).size_full()
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    #[ignore = "requires an X11 display and the native GPUI text system"]
    fn project_terminal_grid_native_benchmark() {
        use super::terminal_worker::{Cursor, GridStyle};

        gpui::Application::new().run(|cx| {
            let handle = cx.open_window(gpui::WindowOptions {
                window_bounds: Some(gpui::WindowBounds::Windowed(Bounds::new(point(px(0.), px(0.)), size(px(1024.), px(768.))))),
                ..Default::default()
            }, |_, cx| cx.new(|_| GridBenchmark {
                grid: Grid {
                    rows: (0..BENCH_ROWS).map(benchmark_row).collect(),
                    style: Some(GridStyle {
                        mouse: TerminalMode::empty(),
                        cursor: Cursor { row: 0, col: 2, shape: TerminalCursorShape::Block },
                        cursor_color: 0xffffff,
                        background: 0x151515,
                    }),
                },
                cache: PaintCache::default(),
                stats: GridPaintStats::default(),
            })).unwrap();
            let draw = |cx: &mut gpui::App| gpui::AnyWindowHandle::from(handle)
                .update(cx, |_, window, app| window.draw(app).clear()).unwrap();
            draw(cx);
            for (kind, expected_rows) in [("one-row", 1), ("cursor-only", 0), ("scroll", BENCH_ROWS)] {
                let mut samples = Vec::new();
                for step in 0..31 {
                    let (before, expected_chars) = handle.update(cx, |bench, _, cx| {
                        match kind {
                            "one-row" => bench.grid.rows[1] = benchmark_row(step),
                            "cursor-only" => bench.grid.style.as_mut().unwrap().cursor.col = 2 + step % 5,
                            "scroll" => {
                                bench.grid.rows = (step + 1..=step + BENCH_ROWS).map(benchmark_row).collect();
                            }
                            _ => unreachable!(),
                        }
                        cx.notify();
                        (bench.cache.row_builds, bench.cache.characters.len())
                    }).unwrap();
                    let start = Instant::now();
                    draw(cx);
                    samples.push(start.elapsed());
                    handle.update(cx, |bench, _, _| {
                        assert_eq!(bench.cache.row_builds - before, expected_rows);
                        assert_eq!(bench.cache.characters.len(), expected_chars);
                        assert_eq!(bench.stats.layers, 2);
                        assert!(bench.stats.quads <= BENCH_ROWS * (BENCH_COLUMNS / 12) + 2);
                    }).unwrap();
                }
                samples.sort();
                handle.update(cx, |bench, _, _| {
                    assert!(bench.cache.characters.values().any(|text| {
                        text.layout.runs.iter().any(|run| !run.glyphs.is_empty())
                    }));
                    let old_layers: usize = bench.cache.rows.iter().map(|(_, row)| row.text.len()).sum();
                    eprintln!("terminal grid {kind} n={} p50={:.3}ms p95={:.3}ms row_hits={}/{} characters={} layers={} previous_layers={} quads={} previous_background_quads>={}",
                        samples.len(), samples[15].as_secs_f64() * 1_000., samples[29].as_secs_f64() * 1_000.,
                        BENCH_ROWS - expected_rows, BENCH_ROWS, bench.cache.characters.len(), bench.stats.layers,
                        old_layers, bench.stats.quads, BENCH_COLUMNS * BENCH_ROWS);
                    assert!(old_layers > 3_000);
                }).unwrap();
            }
            cx.spawn(async |cx| {
                cx.update(|cx| cx.quit()).unwrap();
            }).detach();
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

        let grid_height = view.read_with(cx, |root, _| root.visible_project_terminal().unwrap().1.size.unwrap().0.height);
        let app_control_home = tempfile::tempdir().unwrap();
        let (controller, target) = crate::root::app_control_ui::tests::app_control_fixture(app_control_home.path());
        controller.allow(&target).unwrap();
        view.update(cx, |root, cx| {
            root.app_control.controller = Some(controller);
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let bar = cx.debug_bounds("app-control-bar").unwrap();
        let maximized = cx.debug_bounds("project-terminal").unwrap();
        assert!(bar.size.height > px(0.));
        assert_eq!(maximized.top(), bar.bottom());
        assert_eq!(maximized.bottom(), px(720.));
        view.read_with(cx, |root, _| {
            let height = root.visible_project_terminal().unwrap().1.size.unwrap().0.height;
            assert_eq!(grid_height - height, bar.size.height);
        });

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
                Ok((ProjectTerminal::new(Box::new(spy)), None))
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

    #[gpui::test]
    fn fullscreen_search_bar_takes_typing_and_reports_matches(cx: &mut gpui::TestAppContext) {
        let written = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            let id = root.terminal_workers.id();
            let spy = InputSpy(written.clone(), b"one needle\r\ntwo Needle\r\n".to_vec());
            let worker = root.terminal_workers.start(Target::Panel(None, id), move || {
                Ok((ProjectTerminal::new(Box::new(spy)), None))
            }).unwrap();
            root.project_terminals.independent.push(id, worker, "sh".into(), None);
            root
        });
        cx.simulate_resize(size(px(1280.), px(720.)));
        cx.simulate_keystrokes(crate::keys::FULLSCREEN_TERMINAL);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_keystrokes("ctrl-shift-f");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("terminal-search").is_some());
        view.update(cx, |root, _| {
            root.type_text("needle");
            root.wait_for_terminal_test(|root| {
                root.project_terminals.search.as_ref().is_some_and(|search| search.status == Some((2, 2)))
            });
        });
        cx.simulate_keystrokes("shift-enter");
        view.update(cx, |root, _| root.wait_for_terminal_test(|root| {
            root.project_terminals.search.as_ref().is_some_and(|search| search.status == Some((1, 2)))
        }));
        cx.simulate_keystrokes("escape");
        assert!(view.read_with(cx, |root, _| root.project_terminals.search.is_none() && root.focus == Focus::Terminal));
        assert!(written.lock().unwrap().is_empty());
    }

    #[test]
    fn terminal_keys_do_nothing_outside_the_terminal() {
        let mut root = RootView::with_sessions(Vec::new());
        for key in ["ctrl-shift-f", "ctrl-shift-d", "ctrl-shift-o", "ctrl-shift-]", "cmd-d"] {
            let _ = root.handle_key(key);
            assert!(root.project_terminals.search.is_none(), "{key}");
            assert!(!root.project_terminal_open(), "{key}");
            assert_ne!(root.focus, Focus::TerminalSearch, "{key}");
        }
    }

    #[test]
    fn registered_tabs_start_once_the_folder_is_allowed() {
        use hisyocode_core::project_actions;

        let base = std::env::temp_dir().join(format!("hisyocode-presets-{}", std::process::id()));
        let (home, project) = (base.join("home"), base.join("project"));
        std::fs::create_dir_all(&project).unwrap();
        let (program, args) = if cfg!(windows) {
            ("cmd.exe", vec!["/D".into(), "/C".into(), "exit".into(), "0".into()])
        } else {
            ("true", vec![])
        };
        let action = project_actions::add(&project, "登録コマンド", program, args).unwrap();
        project_actions::set_when(&project, &action.id, Some("terminal")).unwrap();

        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(home.clone());
        root.new_thread.open = true;
        root.new_thread.cwd = project.to_string_lossy().into_owned();
        root.toggle_project_terminal().unwrap();
        let key = root.terminal_project().unwrap().key();
        assert_eq!(root.project_terminals.projects[&key].tabs.len(), 1);
        assert_eq!(root.pending_confirm.as_ref().map(|pending| pending.command.as_str()), Some("action.trust"));

        root.dispatch("confirm").unwrap();
        let panel = &root.project_terminals.projects[&key];
        assert_eq!(panel.tabs.len(), 2);
        assert_eq!(panel.active, 1);
        root.wait_for_terminal_test(|root| root.visible_project_terminal().is_some_and(|(_, tab)| tab.title == "登録コマンド"));
        assert_eq!(project_actions::permission(&home, &root.terminal_project().unwrap()), Ok(Some(true)));

    }

    #[gpui::test]
    fn split_keys_move_input_between_the_panes(cx: &mut gpui::TestAppContext) {
        let written = [Arc::new(std::sync::Mutex::new(Vec::new())), Arc::new(std::sync::Mutex::new(Vec::new()))];
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            for (index, written) in written.iter().enumerate() {
                let id = root.terminal_workers.id();
                let spy = InputSpy(written.clone(), Vec::new());
                let worker = root.terminal_workers.start(Target::Panel(None, id), move || {
                    Ok((ProjectTerminal::new(Box::new(spy)), None))
                }).unwrap();
                root.project_terminals.independent.push(id, worker, format!("t{index}"), None);
            }
            let panel = &mut root.project_terminals.independent;
            panel.active = 0;
            panel.split = Some(Split { id: panel.tabs[1].id, vertical: false, second: false });
            root
        });
        cx.simulate_resize(size(px(1280.), px(720.)));
        cx.simulate_keystrokes(crate::keys::FULLSCREEN_TERMINAL);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_keystrokes("a ctrl-shift-]");
        cx.simulate_keystrokes("b");
        view.update(cx, |root, _| root.wait_for_terminal_test(|_| written[0].lock().unwrap().ends_with(b"a")
            && written[1].lock().unwrap().ends_with(b"b")));
        assert_eq!(*written[0].lock().unwrap(), b"a");
        assert_eq!(*written[1].lock().unwrap(), b"b");
    }

    #[gpui::test]
    fn fullscreen_output_is_drawn_while_the_window_is_not_reported_active(cx: &mut gpui::TestAppContext) {
        let release = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let gate = release.clone();
        let (view, cx) = cx.add_window_view(move |_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.desktop_services = true;
            let id = root.terminal_workers.id();
            let spy = LateOutput(Some(b"x".to_vec()), gate, b"\rprompt$ ".to_vec());
            let worker = root.terminal_workers.start(Target::Panel(None, id), move || {
                Ok((ProjectTerminal::new(Box::new(spy)), Some(Started::Project("sh".into(), false))))
            }).unwrap();
            root.project_terminals.independent.push(id, worker, String::new(), None);
            root
        });
        cx.simulate_resize(size(px(1280.), px(720.)));
        cx.simulate_keystrokes(crate::keys::FULLSCREEN_TERMINAL);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let deadline = Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let drawn = view.update(cx, |root, cx| {
                root.unread.focused = false;
                root.apply_terminal_updates(cx);
                root.visible_project_terminal().is_some_and(|(_, tab)| {
                    let first = tab.grid.rows.first().map(|row| row.iter().take(8).map(|cell| cell.text).collect::<String>());
                    if first.as_deref().is_some_and(|text| text.starts_with('x')) {
                        release.store(true, std::sync::atomic::Ordering::Release);
                    }
                    first.as_deref() == Some("prompt$ ")
                })
            });
            if drawn {
                break;
            }
            assert!(Instant::now() < deadline, "shell output never reached the grid");
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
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

    #[cfg(unix)]
    #[gpui::test]
    fn project_git_workspace_repo_switch_sets_terminal_cwd_and_tab_titles(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        hisyocode_core::terminal::set_default_shell(dir.path(), "sh").unwrap();
        let main = dir.path().join("repo-a");
        let extra = dir.path().join("repo-b");
        std::fs::create_dir(&main).unwrap();
        std::fs::create_dir(&extra).unwrap();
        let mut session = super::super::tests::session("multi-terminal", "端末", hisyocode_core::session::TurnStatus::Completed);
        session.cwd = Some(main.clone());
        let key = super::super::ThreadKey::of(&session);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![session]);
            root.term_base = Some(dir.path().to_owned());
            root.workspaces.put(hisyocode_core::workspaces::Workspace {
                name: "workspace".into(), folder: main.display().to_string(),
                additional_folders: vec![extra.display().to_string()], ..Default::default()
            });
            root.workspaces.threads.insert(key.clone(), 1);
            root.select_key(&key);
            root.toggle_project_terminal().unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(1440.), px(900.)));
        let title = |root: &RootView| {
            let project = root.terminal_tab_project().unwrap().unwrap();
            let (panel, tab) = root.visible_project_terminal().unwrap();
            terminal_tab_title(root.terminal_repo_label(&project).as_deref(), panel.active, &tab.title)
        };
        view.update(cx, |root, _| {
            root.wait_for_terminal_test(|root| root.visible_project_terminal().is_some_and(|(_, tab)| tab.starting.is_none()));
            assert_eq!(title(root), "repo-a · sh");
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let switch = cx.debug_bounds("terminal-repo-switch").unwrap().center();
        cx.simulate_click(switch, gpui::Modifiers::default());
        view.update(cx, |root, _| {
            assert_eq!(root.terminal_project().unwrap().cwd, extra);
            assert!(title(root).starts_with("repo-b"));
            root.add_project_terminal().unwrap();
            root.wait_for_terminal_test(|root| root.visible_project_terminal().is_some_and(|(_, tab)|
                tab.starting.is_none() && tab.grid.rows.iter().any(|row| row.iter().any(|cell| cell.text != ' '))));
            let (_, tab) = root.visible_project_terminal().unwrap();
            tab.worker.send(Command::Write(b"printf 'ready' > .terminal-cwd\r".to_vec()));
            root.wait_for_terminal_test(|_| std::fs::read_to_string(extra.join(".terminal-cwd")).is_ok_and(|text| text == "ready"));
            assert_eq!(title(root), "repo-b 2 · sh");
            assert!(!main.join(".terminal-cwd").exists());
            root.cycle_project_repo().unwrap();
            assert_eq!(root.terminal_project().unwrap().cwd, main);
            assert_eq!(title(root), "repo-a · sh");
        });
    }

    #[test]
    fn project_terminal_repo_selection_preserves_a_wsl_unc_location() {
        let mut root = RootView::with_sessions(Vec::new());
        root.new_thread.open = true;
        root.new_thread.workspace = Some(1);
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            name: "mixed".into(), folder: r"C:\work\main".into(), location: Location::Native,
            additional_folders: vec![r"\\wsl.localhost\Ubuntu\home\dev\extra".into()], ..Default::default()
        });

        assert_eq!(root.terminal_project().unwrap().location, Location::Native);
        root.cycle_project_repo().unwrap();
        let target = root.terminal_project().unwrap();
        assert_eq!(target.cwd, Path::new("/home/dev/extra"));
        assert_eq!(target.location, Location::Wsl { distro: "Ubuntu".into() });
        assert_eq!(root.terminal_project().unwrap(), target);
        root.cycle_project_repo().unwrap();
        assert_eq!(root.terminal_project().unwrap().location, Location::Native);
    }

    #[test]
    fn project_terminal_keeps_an_additional_repo_in_another_wsl_distro() {
        let mut root = RootView::with_sessions(Vec::new());
        let ubuntu = Location::Wsl { distro: "Ubuntu".into() };
        let debian = Location::Wsl { distro: "Debian".into() };
        let extra = r"\\wsl.localhost\Debian\home\user\repo";
        root.new_thread.open = true;
        root.new_thread.workspace = Some(1);
        root.new_thread.location = ubuntu.clone();
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            name: "workspace".into(), folder: "/home/user/main".into(), location: ubuntu.clone(),
            additional_folders: vec![extra.into()], ..Default::default()
        });

        assert_eq!(root.terminal_project().unwrap().location, ubuntu);
        root.cycle_project_repo().unwrap();
        let project = root.terminal_project().unwrap();
        assert_eq!(project.cwd, Path::new("/home/user/repo"));
        assert_eq!(project.location, debian);
        let folders = CheckpointFolders { configured_at: None, additional: vec![extra.into()] };
        assert_eq!(folders.load(Path::new("/home/user/main"), &ubuntu),
            [PathBuf::from("/home/user/main"), PathBuf::from(extra)]);
    }

    #[cfg(unix)]
    #[test]
    fn project_git_pr_commands_use_the_linked_worktree_when_an_extra_repo_is_selected() {
        use std::os::unix::fs::PermissionsExt;
        const TRACE: &str = "HISYOCODE_TEST_PR_WORKTREE_TRACE";
        let Some(trace) = std::env::var_os(TRACE) else {
            let dir = tempfile::tempdir().unwrap();
            let gh = dir.path().join("gh");
            std::fs::write(&gh, r#"#!/bin/sh
printf '%s %s\n' "$2" "$(pwd -P)" >> "$HISYOCODE_TEST_PR_WORKTREE_TRACE"
case "$2" in
    view) printf '%s\n' '{"number":54,"title":"test","headRefOid":"abcdefg","baseRefName":"main"}' ;;
    list) printf '[]\n' ;;
esac
"#).unwrap();
            std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o700)).unwrap();
            let name = module_path!().split_once("::").unwrap().1;
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", &format!("{name}::project_git_pr_commands_use_the_linked_worktree_when_an_extra_repo_is_selected"), "--nocapture"])
                .env(TRACE, dir.path().join("calls")).env("HISYOCODE_GH", gh).output().unwrap();
            assert!(output.status.success() && dir.path().join("calls").is_file(),
                "{}{}", String::from_utf8_lossy(&output.stdout), String::from_utf8_lossy(&output.stderr));
            return;
        };

        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        let worktree = dir.path().join("worktree");
        let extra = dir.path().join("extra");
        std::fs::create_dir(&main).unwrap();
        std::fs::create_dir(&extra).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").current_dir(&main).args(args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        };
        git(&["init", "-q"]);
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-qm", "init", "--allow-empty"]);
        git(&["worktree", "add", "-b", "thread", worktree.to_str().unwrap()]);
        let mut session = super::super::tests::session("pr-worktree", "PR", hisyocode_core::session::TurnStatus::Completed);
        session.cwd = Some(worktree.clone());
        let key = super::super::ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.term_base = Some(dir.path().to_owned());
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            folder: main.display().to_string(), additional_folders: vec![extra.display().to_string()],
            ..Default::default()
        });
        root.workspaces.threads.insert(key.clone(), 1);
        root.select_key(&key);
        let primary = root.primary_project_target().unwrap();
        assert_eq!(primary.cwd(), main);
        root.select_project_repo(&primary, &primary.with_cwd(&extra).unwrap());
        assert_eq!(root.project_target().unwrap().cwd(), extra);

        root.palette.query = "A test PR".into();
        root.dispatch("pr.create").unwrap();
        root.dispatch("pr.status").unwrap();
        root.palette.query = "merge".into();
        for action in ["pr.merge", "pr.merge.confirm", "pr.stack"] {
            root.dispatch(action).unwrap();
        }
        let worktree = std::fs::canonicalize(worktree).unwrap();
        let expected = ["create", "view", "view", "merge", "list"].map(|action| format!("{action} {}", worktree.display()));
        assert_eq!(std::fs::read_to_string(trace).unwrap().lines().collect::<Vec<_>>(), expected);
    }

    #[cfg(unix)]
    #[test]
    fn project_terminal_repo_switch_starts_registered_tabs_in_the_new_repo() {
        use hisyocode_core::project_actions;
        let base = tempfile::tempdir().unwrap();
        let main = base.path().join("main");
        let extra = base.path().join("extra");
        std::fs::create_dir(&main).unwrap();
        std::fs::create_dir(&extra).unwrap();
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(base.path().to_owned());
        root.new_thread.open = true;
        root.new_thread.workspace = Some(1);
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            name: "workspace".into(), folder: main.display().to_string(),
            additional_folders: vec![extra.display().to_string()], ..Default::default()
        });
        let action = project_actions::add(&extra, "登録コマンド", "sh",
            vec!["-c".into(), "printf ready > .terminal-action".into()]).unwrap();
        project_actions::set_when(&extra, &action.id, Some("terminal")).unwrap();
        let project = RootView::local_project(&extra, Location::Native).unwrap();
        project_actions::set_permission(base.path(), &project, true).unwrap();

        root.toggle_project_terminal().unwrap();
        root.cycle_project_repo().unwrap();
        assert_eq!(root.terminal_project().unwrap(), project);
        root.wait_for_terminal_test(|_| std::fs::read_to_string(extra.join(".terminal-action")).is_ok_and(|text| text == "ready"));
        assert!(root.project_terminal_open());
        assert!(!main.join(".terminal-action").exists());
    }

    #[test]
    fn remote_project_targets_keep_host_paths_and_separate_terminal_tabs() {
        let mut root = RootView::with_sessions(Vec::new());
        for id in ["first", "second"] {
            root.remotes.push(crate::remote::RemotePanel::new(hisyocode_core::links::Remote {
                id: id.into(), name: id.into(), origin: "http://127.0.0.1:1".into(), token: String::new(),
                routes: Vec::new(),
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

        root.open_settings();
        root.settings.select_page(crate::settings::Page::Providers);
        root.start_login_worker(|| {
            Ok((ProjectTerminal::from_output(b"new output"), Some(Started::Login {
                key: "login:replacement".into(),
                title: "Replacement".into(),
                note: None,
            })))
        }).unwrap();
        root.wait_for_terminal_test(|root| {
            root.login_terminals.get("login:replacement").is_some_and(|terminal| {
                terminal.grid.rows.first().is_some_and(|row| row.iter().take(10).map(|cell| cell.text).collect::<String>() == "new output")
            })
        });
        release.send(()).unwrap();
        loop {
            let message = root.terminal_workers.events.recv_timeout(Duration::from_secs(5)).unwrap();
            let old_failure = message.target == Target::Login(old) && matches!(message.event, Event::StartFailed(_));
            assert_eq!(root.apply_terminal_update(message, |_| panic!("stale clipboard")), TerminalUpdate::None);
            if old_failure {
                break;
            }
        }
        assert!(root.last_error.is_none());
        assert_eq!(root.active_login_terminal.as_deref(), Some("login:replacement"));
    }

    #[test]
    fn provider_logout_start_failed_records_row_error_without_overwriting_shared_error() {
        use std::sync::mpsc;
        use std::time::Duration;

        let mut root = RootView::new();
        root.last_error = Some("existing error".into());
        let (entered, started) = mpsc::channel();
        let (release, unblock) = mpsc::channel();
        root.start_login_worker(move || {
            entered.send(()).unwrap();
            unblock.recv_timeout(Duration::from_secs(5)).unwrap();
            Err("logout start failed".into())
        }).unwrap();
        let id = root.pending_login.as_ref().unwrap().terminal.id;
        root.settings.provider_logout_terminals.insert(id, (
            hisyocode_core::provider_login::ProviderLogin::OpenCode,
            hisyocode_core::agent::location::Location::Native,
        ));
        started.recv_timeout(Duration::from_secs(5)).unwrap();
        release.send(()).unwrap();
        let message = root.terminal_workers.events.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(matches!(message.event, Event::StartFailed(_)));
        assert_eq!(root.apply_terminal_update(message, |_| {}), TerminalUpdate::Root);
        assert_eq!(root.last_error.as_deref(), Some("existing error"));
        assert_eq!(root.settings.provider_logout_errors.get("update:opencode:native").map(String::as_str), Some("logout start failed"));
    }

    #[test]
    fn palette_login_opens_providers_and_detects_the_url() {
        let mut root = RootView::new();
        root.focus = Focus::Palette;
        root.palette.open = true;
        root.palette.argument = crate::palette::argument_prompt("provider.login");
        root.palette.query = "claude".into();
        let url = "https://example.test/oauth?state=abc";
        root.start_login_worker(move || {
            let shell = MemoryShell { incoming: format!("Open {url}\r\n").into_bytes(), ..Default::default() };
            Ok((ProjectTerminal::new(Box::new(shell)), Some(Started::Login {
                key: "login:claude:native".into(),
                title: "Claude".into(),
                note: None,
            })))
        }).unwrap();
        root.pending_login.as_mut().unwrap().palette_query = Some("claude".into());

        root.wait_for_terminal_test(|root| {
            root.active_login_terminal_ref().is_some_and(|terminal| terminal.detected_url.as_deref() == Some(url))
        });
        assert!(!root.palette.open);
        assert!(root.settings.open);
        assert_eq!(root.settings.page(), crate::settings::Page::Providers);
        assert_eq!(root.focus, Focus::LoginTerminal);

        root.settings.select_page(crate::settings::Page::General);
        root.remember_settings_page();
        assert_eq!(root.focus, Focus::Settings);

        root.settings.select_page(crate::settings::Page::Providers);
        root.focus = Focus::LoginTerminal;
        root.settings.return_focus = Focus::LoginTerminal;
        root.close_settings();
        assert_eq!(root.focus, Focus::Composer);
        assert!(!root.settings.open);
    }

    #[gpui::test]
    fn login_pane_copies_the_url_and_disappears_when_settings_close(cx: &mut gpui::TestAppContext) {
        let url = "https://example.test/oauth?state=abc";
        let (view, cx) = cx.add_window_view(|_, _| RootView::new());
        view.update(cx, |root, cx| {
            root.open_settings();
            root.settings.select_page(crate::settings::Page::Providers);
            root.attach_update_terminal("update:test".into(), ProjectTerminal::from_output(url.as_bytes()), "Test".into()).unwrap();
            root.show_update_terminal("update:test");
            root.wait_for_terminal_test(|root| {
                root.active_login_terminal_ref().is_some_and(|terminal| terminal.detected_url.as_deref() == Some(url))
            });
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let copy = cx.debug_bounds("login-terminal-copy-url").unwrap().center();
        cx.simulate_click(copy, Modifiers::default());
        cx.update(|_, cx| assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(url)));
        view.update(cx, |root, cx| {
            assert!(root.active_login_terminal_ref().unwrap().copied_url_at.is_some());
            root.close_settings();
            cx.write_to_clipboard(gpui::ClipboardItem::new_string("unchanged".into()));
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_click(copy, Modifiers::default());
        cx.update(|_, cx| assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("unchanged")));
    }

    #[test]
    fn successful_login_exit_closes_only_its_terminal() {
        let mut root = RootView::new();
        for key in ["login:first", "login:second", "login:hidden"] {
            let key = key.to_string();
            let started_key = key.clone();
            root.start_login_worker(move || {
                Ok((ProjectTerminal::from_output(b""), Some(Started::Login {
                    key: started_key,
                    title: String::new(),
                    note: None,
                })))
            }).unwrap();
            root.wait_for_terminal_test(|root| root.login_terminals.contains_key(&key));
        }

        let first_id = root.login_terminals["login:first"].id;
        let hidden_id = root.login_terminals["login:hidden"].id;
        root.active_login_terminal = Some("login:first".into());
        root.focus = Focus::LoginTerminal;
        assert_eq!(root.apply_terminal_update(Message { target: Target::Login(first_id), event: Event::Exited(1) }, drop), TerminalUpdate::None);
        assert!(root.login_terminals.contains_key("login:first"));
        assert_eq!(root.active_login_terminal.as_deref(), Some("login:first"));

        assert_eq!(root.apply_terminal_update(Message { target: Target::Login(first_id), event: Event::Exited(0) }, drop), TerminalUpdate::Root);
        assert!(!root.login_terminals.contains_key("login:first"));
        assert_eq!(root.active_login_terminal, None);
        assert_eq!(root.focus, Focus::Composer);

        root.active_login_terminal = Some("login:second".into());
        root.focus = Focus::LoginTerminal;
        assert_eq!(root.apply_terminal_update(Message { target: Target::Login(hidden_id), event: Event::Exited(0) }, drop), TerminalUpdate::Root);
        assert!(!root.login_terminals.contains_key("login:first"));
        assert!(root.login_terminals.contains_key("login:second"));
        assert!(!root.login_terminals.contains_key("login:hidden"));
        assert_eq!(root.active_login_terminal.as_deref(), Some("login:second"));
        assert_eq!(root.focus, Focus::LoginTerminal);
    }

    #[test]
    fn git_login_start_closes_usage_page_and_focuses_terminal() {
        let mut root = RootView::with_sessions(Vec::new());
        let id = root.terminal_workers.id();
        let target = Target::Panel(None, id);
        let worker = root.terminal_workers.start(target.clone(), || {
            Ok((ProjectTerminal::new(Box::new(MemoryShell::default())), None))
        }).unwrap();
        root.project_terminals.independent.push(id, worker, "starting".into(), None);
        root.usage_page.open = true;
        root.focus = Focus::Palette;

        assert_eq!(root.apply_terminal_update(Message {
            target,
            event: Event::Started(Started::GitLogin("gh auth login".into())),
        }, drop), TerminalUpdate::Root);
        assert!(!root.usage_page.open);
        assert_eq!(root.focus, Focus::Terminal);
    }

    #[test]
    fn fullscreen_shows_the_independent_terminal_from_hidden_and_open_drawers() {
        let mut root = RootView::with_sessions(Vec::new());
        assert!(root.project_target().is_err());
        let id = root.terminal_workers.id();
        let worker = root.terminal_workers.start(Target::Panel(None, id), || {
            Ok((ProjectTerminal::new(Box::new(MemoryShell::default())), None))
        }).unwrap();
        root.project_terminals.independent.push(id, worker, "shell".into(), None);
        root.project_terminals.independent_drawer = true;

        assert_eq!(root.visible_project_terminal().unwrap().1.id, id);
        root.toggle_project_terminal().unwrap();
        assert!(root.visible_project_terminal().is_none());
        assert!(root.project_terminals.independent.closed_at.is_some());

        root.toggle_fullscreen_terminal(false).unwrap();
        let (panel, tab) = root.visible_project_terminal().unwrap();
        assert_eq!(tab.id, id);
        assert!(panel.closed_at.is_none());

        root.leave_fullscreen_terminal();
        assert_eq!(root.visible_project_terminal().unwrap().1.id, id);
        root.toggle_fullscreen_terminal(true).unwrap();
        assert!(root.fullscreen_terminal());
        assert_eq!(root.visible_project_terminal().unwrap().1.id, id);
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
        assert_eq!(root.apply_terminal_update(Message {
            target: frame.target.clone(),
            event: Event::Selection(Some("stale".into())),
        }, |_| panic!("stale clipboard")), TerminalUpdate::None);
        assert_eq!(root.apply_terminal_update(frame, drop), TerminalUpdate::None);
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
        assert_ne!(root.apply_terminal_update(message, drop), TerminalUpdate::None);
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
