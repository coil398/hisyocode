//! The file panel shares the project identity of the embedded terminal.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::prelude::*;
use gpui::{
    anchored, div, px, rgb, uniform_list, AnyElement, ClickEvent, ClipboardItem, Context, Corner,
    CursorStyle, MouseButton, MouseDownEvent, MouseMoveEvent, Pixels, ScrollStrategy,
    UniformListScrollHandle, Window,
};
use hisyocode_core::project_files::{self, Entry, GitFiles, GitStatus, SearchIndex};
use hisyocode_core::watch::ProjectWatcher;
use serde::{Deserialize, Serialize};

use super::{input_field, Focus, InputField, RootView, Theme};

const REMOTE: &str = "つないだ PC のファイルは未対応";
const MIN_WIDTH: f32 = 172.;
const DEFAULT_WIDTH: f32 = 268.;

#[derive(Clone, Copy, Deserialize, Serialize)]
struct Preferences {
    #[serde(skip)]
    open: bool,
    width: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    diff_width: Option<f32>,
}

impl Default for Preferences {
    fn default() -> Self {
        Self {
            open: false,
            width: DEFAULT_WIDTH,
            diff_width: None,
        }
    }
}

#[derive(Default)]
pub(super) struct ProjectFiles {
    preferences: BTreeMap<String, Preferences>,
    remote: Preferences,
    active: Option<Tree>,
    revision: u64,
    drag: Option<(Option<String>, Pixels, f32, bool)>,
    pub(super) opened_project: Option<String>,
}

type Listings = BTreeMap<PathBuf, Result<Vec<Entry>, String>>;

struct Tree {
    key: String,
    root: Result<PathBuf, String>,
    id: u64,
    expanded: BTreeSet<PathBuf>,
    listings: Listings,
    git: GitFiles,
    watcher: Option<ProjectWatcher>,
    watch_initialized: bool,
    query: String,
    index: Option<SearchIndex>,
    rows: Rc<Vec<Entry>>,
    selected: Option<PathBuf>,
    menu: Option<PathBuf>,
    scroll: UniformListScrollHandle,
    busy: bool,
    refresh: bool,
    sync_watches: bool,
}

impl Tree {
    fn new(key: String, root: Result<PathBuf, String>, id: u64) -> Self {
        Self {
            key,
            root,
            id,
            expanded: BTreeSet::from([PathBuf::new()]),
            listings: BTreeMap::new(),
            git: GitFiles::default(),
            watcher: None,
            watch_initialized: false,
            query: String::new(),
            index: None,
            rows: Rc::default(),
            selected: None,
            menu: None,
            scroll: UniformListScrollHandle::new(),
            busy: false,
            refresh: true,
            sync_watches: true,
        }
    }

    fn filtering(&self) -> bool {
        !self.query.trim().is_empty()
    }

    fn update_rows(&mut self) {
        let rows = if self.filtering() {
            let listed = self
                .listings
                .values()
                .filter_map(|result| result.as_ref().ok())
                .flatten()
                .filter(|entry| !entry.directory)
                .map(|entry| &entry.path);
            let indexed = self.index.iter().flat_map(|index| &index.files);
            project_files::ranked_paths(listed.chain(indexed), &self.query)
                .into_iter()
                .map(|path| Entry {
                    path,
                    directory: false,
                })
                .collect()
        } else {
            let mut rows = Vec::new();
            append_rows(Path::new(""), &self.listings, &mut rows);
            rows
        };
        if self
            .selected
            .as_ref()
            .is_none_or(|path| !rows.iter().any(|row| &row.path == path))
        {
            self.selected = rows.first().map(|entry| entry.path.clone());
        }
        self.rows = Rc::new(rows);
    }

    fn select(&mut self, index: usize) {
        if let Some(entry) = self.rows.get(index) {
            self.selected = Some(entry.path.clone());
            self.scroll.scroll_to_item(index, ScrollStrategy::Center);
        }
    }

    fn expand(&mut self, path: PathBuf) {
        self.sync_watches |= self.expanded.insert(path);
    }

    fn collapse(&mut self, path: &Path) {
        self.expanded.retain(|entry| !entry.starts_with(path));
        self.listings.retain(|entry, _| !entry.starts_with(path));
        self.sync_watches = true;
        self.update_rows();
    }
}

fn append_rows(parent: &Path, listings: &Listings, rows: &mut Vec<Entry>) {
    if let Some(Ok(children)) = listings.get(parent) {
        for child in children {
            rows.push(child.clone());
            if child.directory {
                append_rows(&child.path, listings, rows);
            }
        }
    }
}

impl ProjectFiles {
    pub(super) fn load(home: &Path) -> Self {
        let preferences = std::fs::read(home.join(".hisyocode/project-files.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            preferences,
            ..Self::default()
        }
    }

    fn save(&self, home: &Path) -> Result<(), String> {
        let dir = home.join(".hisyocode");
        let bytes = serde_json::to_vec(&self.preferences).map_err(|err| err.to_string())?;
        std::fs::create_dir_all(&dir).map_err(|err| err.to_string())?;
        let tmp = dir.join(format!(".project-files-{}.tmp", std::process::id()));
        std::fs::write(&tmp, bytes).map_err(|err| err.to_string())?;
        std::fs::rename(tmp, dir.join("project-files.json")).map_err(|err| err.to_string())
    }
}

fn max_width(chat_width: f32) -> f32 {
    (chat_width - 320.).max(MIN_WIDTH)
}

fn clamp_diff_width(width: f32, available: f32) -> f32 {
    width.clamp(248., max_width(available).max(248.))
}

impl RootView {
    fn file_panel_preferences(&self) -> Option<(Option<String>, Preferences)> {
        if self.terminal_remote() {
            return self
                .project_files
                .remote
                .open
                .then_some((None, self.project_files.remote));
        }
        let key = self.terminal_project().ok()?.key();
        let prefs = *self.project_files.preferences.get(&key)?;
        prefs.open.then_some((Some(key), prefs))
    }

    pub(super) fn file_panel_width(&self, chat_width: f32) -> f32 {
        self.file_panel_preferences().map_or(0., |(_, prefs)| {
            prefs.width.clamp(MIN_WIDTH, max_width(chat_width))
        })
    }

    fn save_project_files(&self) -> Result<(), String> {
        if let Some(home) = self.term_base.as_ref() {
            self.project_files.save(home)?;
        }
        Ok(())
    }

    pub(super) fn toggle_project_files(&mut self) -> Result<(), String> {
        let remote = self.terminal_remote();
        let diff_was_open = self.close_diff();
        let prefs = if remote {
            &mut self.project_files.remote
        } else {
            self.project_files
                .preferences
                .entry(self.terminal_project()?.key())
                .or_default()
        };
        prefs.open = diff_was_open || !prefs.open;
        if !prefs.open || remote {
            self.focus_composer();
        } else {
            self.composer_menu = None;
            self.focus = Focus::Files;
        }
        Ok(())
    }

    pub(super) fn sync_project_files(&mut self, cx: &mut Context<Self>) {
        let project = self.terminal_project().ok();
        let key = project.as_ref().map(|project| project.key());
        if self
            .project_files
            .opened_project
            .as_ref()
            .is_some_and(|opened| Some(opened) != key.as_ref())
        {
            self.close_file_view();
        }
        let open_project = project.zip(key).filter(|(_, key)| {
            self.project_files
                .preferences
                .get(key)
                .is_some_and(|prefs| prefs.open)
        });
        let Some((project, key)) = open_project else {
            self.project_files.active = None;
            if matches!(self.focus, Focus::Files | Focus::FileFilter) {
                self.focus_composer();
            }
            return;
        };

        let changed = self
            .project_files
            .active
            .as_ref()
            .is_none_or(|tree| tree.key != key);
        if changed {
            self.project_files.revision += 1;
            let root = project_files::filesystem_root(&project);
            self.project_files.active = Some(Tree::new(key, root, self.project_files.revision));
            if self.focus == Focus::FileFilter {
                self.focus = Focus::Files;
            }
        }
        let tree = self.project_files.active.as_mut().expect("open file panel");
        let Ok(root) = tree.root.clone() else { return };
        if tree.busy {
            return;
        }
        let refresh = tree.refresh;
        let needed: Vec<_> = tree
            .expanded
            .iter()
            .filter(|path| refresh || !tree.listings.contains_key(*path))
            .cloned()
            .collect();
        let search = tree.filtering() && (refresh || tree.index.is_none());
        if needed.is_empty() && !search && !refresh && !tree.sync_watches {
            return;
        }
        let refresh_git = refresh || search || !needed.is_empty();
        tree.busy = true;
        tree.refresh = false;
        tree.sync_watches = false;
        let id = tree.id;
        let mut watcher = tree.watcher.take();
        let init_watcher = !std::mem::replace(&mut tree.watch_initialized, true);
        let expanded: HashSet<_> = tree.expanded.iter().map(|path| root.join(path)).collect();
        let mut watched = expanded.clone();
        let git_dir = tree.git.directory.clone();
        watched.extend(git_dir.clone());
        if let Some(index) = &tree.index {
            watched.extend(index.directories.iter().map(|path| root.join(path)));
        }
        cx.spawn(async move |this, cx| {
            let (listings, git, index, watcher) = cx
                .background_executor()
                .spawn(async move {
                    let started = std::time::Instant::now();
                    if init_watcher {
                        watcher = match ProjectWatcher::new() {
                            Ok(watcher) => Some(watcher),
                            Err(err) => {
                                hisyocode_core::dlog::err(
                                    "project_files.watcher",
                                    &err.to_string(),
                                );
                                None
                            }
                        };
                    }
                    if let Some(watcher) = &mut watcher {
                        watcher.sync(watched.clone());
                    }
                    let listings: Listings = needed
                        .into_iter()
                        .map(|directory| {
                            let rows = project_files::list(&root, &directory).map_err(|err| {
                                hisyocode_core::dlog::err(
                                    "project_files.list",
                                    &format!("{}: {err}", root.join(&directory).display()),
                                );
                                "フォルダが読めない".to_string()
                            });
                            (directory, rows)
                        })
                        .collect();
                    let git = refresh_git.then(|| project_files::git_files(&project));
                    let index = search.then(|| project_files::index(&root));
                    if let Some(watcher) = &mut watcher {
                        let current_git_dir = git
                            .as_ref()
                            .map_or(git_dir.as_ref(), |git| git.directory.as_ref());
                        if let Some(index) = &index {
                            watched = expanded.clone();
                            watched.extend(index.directories.iter().map(|path| root.join(path)));
                        } else if let Some(previous) = &git_dir {
                            if !expanded.contains(previous) {
                                watched.remove(previous);
                            }
                        }
                        watched.extend(current_git_dir.cloned());
                        watcher.sync(watched);
                    }
                    hisyocode_core::dlog::kv(
                        "project_files.read",
                        &[
                            ("root", &root.to_string_lossy()),
                            ("folders", &listings.len().to_string()),
                            (
                                "entries",
                                &listings
                                    .values()
                                    .filter_map(|rows| rows.as_ref().ok())
                                    .map(Vec::len)
                                    .sum::<usize>()
                                    .to_string(),
                            ),
                            ("git", &refresh_git.to_string()),
                            ("search", &search.to_string()),
                            (
                                "search_files",
                                &index
                                    .as_ref()
                                    .map_or(0, |index| index.files.len())
                                    .to_string(),
                            ),
                            (
                                "capped",
                                &index.as_ref().is_some_and(|index| index.capped).to_string(),
                            ),
                            ("ms", &started.elapsed().as_millis().to_string()),
                        ],
                    );
                    (listings, git, index, watcher)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                let Some(tree) = root
                    .project_files
                    .active
                    .as_mut()
                    .filter(|tree| tree.id == id)
                else {
                    return;
                };
                tree.busy = false;
                tree.watcher = watcher;
                if let Some(git) = git {
                    tree.git = git;
                }
                if tree.filtering() {
                    if let Some(index) = index {
                        tree.index = Some(index);
                    }
                } else if index.is_some() {
                    tree.sync_watches = true;
                }
                for (path, rows) in listings {
                    if tree.expanded.contains(&path) {
                        tree.listings.insert(path, rows);
                    }
                }
                let missing = tree
                    .expanded
                    .iter()
                    .filter(|path| {
                        path.parent()
                            .and_then(|parent| tree.listings.get(parent))
                            .is_some_and(|rows| {
                                rows.as_ref().is_ok_and(|rows| {
                                    !rows
                                        .iter()
                                        .any(|entry| entry.directory && &entry.path == *path)
                                })
                            })
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                for path in missing {
                    tree.collapse(&path);
                }
                tree.update_rows();
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn poll_project_files(&mut self) -> bool {
        let Some(tree) = &mut self.project_files.active else {
            return false;
        };
        if tree
            .watcher
            .as_ref()
            .is_some_and(ProjectWatcher::take_changes)
        {
            tree.refresh = true;
            return true;
        }
        false
    }

    pub(super) fn project_file_query(&self) -> &str {
        self.project_files
            .active
            .as_ref()
            .map_or("", |tree| tree.query.as_str())
    }

    pub(super) fn set_project_file_query(&mut self, value: String) {
        if let Some(tree) = &mut self.project_files.active {
            tree.query = value;
            if !tree.filtering() && tree.index.take().is_some() {
                tree.sync_watches = true;
            }
            tree.selected = None;
            tree.menu = None;
            tree.update_rows();
            tree.select(0);
        }
    }

    pub(super) fn project_files_key(&mut self, stroke: &str) -> Option<Result<(), String>> {
        if self.palette.open
            || self.settings.open
            || self.pending_confirm.is_some()
            || !matches!(self.focus, Focus::Files | Focus::FileFilter)
        {
            return None;
        }
        if stroke == "escape" {
            if let Some(tree) = &mut self.project_files.active {
                tree.menu = None;
            }
            self.focus_composer();
            return Some(Ok(()));
        }
        if self.focus == Focus::FileFilter && stroke == "backspace" {
            let mut query = self.project_file_query().to_owned();
            query.pop();
            self.set_project_file_query(query);
            return Some(Ok(()));
        }
        if self.focus == Focus::FileFilter && !matches!(stroke, "up" | "down" | "enter") {
            return None;
        }
        if !matches!(stroke, "up" | "down" | "left" | "right" | "enter") {
            return None;
        }
        let from_filter = self.focus == Focus::FileFilter;
        self.focus = Focus::Files;
        let Some(tree) = &mut self.project_files.active else {
            return Some(Ok(()));
        };
        tree.menu = None;
        let index = tree
            .rows
            .iter()
            .position(|row| Some(&row.path) == tree.selected.as_ref())
            .unwrap_or(0);
        let Some(entry) = tree.rows.get(index).cloned() else {
            return Some(Ok(()));
        };
        match stroke {
            "up" | "down" if from_filter => tree.select(index),
            "up" => tree.select(index.saturating_sub(1)),
            "down" => tree.select((index + 1).min(tree.rows.len() - 1)),
            "left" if entry.directory && tree.expanded.contains(&entry.path) => {
                tree.collapse(&entry.path)
            }
            "left" if !tree.filtering() => {
                if let Some(parent) = tree
                    .rows
                    .iter()
                    .position(|row| Some(row.path.as_path()) == entry.path.parent())
                {
                    tree.select(parent);
                }
            }
            "right" if entry.directory => {
                if !tree.expanded.contains(&entry.path) {
                    tree.expand(entry.path);
                } else if tree
                    .rows
                    .get(index + 1)
                    .is_some_and(|row| row.path.starts_with(&entry.path))
                {
                    tree.select(index + 1);
                }
            }
            "enter" => return Some(self.activate_project_file(entry)),
            _ => {}
        }
        Some(Ok(()))
    }

    fn activate_project_file(&mut self, entry: Entry) -> Result<(), String> {
        let Some(tree) = &mut self.project_files.active else {
            return Ok(());
        };
        tree.selected = Some(entry.path.clone());
        tree.menu = None;
        self.focus = Focus::Files;
        if entry.directory {
            if tree.expanded.contains(&entry.path) {
                tree.collapse(&entry.path);
            } else {
                tree.expand(entry.path);
            }
        } else {
            let path = tree.root.as_ref().map_err(Clone::clone)?.join(&entry.path);
            let key = tree.key.clone();
            self.load_file_view(&path)?;
            self.project_files.opened_project = Some(key);
        }
        Ok(())
    }

    fn show_file_menu(&mut self, path: PathBuf) {
        if let Some(tree) = &mut self.project_files.active {
            tree.menu = (tree.menu.as_ref() != Some(&path)).then(|| path.clone());
            tree.selected = Some(path);
            self.focus = Focus::Files;
        }
    }

    fn insert_project_file(&mut self, path: &Path) {
        // The composer inserts file paths as text, like its existing file chip.
        self.insert_chip(&project_files::relative_label(path));
    }

    pub(super) fn render_files_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let label = format!("ファイル  {}", crate::keys::plus_shift("E"));
        super::toolbar_button("project-files-toggle", "ファイル", &label, theme)
            .when(self.file_panel_preferences().is_some(), |button| {
                button.text_color(rgb(theme.accent))
            })
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                let _ = this.dispatch("files.toggle");
                this.ensure_focus(cx).focus(window);
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn saved_diff_width(&self, key: &str, available: f32) -> f32 {
        let width = self.project_files.preferences.get(key).and_then(|prefs| prefs.diff_width)
            .unwrap_or_else(|| (available * 0.47).min(600.));
        clamp_diff_width(width, available)
    }

    pub(super) fn begin_diff_drag(&mut self, position: Pixels, width: f32) {
        if let Ok(project) = self.terminal_project() {
            self.project_files.drag = Some((Some(project.key()), position, width, true));
        }
    }

    pub(super) fn drag_project_files(&mut self, event: &MouseMoveEvent, window: &Window) -> bool {
        let Some((key, start, width, diff)) = &self.project_files.drag else {
            return false;
        };
        if !event.dragging() {
            self.finish_project_files_drag();
            return false;
        }
        let sidebar = if self.sidebar.collapsed {
            48.
        } else {
            self.fill.sidebar.width as f32
        };
        let available = f32::from(window.viewport_size().width) - sidebar;
        let next = width + f32::from(*start - event.position.x);
        if let Some(key) = key {
            let prefs = self.project_files.preferences.entry(key.clone()).or_default();
            if *diff {
                prefs.diff_width = Some(clamp_diff_width(next, available));
            } else {
                prefs.width = next.clamp(MIN_WIDTH, max_width(available));
            }
        } else {
            let next = next.clamp(MIN_WIDTH, max_width(available));
            self.project_files.remote.width = next;
        }
        true
    }

    pub(super) fn finish_project_files_drag(&mut self) {
        if self
            .project_files
            .drag
            .take()
            .is_some_and(|(key, _, _, _)| key.is_some())
        {
            if let Err(err) = self.save_project_files() {
                self.last_error = Some(err);
            }
        }
    }

    pub(super) fn render_project_files(&self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let Some((key, _)) = self.file_panel_preferences() else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let mut contents = div().flex().flex_col().flex_1().min_w_0().min_h_0();
        if key.is_none() {
            contents = contents.child(div().p_3().text_color(rgb(theme.fg[1])).child(REMOTE));
        } else if let Some(tree) = &self.project_files.active {
            let rows = tree.rows.clone();
            let id = tree.id;
            let message = tree
                .root
                .as_ref()
                .err()
                .map(String::as_str)
                .or_else(|| {
                    tree.listings
                        .get(Path::new(""))
                        .and_then(|result| result.as_ref().err().map(String::as_str))
                })
                .or_else(|| {
                    tree.selected
                        .as_ref()
                        .and_then(|path| tree.listings.get(path))
                        .and_then(|result| result.as_ref().err().map(String::as_str))
                })
                .or_else(|| {
                    if rows.is_empty() {
                        Some(if tree.busy {
                            "読み込み中…"
                        } else if tree.filtering() {
                            "ファイルが見つからない"
                        } else {
                            "ファイルがない"
                        })
                    } else {
                        None
                    }
                });
            contents = contents
                .child(
                    div()
                        .id("project-files-filter")
                        .m_2()
                        .px_2()
                        .h(px(30.))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .rounded(crate::theme::R_SM)
                        .border_1()
                        .cursor_text()
                        .border_color(rgb(if self.focus == Focus::FileFilter {
                            theme.ring
                        } else {
                            theme.line
                        }))
                        .bg(rgb(theme.bg[1]))
                        .child(
                            input_field(
                                &self.text_input,
                                InputField::FileFilter,
                                &tree.query,
                                "ファイルを絞り込む",
                                cx,
                            )
                            .w_full(),
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.focus = Focus::FileFilter;
                            if let Some(tree) = &mut this.project_files.active {
                                tree.menu = None;
                            }
                            this.ensure_focus(cx).focus(window);
                            cx.notify();
                        })),
                )
                .when_some(message, |contents, message| {
                    contents.child(
                        div()
                            .px_3()
                            .py_2()
                            .text_color(rgb(theme.fg[2]))
                            .child(message.to_owned()),
                    )
                })
                .child(
                    uniform_list(
                        ("project-file-rows", id),
                        rows.len(),
                        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                            range
                                .filter_map(|index| {
                                    rows.get(index)
                                        .map(|entry| this.render_project_file_row(index, entry, cx))
                                })
                                .collect()
                        }),
                    )
                    .track_scroll(tree.scroll.clone())
                    .flex_1()
                    .w_full()
                    .min_h_0(),
                )
                .when(
                    tree.filtering() && tree.index.as_ref().is_some_and(|index| index.capped),
                    |contents| {
                        contents.child(
                            div()
                                .px_3()
                                .py_1()
                                .text_color(rgb(theme.fg[2]))
                                .child("探索の上限は2万件"),
                        )
                    },
                );
        }
        div()
            .id("project-files")
            .flex()
            .flex_row()
            .h_full()
            .w(px(width))
            .flex_shrink_0()
            .bg(rgb(theme.card))
            .child(
                div()
                    .id("project-files-resize")
                    .w(px(5.))
                    .h_full()
                    .flex_shrink_0()
                    .border_l_1()
                    .border_color(rgb(theme.line_strong))
                    .cursor(CursorStyle::ResizeLeftRight)
                    .hover(|bar| bar.bg(rgb(theme.accent)))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, _, _| {
                            this.project_files.drag = Some((key.clone(), event.position.x, width, false));
                        }),
                    ),
            )
            .child(contents)
            .into_any_element()
    }

    fn render_project_file_row(
        &self,
        index: usize,
        entry: &Entry,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let tree = self.project_files.active.as_ref().expect("file panel rows");
        let path = entry.path.clone();
        let selected = tree.selected.as_ref() == Some(&path);
        let filtering = tree.filtering();
        let label = if filtering {
            project_files::relative_label(&path)
        } else {
            entry.name().into_owned()
        };
        let depth = if filtering {
            0
        } else {
            path.components().count().saturating_sub(1)
        };
        let arrow = if entry.directory {
            if tree.expanded.contains(&path) {
                "▾"
            } else {
                "▸"
            }
        } else {
            ""
        };
        let status = match tree.git.statuses.get(&path) {
            Some(GitStatus::Modified) => Some(("M", theme.warn)),
            Some(GitStatus::Added) => Some(("A", theme.success)),
            Some(GitStatus::Untracked) => Some(("?", theme.info)),
            None => None,
        };
        let entry = entry.clone();
        div()
            .id(("project-file", index))
            .relative()
            .flex()
            .items_center()
            .gap_1()
            .w_full()
            .h(px(26.))
            .pl(px(5. + depth.min(12) as f32 * 14.))
            .pr_2()
            .cursor_pointer()
            .when(selected && self.focus == Focus::Files, |row| {
                row.bg(rgb(theme.bg[2]))
            })
            .hover(|row| row.bg(rgb(theme.bg[2])))
            .child(
                div()
                    .w(px(12.))
                    .flex_shrink_0()
                    .text_color(rgb(theme.fg[2]))
                    .child(arrow),
            )
            .child(
                crate::theme::single_line(label)
                    .flex_1()
                    .min_w_0()
                    .text_color(rgb(status.map_or(theme.fg[0], |(_, color)| color))),
            )
            .when_some(status, |row, (marker, color)| {
                row.child(div().flex_shrink_0().text_color(rgb(color)).child(marker))
            })
            .child(
                div()
                    .id("project-file-menu")
                    .flex_shrink_0()
                    .px_1()
                    .text_color(rgb(theme.fg[2]))
                    .hover(|item| item.text_color(rgb(theme.fg[0])))
                    .child("…")
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            this.show_file_menu(path.clone());
                            this.ensure_focus(cx).focus(window);
                            cx.notify();
                        }
                    })),
            )
            .when(tree.menu.as_ref() == Some(&path), |row| {
                row.child(
                    div()
                        .absolute()
                        .right_2()
                        .top(px(24.))
                        .child(self.render_project_file_menu(&path, cx)),
                )
            })
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, window, cx| {
                    this.show_file_menu(path.clone());
                    this.ensure_focus(cx).focus(window);
                    cx.stop_propagation();
                    cx.notify();
                }),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                this.last_error = this.activate_project_file(entry.clone()).err();
                this.ensure_focus(cx).focus(window);
                cx.notify();
            }))
    }

    fn render_project_file_menu(&self, path: &Path, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let rel = project_files::relative_label(path);
        let mark = self.active_cwd().is_some_and(|cwd| {
            !hisyocode_core::file_seen::list(&hisyocode_core::sys::home_dir(), &cwd.display().to_string()).contains(&rel)
        });
        let directory = self.project_files.active.as_ref().is_some_and(|tree| {
            tree.rows.iter().any(|row| row.path == path && row.directory)
        });
        gpui::deferred(
            anchored()
                .anchor(Corner::TopRight)
                .snap_to_window_with_margin(px(4.))
                .child(
                    div()
                        .occlude()
                        .w(px(168.))
                        .p_1()
                        .bg(rgb(theme.card))
                        .border_1()
                        .border_color(rgb(theme.line_strong))
                        .rounded(crate::theme::R_SM)
                        .when(!directory, |menu| menu.child(
                            super::toolbar_button("project-file-seen", if mark { "既読にする" } else { "既読を外す" }, "ファイルの既読", theme)
                                .justify_start().on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    let command = if mark { "file.markSeen" } else { "file.unmarkSeen" };
                                    root.last_error = root.command_with_value(command, &rel).err();
                                    if let Some(tree) = &mut root.project_files.active {
                                        tree.menu = None;
                                    }
                                    cx.notify();
                                }))))
                        .children(
                            ["パスをコピー", "相対パスをコピー", "入力欄に追加"]
                                .into_iter()
                                .enumerate()
                                .map(|(index, label)| {
                                    let path = path.to_owned();
                                    div()
                                        .id(("project-file-action", index))
                                        .px_2()
                                        .py_1()
                                        .cursor_pointer()
                                        .hover(|row| row.bg(rgb(theme.bg[2])))
                                        .child(label)
                                        .on_click(cx.listener(
                                            move |this, _: &ClickEvent, _, cx| {
                                                cx.stop_propagation();
                                                if let Some(tree) = &mut this.project_files.active {
                                                    tree.menu = None;
                                                    let copied = match index {
                                                        0 => tree.root.as_ref().ok().map(|root| {
                                                            root.join(&path).display().to_string()
                                                        }),
                                                        1 => Some(project_files::relative_label(
                                                            &path,
                                                        )),
                                                        _ => {
                                                            this.insert_project_file(&path);
                                                            None
                                                        }
                                                    };
                                                    if let Some(copied) = copied {
                                                        cx.write_to_clipboard(
                                                            ClipboardItem::new_string(copied),
                                                        );
                                                    }
                                                }
                                                cx.notify();
                                            },
                                        ))
                                }),
                        ),
                ),
        )
        .with_priority(2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_file_open_is_ignored_and_panel_widths_survive_restart() {
        let home = super::super::tests::temp_home("right-panel-prefs");
        let path = home.join(".hisyocode/project-files.json");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, r#"{"project":{"open":true,"width":321.0}}"#).unwrap();

        let mut files = ProjectFiles::load(&home);
        let prefs = files.preferences.get_mut("project").unwrap();
        assert!(!prefs.open);
        assert_eq!(prefs.width, 321.);
        prefs.open = true;
        prefs.diff_width = Some(380.);
        files.save(&home).unwrap();

        let saved: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved, serde_json::json!({"project": {"width": 321.0, "diff_width": 380.0}}));
        let mut root = RootView::with_sessions(Vec::new());
        root.project_files = ProjectFiles::load(&home);
        assert!(!root.project_files.preferences["project"].open);
        assert_eq!(root.saved_diff_width("project", 1000.), 380.);
        assert_eq!(root.project_files.preferences["project"].width, 321.);
        std::fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn inserts_relative_file_path_into_existing_composer_draft() {
        let mut root = RootView::with_sessions(Vec::new());
        root.composer.set_draft("確認して");
        root.focus = Focus::Files;
        root.insert_project_file(&PathBuf::from("src").join("space name.rs"));
        assert_eq!(root.composer.draft, "確認して src/space name.rs");
        assert_eq!(root.focus, Focus::Composer);
    }
}
