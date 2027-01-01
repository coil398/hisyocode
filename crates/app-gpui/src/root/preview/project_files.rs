//! The file panel shares the project identity of the embedded terminal.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use gpui::prelude::*;
use gpui::{
    div, px, rgb, uniform_list, AnyElement, ClickEvent, ClipboardItem, Context, Corner,
    MouseButton, MouseMoveEvent, Pixels, ScrollStrategy,
    UniformListScrollHandle, Window,
};
use hisyocode_core::project::project_files::{self, ContentHit, Entry, GitFiles, GitStatus, SearchIndex};
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::watch::ProjectWatcher;

use crate::latest::Latest;
use crate::remote::RemoteThread;
use super::{input_field, right_panel::PanelTab, Focus, InputField, RootView, Theme};
use crate::{theme, ui::{self, ButtonVariant, Icon}};

pub(in crate::root) const MIN_WIDTH: f32 = crate::theme::RIGHT_PANEL_W_MIN_PX;

#[derive(Default)]
pub(in crate::root) struct ProjectFiles {
    active: Option<Tree>,
    revision: u64,
    drag: Option<(Pixels, f32)>,
}

type Listings = BTreeMap<PathBuf, Latest<Vec<Entry>>>;

#[derive(PartialEq, Eq)]
enum FileProject {
    Local(ProjectDirectory),
    Remote(RemoteThread),
}

struct Tree {
    project: FileProject,
    root: Result<Option<PathBuf>, String>,
    id: u64,
    expanded: BTreeSet<PathBuf>,
    listings: Arc<Listings>,
    git: GitFiles,
    watcher: Option<ProjectWatcher>,
    watch_initialized: bool,
    query: String,
    search_mode: FileSearchMode,
    content_hits: Arc<Vec<ContentHit>>,
    content_capped: bool,
    content_files_capped: bool,
    selected_hit: Option<usize>,
    index: Latest<Arc<SearchIndex>>,
    rows: Arc<Vec<Entry>>,
    rank_generation: u64,
    rank_dirty: bool,
    rank_job: Option<gpui::Task<()>>,
    selected: Option<PathBuf>,
    menu: Option<PathBuf>,
    scroll: UniformListScrollHandle,
    busy: bool,
    refresh: bool,
    sync_watches: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum FileSearchMode {
    #[default]
    Names,
    Content,
}

impl Tree {
    fn new(project: FileProject, id: u64) -> Self {
        let root = match &project {
            FileProject::Local(project) => project_files::filesystem_root(project).map(Some),
            FileProject::Remote(_) => Ok(None),
        };
        Self {
            project,
            root,
            id,
            expanded: BTreeSet::from([PathBuf::new()]),
            listings: Arc::default(),
            git: GitFiles::default(),
            watcher: None,
            watch_initialized: false,
            query: String::new(),
            search_mode: FileSearchMode::default(),
            content_hits: Arc::default(),
            content_capped: false,
            content_files_capped: false,
            selected_hit: None,
            index: Latest::default(),
            rows: Arc::default(),
            rank_generation: 0,
            rank_dirty: false,
            rank_job: None,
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

    fn content_searching(&self) -> bool {
        self.search_mode == FileSearchMode::Content && matches!(self.project, FileProject::Local(_))
    }

    fn update_rows(&mut self) {
        self.rank_generation += 1;
        self.rank_job = None;
        self.content_hits = Arc::default();
        self.content_capped = false;
        self.content_files_capped = false;
        self.selected_hit = None;
        self.rank_dirty = self.filtering();
        if self.rank_dirty {
            self.rows = Arc::default();
        } else {
            let mut rows = Vec::new();
            append_rows(Path::new(""), &self.listings, &mut rows);
            self.apply_rows(rows);
        }
    }

    /// 今の結果を出したまま、同じ言葉で探し直す。
    fn refresh_search(&mut self) {
        self.rank_generation += 1;
        self.rank_job = None;
        self.rank_dirty = self.filtering();
    }

    fn apply_content_search(&mut self, result: project_files::ContentSearch) {
        let previous = self.selected_hit.and_then(|index| self.content_hits.get(index)).map(|hit| (hit.path.clone(), hit.line));
        self.content_hits = Arc::new(result.hits);
        self.content_capped = result.hits_capped;
        self.content_files_capped = result.files_capped;
        self.selected_hit = previous.and_then(|(path, line)| self.content_hits.iter().position(|hit| hit.path == path && hit.line == line))
            .or_else(|| (!self.content_hits.is_empty()).then_some(0));
    }

    fn apply_rows(&mut self, rows: Vec<Entry>) {
        if self
            .selected
            .as_ref()
            .is_none_or(|path| !rows.iter().any(|row| &row.path == path))
        {
            self.selected = rows.first().map(|entry| entry.path.clone());
        }
        self.rows = Arc::new(rows);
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
        Arc::make_mut(&mut self.listings).retain(|entry, _| !entry.starts_with(path));
        self.sync_watches = true;
    }
}

fn rank_rows(listings: &Listings, index: Option<&SearchIndex>, query: &str) -> Vec<Entry> {
    let _span = hisyocode_core::dlog::slow("project_files.rank");
    let listed = listings.values()
        .filter_map(|listing| listing.data.as_ref())
        .flatten()
        .filter(|entry| !entry.directory)
        .map(|entry| &entry.path);
    let indexed = index.into_iter().flat_map(|index| &index.files);
    project_files::ranked_paths(listed.chain(indexed), query)
        .into_iter()
        .map(|path| Entry { path, directory: false })
        .collect()
}

fn append_rows(parent: &Path, listings: &Listings, rows: &mut Vec<Entry>) {
    if let Some(children) = listings.get(parent).and_then(|listing| listing.data.as_ref()) {
        for child in children {
            rows.push(child.clone());
            if child.directory {
                append_rows(&child.path, listings, rows);
            }
        }
    }
}

/// 描画のたびにファイルシステムを引かないよう、結果を数秒だけ覚える。
fn root_exists_cached(root: &std::path::Path) -> bool {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(std::path::PathBuf, Instant, bool)>> = Mutex::new(None);
    let mut cache = CACHE.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((path, at, exists)) = cache.as_ref() {
        if path == root && at.elapsed() < Duration::from_secs(3) {
            return *exists;
        }
    }
    let exists = root.exists();
    *cache = Some((root.to_path_buf(), Instant::now(), exists));
    exists
}

fn max_width(chat_width: f32) -> f32 {
    (chat_width - 320.).max(MIN_WIDTH)
}

impl RootView {
    fn file_project(&self) -> Option<FileProject> {
        if self.terminal_remote() && !self.new_thread.open {
            self.panel_remote_thread().map(FileProject::Remote)
        } else {
            self.terminal_project().ok().map(FileProject::Local)
        }
    }

    /// 作業フォルダがなく、フォルダを使うタブが開けないときの理由。
    pub(in crate::root) fn folder_unavailable(&self) -> Option<String> {
        if self.terminal_remote() {
            return None;
        }
        match self.terminal_project() {
            Err(error) if error == "フォルダを選んでください" => Some("作業フォルダがありません".into()),
            Err(error) => Some(error),
            Ok(project) => project_files::filesystem_root(&project)
                .is_ok_and(|root| !root_exists_cached(&root))
                .then(|| "作業フォルダが見つかりません".into()),
        }
    }

    pub(in crate::root) fn panel_tab(&self) -> Option<PanelTab> {
        let prefs = &self.fill.prefs.right_panel;
        if !prefs.open {
            return None;
        }
        if matches!(prefs.tab, PanelTab::Worker | PanelTab::Swarm) && !self.is_agy_panel_session() {
            return Some(PanelTab::Files);
        }
        Some(prefs.tab)
    }

    pub(in crate::root) fn right_panel_width(&self, chat_width: f32) -> f32 {
        self.right_panel_full_width(chat_width) * self.right_panel_fraction()
    }

    pub(in crate::root) fn right_panel_full_width(&self, chat_width: f32) -> f32 {
        (self.fill.prefs.right_panel.width as f32).clamp(MIN_WIDTH, max_width(chat_width))
    }

    pub(in crate::root) fn save_right_panel(&mut self) {
        if self.state_writer.is_some() {
            if let Err(error) = self.save_ui_preferences() {
                self.last_error = Some(error);
            }
        }
    }

    pub(in crate::root) fn show_panel_tab_without_focus(&mut self, tab: PanelTab) {
        if self.panel_tab() != Some(tab) {
            self.fill.prefs.right_panel.open = true;
            self.fill.prefs.right_panel.tab = tab;
            self.save_right_panel();
        }
    }

    pub(in crate::root) fn show_panel_tab(&mut self, tab: PanelTab) {
        self.show_panel_tab_without_focus(tab);
        if self.focus == Focus::PlanEditor && tab != PanelTab::Plan {
            self.focus_composer();
        } else if tab == PanelTab::Files && self.file_project().is_some() {
            self.composer_menu = None;
            self.focus = Focus::Files;
        } else {
            self.focus_composer();
        }
    }

    pub(in crate::root) fn toggle_right_panel(&mut self) {
        if self.fill.prefs.right_panel.open {
            if self.panel_tab() == Some(PanelTab::Hermes) || self.displaying_hermes() {
                self.hermes.panel_dismissed = true;
            }
            self.fill.prefs.right_panel.open = false;
            self.save_right_panel();
            if matches!(
                self.focus,
                Focus::Files
                    | Focus::FileFilter
                    | Focus::PlanEditor
                    | Focus::BrowserAddress
                    | Focus::PreviewField(_)
                    | Focus::DeviceText
                    | Focus::IssueSearch
                    | Focus::GithubDraft
                    | Focus::HermesPanel
            ) {
                self.focus_composer();
            }
        } else {
            self.hermes.panel_dismissed = false;
            let tab = if self.displaying_hermes() {
                PanelTab::Hermes
            } else {
                self.fill.prefs.right_panel.tab
            };
            self.show_panel_tab(tab);
        }
    }

    pub(in crate::root) fn toggle_panel_tab(&mut self, tab: PanelTab) -> Result<(), String> {
        if self.panel_tab() == Some(tab) {
            self.toggle_right_panel();
        } else {
            self.show_panel_tab(tab);
        }
        Ok(())
    }

    pub(in crate::root) fn sync_project_files(&mut self, cx: &mut Context<Self>) {
        let project = (self.panel_tab() == Some(PanelTab::Files)).then(|| self.file_project()).flatten();
        let Some(project) = project else {
            self.project_files.active = None;
            if matches!(self.focus, Focus::Files | Focus::FileFilter) {
                self.focus_composer();
            }
            return;
        };

        let remote = match &project {
            FileProject::Remote(source) => self.panel_remote_agent(source).map(|agent| (agent, source.thread.clone())),
            FileProject::Local(_) => None,
        };
        let changed = self
            .project_files
            .active
            .as_ref()
            .is_none_or(|tree| tree.project != project);
        if changed {
            self.project_files.revision += 1;
            self.project_files.active = Some(Tree::new(project, self.project_files.revision));
            if self.focus == Focus::FileFilter {
                self.focus = Focus::Files;
            }
        }
        self.sync_project_file_rank(cx);
        let show_hidden = self.fill.prefs.show_hidden_files;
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
        let search = !tree.content_searching() && tree.filtering() && (refresh || tree.index.unread());
        if needed.is_empty() && !search && !refresh && !tree.sync_watches {
            return;
        }
        let refresh_git = refresh || search || !needed.is_empty();
        tree.busy = true;
        tree.refresh = false;
        tree.sync_watches = false;
        let id = tree.id;
        let local = match &tree.project {
            FileProject::Local(project) => Some(project.clone()),
            FileProject::Remote(_) => None,
        };
        let mut watcher = tree.watcher.take();
        let init_watcher = !std::mem::replace(&mut tree.watch_initialized, true);
        let expanded: HashSet<_> = root.iter().flat_map(|root| tree.expanded.iter().map(|path| root.join(path))).collect();
        let mut watched = expanded.clone();
        let git_dir = tree.git.directory.clone();
        watched.extend(git_dir.clone());
        if let (Some(index), Some(root)) = (&tree.index.data, &root) {
            watched.extend(index.directories.iter().map(|path| root.join(path)));
        }
        cx.spawn(async move |this, cx| {
            let (remote_root, listings, git, index, watcher) = cx
                .background_executor()
                .spawn(async move {
                    let started = std::time::Instant::now();
                    let Some(project) = local else {
                        let paths: Vec<_> = needed.iter().map(|path| project_files::relative_label(path)).collect();
                        let result = remote.ok_or_else(|| "つないだ PC が見つかりません".to_owned())
                            .and_then(|(agent, thread)| agent.project_files(&thread, &paths, search, show_hidden));
                        return match result {
                            Ok(listing) => {
                                let listings = needed.into_iter().zip(listing.listings).map(|(path, rows)| {
                                    (path, rows.map(|rows| rows.into_iter().map(|row| Entry {
                                        path: PathBuf::from(row.path), directory: row.directory,
                                    }).collect()), false)
                                }).collect();
                                let index = listing.index.map(|index| Ok(Arc::new(SearchIndex {
                                    files: index.files.into_iter().map(PathBuf::from).collect(),
                                    capped: index.capped,
                                    ..SearchIndex::default()
                                })));
                                (Some(PathBuf::from(listing.root)), listings, None, index, None)
                            }
                            Err(error) => {
                                let index = search.then(|| Err(error.clone()));
                                let listings = needed.into_iter().map(|path| (path, Err(error.clone()), false)).collect();
                                (None, listings, None, index, None)
                            }
                        };
                    };
                    let root = root.expect("local project root");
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
                    let listings: Vec<_> = needed
                        .into_iter()
                        .map(|directory| {
                            let rows = project_files::list(&root, &directory, show_hidden);
                            let gone = rows.as_ref().is_err_and(|err| err.kind() == std::io::ErrorKind::NotFound);
                            let rows = rows.map_err(|err| {
                                hisyocode_core::dlog::err(
                                    "project_files.list",
                                    &format!("{}: {err}", root.join(&directory).display()),
                                );
                                match (err.kind(), directory.as_os_str().is_empty()) {
                                    (std::io::ErrorKind::NotFound, true) => {
                                        "作業フォルダが見つかりません。別のフォルダで新規スレッドを開いてください"
                                    }
                                    (std::io::ErrorKind::NotFound, false) => "フォルダが見つかりません",
                                    (std::io::ErrorKind::PermissionDenied, _) => "フォルダを読む権限がありません",
                                    _ => "フォルダを読み込めませんでした",
                                }.to_string()
                            });
                            (directory, rows, gone)
                        })
                        .collect();
                    let git = refresh_git.then(|| project_files::git_files(&project));
                    let index = search.then(|| Arc::new(project_files::index(&root, show_hidden)));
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
                                    .iter()
                                    .filter_map(|(_, rows, _)| rows.as_ref().ok())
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
                    (None, listings, git, index.map(Ok), watcher)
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
                let mut changed = false;
                if let Some(path) = remote_root.map(|path| Ok(Some(path))).filter(|path| *path != tree.root) {
                    tree.root = path;
                    changed = true;
                }
                if let Some(git) = git.filter(|git| *git != tree.git) {
                    tree.git = git;
                    changed = true;
                }
                let mut files_changed = false;
                if tree.filtering() {
                    if let Some(index) = index {
                        files_changed |= tree.index.accept(index);
                    }
                } else if index.is_some() {
                    tree.sync_watches = true;
                }
                for (path, rows, gone) in listings {
                    if tree.expanded.contains(&path) {
                        let listing = Arc::make_mut(&mut tree.listings).entry(path).or_default();
                        if gone {
                            listing.data = None;
                        }
                        files_changed |= listing.accept(rows);
                    }
                }
                let missing = tree
                    .expanded
                    .iter()
                    .filter(|path| {
                        path.parent()
                            .and_then(|parent| tree.listings.get(parent)?.data.as_ref())
                            .is_some_and(|rows| !rows.iter().any(|entry| entry.directory && &entry.path == *path))
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                for path in missing {
                    tree.collapse(&path);
                    files_changed = true;
                }
                if tree.filtering() {
                    // 中身の検索は、一覧が同じでもファイルの書き換えで結果が変わる。
                    if files_changed || tree.content_searching() {
                        tree.refresh_search();
                    }
                } else if files_changed {
                    tree.update_rows();
                }
                // 読んでいる間に開いたフォルダなど、残りの読み取りは画面の更新から始まる。
                let more = tree.refresh || tree.sync_watches
                    || tree.expanded.iter().any(|path| !tree.listings.contains_key(path));
                if changed || files_changed || more {
                    root.notify_right_panel(cx);
                }
                root.sync_project_file_rank(cx);
            });
        })
        .detach();
    }

    fn sync_project_file_rank(&mut self, cx: &mut Context<Self>) {
        let Some(tree) = &mut self.project_files.active else { return };
        if !std::mem::take(&mut tree.rank_dirty) {
            return;
        }
        let (id, generation) = (tree.id, tree.rank_generation);
        if tree.content_searching() {
            let Some(root_path) = tree.root.as_ref().ok().and_then(Option::as_ref).cloned() else {
                tree.content_hits = Arc::default();
                tree.content_capped = false;
                tree.content_files_capped = false;
                tree.rank_job = None;
                return;
            };
            let query = tree.query.clone();
            let show_excluded = self.fill.prefs.show_hidden_files;
            tree.rank_job = Some(cx.spawn(async move |root, cx| {
                let worker = cx.background_executor().clone();
                worker.timer(Duration::from_millis(80)).await;
                let result = worker.spawn(async move {
                    project_files::search_content(&root_path, &query, show_excluded)
                }).await;
                let _ = root.update(cx, |root, cx| {
                    if !root.current_project_file_rows(id, generation) {
                        return;
                    }
                    let tree = root.project_files.active.as_mut().expect("current project file rows");
                    tree.apply_content_search(result);
                    tree.rank_job = None;
                    root.notify_right_panel(cx);
                });
            }));
            return;
        }
        let (listings, index, query) = (tree.listings.clone(), tree.index.clone(), tree.query.clone());
        tree.rank_job = Some(cx.spawn(async move |root, cx| {
            let worker = cx.background_executor().clone();
            worker.timer(Duration::from_millis(40)).await;
            let rows = worker.spawn(async move {
                rank_rows(&listings, index.data.as_deref(), &query)
            }).await;
            let _ = root.update(cx, |root, cx| {
                if !root.current_project_file_rows(id, generation) {
                    return;
                }
                let tree = root.project_files.active.as_mut().expect("current project file rows");
                let first = tree.selected.is_none();
                tree.apply_rows(rows);
                tree.rank_job = None;
                if first {
                    tree.select(0);
                }
                root.notify_right_panel(cx);
            });
        }));
    }

    pub(in crate::root) fn poll_project_files(&mut self) -> bool {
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

    pub(in crate::root) fn project_file_query(&self) -> &str {
        self.project_files
            .active
            .as_ref()
            .map_or("", |tree| tree.query.as_str())
    }

    pub(in crate::root) fn set_project_file_query(&mut self, value: String) {
        if let Some(tree) = &mut self.project_files.active {
            tree.query = value;
            if !tree.filtering() && !std::mem::take(&mut tree.index).unread() {
                tree.sync_watches = true;
            }
            tree.selected = None;
            tree.menu = None;
            tree.update_rows();
            tree.select(0);
        }
    }

    pub(in crate::root) fn focus_file_filter(&mut self) {
        self.focus = Focus::FileFilter;
        if let Some(tree) = &mut self.project_files.active {
            tree.menu = None;
        }
    }

    pub(in crate::root) fn project_files_key(&mut self, stroke: &str) -> Option<Result<(), String>> {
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
            self.show_conversation();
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
        let Some(tree) = &self.project_files.active else {
            return Some(Ok(()));
        };
        if self.file_project().as_ref() != Some(&tree.project)
            || self.panel_tab() != Some(PanelTab::Files)
        {
            return Some(Ok(()));
        }
        let tree = self.project_files.active.as_mut().expect("current project file panel");
        tree.menu = None;
        if tree.content_searching() && tree.filtering() {
            let count = tree.content_hits.len();
            match stroke {
                "up" => {
                    if count > 0 {
                        let selected = tree.selected_hit.unwrap_or(0).saturating_sub(1);
                        tree.selected_hit = Some(selected);
                        tree.scroll.scroll_to_item(selected, ScrollStrategy::Center);
                    }
                    return Some(Ok(()));
                }
                "down" => {
                    if count > 0 {
                        let selected = tree.selected_hit.unwrap_or(0).saturating_add(1).min(count - 1);
                        tree.selected_hit = Some(selected);
                        tree.scroll.scroll_to_item(selected, ScrollStrategy::Center);
                    }
                    return Some(Ok(()));
                }
                "enter" => {
                    let hit = tree.selected_hit.and_then(|index| tree.content_hits.get(index)).cloned();
                    return Some(hit.map_or(Ok(()), |hit| self.open_project_file_hit(&hit.path, hit.line)));
                }
                _ => return Some(Ok(())),
            }
        }
        let index = tree
            .rows
            .iter()
            .position(|row| Some(&row.path) == tree.selected.as_ref())
            .unwrap_or(0);
        let Some(entry) = tree.rows.get(index).cloned() else {
            return Some(Ok(()));
        };
        self.focus = Focus::Files;
        match stroke {
            "up" | "down" if from_filter => tree.select(index),
            "up" => tree.select(index.saturating_sub(1)),
            "down" => tree.select((index + 1).min(tree.rows.len() - 1)),
            "left" if entry.directory && tree.expanded.contains(&entry.path) => {
                tree.collapse(&entry.path);
                tree.update_rows();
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

    fn current_project_file_rows(&self, id: u64, generation: u64) -> bool {
        self.panel_tab() == Some(PanelTab::Files)
            && self.project_files.active.as_ref().is_some_and(|tree| {
                tree.id == id && tree.rank_generation == generation
                    && self.file_project().as_ref() == Some(&tree.project)
            })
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
                tree.update_rows();
            } else {
                tree.expand(entry.path);
            }
        } else {
            match &tree.project {
                FileProject::Remote(source) => {
                    let source = source.clone();
                    self.load_remote_file(source, &project_files::relative_label(&entry.path), None)?;
                }
                FileProject::Local(_) => {
                    let path = tree.root.as_ref().map_err(Clone::clone)?.as_ref().expect("local root").join(&entry.path);
                    self.load_file_view(&path)?;
                }
            }
        }
        Ok(())
    }

    fn open_project_file_hit(&mut self, path: &Path, line: usize) -> Result<(), String> {
        let tree = self.project_files.active.as_ref().ok_or("ファイル一覧がありません")?;
        let root = tree.root.as_ref().map_err(Clone::clone)?.as_ref().ok_or("作業フォルダがありません")?;
        let full_path = root.join(path);
        self.load_file_view_at(&full_path, Some(line))
    }

    fn insert_project_file_hit(&mut self, hit: &ContentHit, cx: &mut Context<Self>) {
        let reference = format!("{}:{}", project_files::relative_label(&hit.path), hit.line);
        if self.displaying_web_plugin() {
            if let Some(id) = self.plugins.selected.clone() {
                self.insert_link_to_web_plugin(&id, &reference, None, cx);
            }
        } else {
            self.insert_chip(&reference);
        }
    }

    /// Redraw after a file-tree operation. While popped out the tree lives in the pop-out's
    /// left column and the main-window layout is unchanged, so only that region redraws
    /// (queued file opens are started here instead of by the main-window render).
    fn notify_files_panel(&mut self, cx: &mut Context<Self>) {
        if self.popout_open() {
            self.sync_file_preview(cx);
            self.notify_right_panel(cx);
        } else {
            cx.notify();
        }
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

    pub(in crate::root) fn begin_right_panel_drag(&mut self, position: Pixels, width: f32) {
        self.right_panel.overflow_open = false;
        self.project_files.drag = Some((position, width));
    }

    pub(in crate::root) fn drag_project_files(&mut self, event: &MouseMoveEvent, window: &Window) -> bool {
        let Some((start, width)) = self.project_files.drag else {
            return false;
        };
        if !event.dragging() {
            self.finish_project_files_drag();
            return false;
        }
        let viewport = f32::from(window.viewport_size().width.max(crate::theme::WIDE_W));
        let available = viewport - self.sidebar_width(viewport);
        let next = width + f32::from(start - event.position.x);
        self.fill.prefs.right_panel.width = next.clamp(MIN_WIDTH, max_width(available)).round() as u32;
        true
    }

    pub(in crate::root) fn finish_project_files_drag(&mut self) {
        if self.project_files.drag.take().is_some() {
            self.save_right_panel();
        }
    }

    fn set_project_file_search_mode(&mut self, mode: FileSearchMode, cx: &mut Context<Self>) {
        if let Some(tree) = &mut self.project_files.active {
            if tree.search_mode != mode {
                tree.search_mode = mode;
                tree.update_rows();
            }
        }
        self.sync_project_file_rank(cx);
        self.notify_files_panel(cx);
    }

    pub(in crate::root) fn render_project_files(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let mut contents = div().flex().flex_col().flex_1().min_w_0().min_h_0()
            .children((!self.terminal_remote()).then(|| self.render_repo_switch("files-repo-switch", cx)).flatten()
                .map(|switch| div().px(theme::SP_3).pt(theme::SP_2).child(switch)));
        if let Some(tree) = &self.project_files.active {
            let rows = tree.rows.clone();
            let id = tree.id;
            let generation = tree.rank_generation;
            let local = matches!(tree.project, FileProject::Local(_));
            let content_mode = tree.search_mode == FileSearchMode::Content;
            let showing_hits = tree.content_searching() && tree.filtering();
            let shown_hidden = self.fill.prefs.show_hidden_files;
            let error = tree
                .root
                .as_ref()
                .err()
                .map(String::as_str)
                .or_else(|| {
                    tree.listings
                        .get(Path::new(""))
                        .and_then(|listing| listing.error.as_deref())
                })
                .or_else(|| tree.index.error.as_deref())
                .or_else(|| {
                    tree.selected
                        .as_ref()
                        .and_then(|path| tree.listings.get(path))
                        .and_then(|listing| listing.error.as_deref())
                });
            let message = (error.is_none() && !showing_hits && rows.is_empty()
                && (tree.busy || tree.rank_dirty || tree.rank_job.is_some())).then_some("読み込み中…");
            contents = contents
                .child(
                    ui::input_shell("project-files-filter", self.focus == Focus::FileFilter, false, theme)
                        .debug_selector(|| "project-files-filter".into())
                        .mx(theme::SP_3).my(theme::SP_2).px(theme::SP_2)
                        .h(theme::CONTROL_H).flex_shrink_0().flex().items_center()
                        .child(ui::icon(Icon::Search, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                        .gap(theme::SP_1_5)
                        .child(
                            input_field(
                                &self.text_input,
                                InputField::FileFilter,
                                &tree.query,
                                if content_mode { "ファイルの中身を検索" } else { "ファイルを絞り込む" },
                                cx,
                            )
                            .flex_1().min_w_0(),
                        )
                        .child(
                            ui::icon_button(
                                "project-files-hidden",
                                if shown_hidden { Icon::Eye } else { Icon::EyeOff },
                                if shown_hidden { "隠しファイルを隠す" } else { "隠しファイルを表示" },
                                ButtonVariant::Ghost, shown_hidden, true, theme,
                            )
                            .debug_selector(|| "project-files-hidden".into())
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.fill.prefs.show_hidden_files = !this.fill.prefs.show_hidden_files;
                                if let Some(tree) = &mut this.project_files.active {
                                    tree.refresh = true;
                                    tree.update_rows();
                                }
                                this.sync_project_file_rank(cx);
                                this.save_right_panel();
                                this.notify_files_panel(cx);
                            })),
                        )
                        .when(!tree.query.is_empty(), |field| field.child(
                            crate::ui::icon_close_button("project-files-filter-clear", "検索をクリア", theme)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.set_project_file_query(String::new());
                                    this.focus_file_filter();
                                    this.ensure_focus_for_window(window, cx).focus(window);
                                    this.notify_files_panel(cx);
                                })),
                        ))
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.focus_file_filter();
                            this.ensure_focus_for_window(window, cx).focus(window);
                            cx.notify();
                        })),
                )
                .when(local, |contents| {
                    let modes = ui::segment_control("project-files-search-mode", theme);
                    contents.child(div().px(theme::SP_3).pb(theme::SP_2).flex_shrink_0().child(
                        modes.row([
                            modes.item("project-files-mode-names", "名前", !content_mode, true)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.set_project_file_search_mode(FileSearchMode::Names, cx);
                                })),
                            modes.item("project-files-mode-content", "中身", content_mode, true)
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    this.set_project_file_search_mode(FileSearchMode::Content, cx);
                                })),
                        ]),
                    ))
                })
                .when_some(error, |contents, error| {
                    contents.child(div().px(theme::SP_3).pb(theme::SP_2).child(
                        ui::error_banner_shell(theme).id("project-files-error").debug_selector(|| "project-files-error".into())
                            .child(div().flex_1().min_w_0().child(error.to_owned()))))
                })
                .when_some(message, |contents, message| {
                    contents.child(ui::empty_message(Some(message.into()), theme))
                })
                .when(showing_hits && tree.content_hits.is_empty() && (tree.rank_dirty || tree.rank_job.is_some()), |contents| {
                    contents.child(ui::empty_message(Some("検索中…".into()), theme))
                })
                .when(showing_hits && !tree.rank_dirty && tree.rank_job.is_none() && tree.content_hits.is_empty(), |contents| {
                    contents.child(ui::empty_message(Some("一致する行はありません".into()), theme))
                })
                .when(showing_hits && !tree.content_hits.is_empty(), |contents| {
                    let hits = tree.content_hits.clone();
                    contents.child(uniform_list(
                        ("project-file-hits", id),
                        hits.len(),
                        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                            if !this.project_files.active.as_ref().is_some_and(|tree| tree.id == id && tree.rank_generation == generation) {
                                return Vec::new();
                            }
                            range.filter_map(|index| hits.get(index).map(|hit| this.render_project_file_hit(index, hit, cx))).collect()
                        }),
                    ).track_scroll(tree.scroll.clone()).flex_1().w_full().min_h_0())
                })
                .when(showing_hits && tree.content_capped, |contents| {
                    contents.child(div().px(theme::SP_3).py(theme::SP_1).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("最初の 200 件を表示"))
                })
                .when(showing_hits && tree.content_files_capped, |contents| {
                    contents.child(div().px(theme::SP_3).py(theme::SP_1).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("探索の上限（2 万件）まで検索"))
                })
                .when(!showing_hits, |contents| contents.child(
                    uniform_list(
                        ("project-file-rows", id),
                        rows.len(),
                        cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                            if !this.project_files.active.as_ref().is_some_and(|tree| tree.id == id && tree.rank_generation == generation) {
                                return Vec::new();
                            }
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
                ))
                .when(
                    !tree.content_searching() && tree.filtering() && tree.index.data.as_ref().is_some_and(|index| index.capped),
                    |contents| {
                        contents.child(
                            div()
                                .px_3()
                                .py_1()
                                .text_color(rgb(theme.fg[2]))
                                .child("探索の上限は 2 万件"),
                        )
                    },
                );
        }
        else if let Some(reason) = self.folder_unavailable() {
            contents = contents.child(ui::empty_message(Some(reason.into()), theme));
        }
        div().id("project-files").flex().flex_col().flex_1().min_h_0().min_w_0()
            .child(contents).into_any_element()
    }

    fn render_project_file_row(
        &self,
        index: usize,
        entry: &Entry,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let tree = self.project_files.active.as_ref().expect("file panel rows");
        let (id, generation) = (tree.id, tree.rank_generation);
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
        let arrow = entry.directory.then(|| {
            crate::ui::animated_disclosure_icon(tree.expanded.contains(&path), px(14.), theme.fg[1])
        });
        let status = match tree.git.statuses.get(&path) {
            Some(GitStatus::Modified) => Some(("M", theme.warn)),
            Some(GitStatus::Added) => Some(("A", theme.success)),
            Some(GitStatus::Untracked) => Some(("?", theme.info)),
            None => None,
        };
        let entry = entry.clone();
        let menu_open = tree.menu.as_ref() == Some(&path);
        let group = gpui::SharedString::from(format!("project-file-{index}"));
        ui::button_shell(("project-file", index), ButtonVariant::Ghost, false, true, theme)
            .debug_selector(move || format!("project-file-{index}"))
            .group(group.clone())
            .relative()
            .justify_start()
            .gap(theme::SP_1_5)
            .w_full()
            .h(theme::CONTROL_H)
            .pl(theme::SP_3 + theme::SP_3 * depth.min(12) as f32)
            .pr(theme::SP_3)
            .when(selected, |row| row.bg(rgb(theme.bg[2])))
            .child(div().w(theme::SP_2 + theme::SP_1_5).flex_shrink_0().children(arrow))
            .child(ui::icon(if entry.directory { Icon::Folder } else { Icon::File },
                theme::SP_2 + theme::SP_1_5, theme.fg[1]))
            .child(
                theme::single_line(label)
                    .flex_1().min_w_0()
                    .font_weight(if selected { gpui::FontWeight::MEDIUM } else { gpui::FontWeight::NORMAL })
                    .text_color(rgb(theme.fg[0])),
            )
            .when_some(status, |row, (marker, color)| {
                row.child(div().flex_shrink_0().text_color(rgb(color)).child(marker))
            })
            .child(
                ui::icon_button("project-file-menu", Icon::Ellipsis, "ファイルの操作",
                    ButtonVariant::Ghost, menu_open, true, theme)
                    .debug_selector(move || format!("project-file-menu-{index}"))
                    .relative()
                    .when(!selected && !menu_open, |button| {
                        button.invisible().group_hover(group, |style| style.visible())
                    })
                    .on_click(cx.listener({
                        let path = path.clone();
                        move |this, _: &ClickEvent, window, cx| {
                            cx.stop_propagation();
                            if !this.current_project_file_rows(id, generation) {
                                return;
                            }
                            this.show_file_menu(path.clone());
                            this.ensure_focus_for_window(window, cx).focus(window);
                            this.notify_files_panel(cx);
                        }
                    }))
                    .when(menu_open, |button| button.child(ui::trigger_popover(
                        Corner::TopRight, self.render_project_file_menu(&path, cx), None,
                    ))),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _, window, cx| {
                    if !this.current_project_file_rows(id, generation) {
                        return;
                    }
                    this.show_file_menu(path.clone());
                    this.ensure_focus_for_window(window, cx).focus(window);
                    cx.stop_propagation();
                    this.notify_files_panel(cx);
                }),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                if !this.current_project_file_rows(id, generation) {
                    return;
                }
                this.last_error = this.activate_project_file(entry.clone()).err();
                this.ensure_focus_for_window(window, cx).focus(window);
                this.notify_files_panel(cx);
            }))
    }

    fn render_project_file_hit(
        &self,
        index: usize,
        hit: &ContentHit,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let tree = self.project_files.active.as_ref().expect("file panel hits");
        let (id, generation) = (tree.id, tree.rank_generation);
        let hit = hit.clone();
        let selected = tree.selected_hit == Some(index);
        let label = format!("{}:{}", project_files::relative_label(&hit.path), hit.line);
        ui::button_shell(("project-file-hit", index), ButtonVariant::Ghost, false, true, theme)
            .debug_selector(move || format!("project-file-hit-{index}"))
            .w_full().min_w_0().h(theme::text_units(46.)).px(theme::SP_3).py(theme::SP_1_5)
            .flex().items_center().gap(theme::SP_2)
            .when(selected, |row| row.bg(rgb(theme.bg[2])))
            .child(div().flex_1().min_w_0().flex().flex_col().gap(theme::SP_HALF)
                .child(theme::single_line(label).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])))
                .child(theme::single_line(hit.snippet.clone()).text_size(theme::TEXT_MICRO).text_color(rgb(theme.fg[2]))))
            .child(ui::icon_button(
                ("project-file-hit-insert", index),
                Icon::Plus,
                "入力欄に参照を追加",
                ButtonVariant::Ghost,
                false,
                true,
                theme,
            ).debug_selector(move || format!("project-file-hit-insert-{index}"))
                .on_click(cx.listener({
                    let insert_hit = hit.clone();
                    move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    if this.current_project_file_rows(id, generation) {
                        this.insert_project_file_hit(&insert_hit, cx);
                        cx.notify();
                    }
                }})))
            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                if !this.current_project_file_rows(id, generation) {
                    return;
                }
                this.last_error = this.open_project_file_hit(&hit.path, hit.line).err();
                this.ensure_focus_for_window(window, cx).focus(window);
                this.notify_files_panel(cx);
            }))
    }

    fn render_project_file_menu(&self, path: &Path, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let rel = project_files::relative_label(path);
        let mark = self.active_cwd().is_some_and(|cwd| {
            !hisyocode_core::text::file_seen::list(&hisyocode_core::sys::home_dir(), &cwd.display().to_string()).contains(&rel)
        });
        let directory = self.project_files.active.as_ref().is_some_and(|tree| {
            tree.rows.iter().any(|row| row.path == path && row.directory)
        });
        let html_path = (!directory
            && !self.displaying_web_plugin()
            && hisyocode_core::text::file_view::kind_for(path) == hisyocode_core::text::file_view::Kind::Html)
            .then(|| self.project_files.active.as_ref()?.root.as_ref().ok()?.as_ref().map(|root| root.join(path)))
            .flatten();
        ui::popover_surface(theme)
            .id("project-file-actions")
            .w(theme::MENU_W_MIN)
            .p(theme::SP_1)
            .flex().flex_col().overflow_y_scroll()
            .when_some(html_path, |menu, path| menu.children(
                [
                    ("project-html-browser", "ブラウザで開く", None),
                    ("project-html-source", "ソースを開く", Some(1)),
                ].into_iter().map(|(id, label, line)| {
                    let path = path.clone();
                    ui::menu_row(id, Some(Icon::File), label, false, true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            if let Some(tree) = &mut root.project_files.active {
                                tree.menu = None;
                            }
                            root.last_error = if line.is_some() {
                                root.load_file_view_at(&path, line)
                            } else {
                                root.load_file_view(&path)
                            }.err();
                            root.notify_files_panel(cx);
                        }))
                }),
            ))
            .when(!directory && !self.terminal_remote(), |menu| menu.child(
                ui::menu_row("project-file-seen", Some(if mark { Icon::Eye } else { Icon::EyeOff }),
                    if mark { "既読にする" } else { "既読を外す" }, false, true, theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        let command = if mark { "file.markSeen" } else { "file.unmarkSeen" };
                        root.last_error = root.command_with_value(command, &rel).err();
                        if let Some(tree) = &mut root.project_files.active {
                            tree.menu = None;
                        }
                        root.notify_files_panel(cx);
                    })),
            ))
            .children(
                ["パスをコピー", "相対パスをコピー", "入力欄に追加"]
                    .into_iter()
                    .enumerate()
                    .map(|(index, label)| {
                        let path = path.to_owned();
                        ui::menu_row(("project-file-action", index), None, label, false, true, theme)
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                if let Some(tree) = &mut this.project_files.active {
                                    tree.menu = None;
                                    let copied = match index {
                                        0 => tree.root.as_ref().ok().and_then(Option::as_ref).map(|root| {
                                            root.join(&path).display().to_string()
                                        }),
                                        1 => Some(project_files::relative_label(&path)),
                                        _ => {
                                            if this.displaying_web_plugin() {
                                                if let Some(id) = this.plugins.selected.clone() {
                                                    this.insert_link_to_web_plugin(
                                                        &id, &project_files::relative_label(&path), None, cx,
                                                    );
                                                }
                                            } else {
                                                this.insert_project_file(&path);
                                            }
                                            None
                                        }
                                    };
                                    if let Some(copied) = copied {
                                        cx.write_to_clipboard(ClipboardItem::new_string(copied));
                                    }
                                }
                                cx.notify();
                            }))
                    }),
            )
    }
}

#[cfg(test)]
mod tests;
