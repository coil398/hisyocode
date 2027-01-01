use std::collections::VecDeque;
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gpui::prelude::*;
use gpui::{
    canvas, div, img, list, px, rgb, uniform_list, AnyElement, AvailableSpace, ClickEvent, Context,
    HighlightStyle, ImageCacheProvider, ListAlignment, ListHorizontalSizingBehavior, ListOffset,
    ListState, MouseButton, ObjectFit, ScrollHandle, ScrollStrategy, SharedString,
    UniformListScrollHandle, Window,
};
use hisyocode_core::text::file_view::{self, Kind};
use hisyocode_core::threads::ThreadKey;

use crate::remote::RemoteThread;
use crate::theme;
use crate::ui;

use super::{RootView, SelectableText, TextRegion, Theme, toolbar_button};

mod document;
use document::{Document, DocumentState};
pub(in crate::root) use document::{FileDrafts, PreviewImage};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub(in crate::root) enum FileTabScope {
    Thread(ThreadKey),
    Draft { remote: Option<String>, distro: Option<String>, cwd: String },
    Plugin(String),
    Unselected,
}

impl FileTabScope {
    fn draft_key(&self) -> String {
        serde_json::to_string(self).expect("file tab scopes contain only strings")
    }
}

#[derive(Default)]
pub(in crate::root) struct FileTabs {
    files: Vec<FileTab>,
    active: Option<usize>,
    scroll: ScrollHandle,
    /// Latest highlight job generation in this scope; superseded background jobs skip parsing.
    highlight_latest: Arc<AtomicU64>,
}

impl FileTabs {
    #[cfg(test)]
    pub(in crate::root) fn len(&self) -> usize {
        self.files.len()
    }

    #[cfg(test)]
    pub(in crate::root) fn active_path_and_scroll(
        &self,
    ) -> Option<(PathBuf, UniformListScrollHandle)> {
        let tab = self.files.get(self.active?)?;
        Some((tab.file.path.clone(), tab.lines.code_scroll.clone()))
    }

    pub(in crate::root) fn remeasure_prose(&self, scale_change: f32) {
        for preview in &self.files {
            if let Some(prose) = &preview.lines.prose {
                crate::theme::remeasure_text_rows(prose, scale_change);
            }
        }
    }

    fn select(&mut self, active: Option<usize>) {
        self.active = active;
        if let Some(index) = active {
            self.scroll.scroll_to_item(index);
        }
    }

    fn close(&mut self, index: usize) {
        self.files.remove(index);
        self.select(match self.active {
            Some(active) if active == index => {
                self.files.len().checked_sub(1).map(|last| index.min(last))
            }
            Some(active) if active > index => Some(active - 1),
            active => active,
        });
    }
}

struct FileTab {
    preview: Rc<FilePreview>,
    state: DocumentState,
    highlights: Option<super::code_reader::HighlightedLines>,
    highlight_generation: u64,
}

impl std::ops::Deref for FileTab {
    type Target = FilePreview;

    fn deref(&self) -> &Self::Target { &self.preview }
}

struct FilePreview {
    remote: bool,
    editable: bool,
    document: Document,
    snapshot_label: Option<&'static str>,
    file: file_view::TextFile,
    text: Arc<str>,
    lines: PreviewLines,
}

struct PreviewLines {
    index: LineIndex,
    prose: Option<ListState>,
    code_scroll: UniformListScrollHandle,
    target: Option<usize>,
}

#[derive(Clone, Default)]
struct LineIndex {
    ranges: Arc<[Range<usize>]>,
    widest: usize,
    /// 行が入っているコードの囲みの番号。囲みの外なら `None`。
    fenced: Vec<Option<usize>>,
    fences: Vec<Fence>,
}

#[derive(Clone)]
struct Fence {
    lines: Range<usize>,
    widest: usize,
    width: usize,
}

impl LineIndex {
    fn new(text: &str, markdown: bool) -> Self {
        let mut index = Self::default();
        let mut ranges: Vec<Range<usize>> = Vec::new();
        let mut fence = None;
        let mut start = 0;
        let mut max_width = 0;
        for line in text.split('\n') {
            let marker = markdown.then(|| {
                let line = line.trim_start();
                let ch = line.chars().next().filter(|ch| matches!(ch, '`' | '~'))?;
                let count = line.chars().take_while(|c| *c == ch).count();
                (count >= 3).then(|| (ch, count, line[count..].trim().is_empty()))
            }).flatten();
            let line_index = ranges.len();
            if fence.is_none() && marker.is_some() {
                index.fences.push(Fence { lines: line_index..line_index, widest: line_index, width: 0 });
            }
            index.fenced.push((fence.is_some() || marker.is_some()).then(|| index.fences.len() - 1));
            match (fence, marker) {
                (None, Some((ch, count, _))) => fence = Some((ch, count)),
                (Some((open, min)), Some((ch, count, true))) if ch == open && count >= min => fence = None,
                _ => {}
            }
            let end = start + line.trim_end_matches('\r').len();
            let width = super::code_reader::store::display_width(line);
            if width > max_width {
                index.widest = line_index;
                max_width = width;
            }
            if let Some(fence) = index.fenced[line_index] {
                let fence = &mut index.fences[fence];
                fence.lines.end = line_index + 1;
                if width > fence.width {
                    (fence.widest, fence.width) = (line_index, width);
                }
            }
            ranges.push(start..end);
            start += line.len() + 1;
        }
        index.ranges = ranges.into();
        index
    }
}

#[derive(Default)]
pub(in crate::root) struct PreviewLoading {
    scope: Option<FileTabScope>,
    requests: VecDeque<PreviewRequest>,
    in_flight_palette: Option<u64>,
    in_flight_archive: bool,
    generation: u64,
    job: Option<gpui::Task<()>>,
}

struct PreviewRequest {
    source: PreviewSource,
    line: Option<usize>,
    palette: Option<u64>,
}

enum PreviewSource {
    Local { path: PathBuf, browser: bool },
    Remote(RemoteThread, String),
    Head(hisyocode_core::terminal::ProjectDirectory, PathBuf),
    Review {
        project: hisyocode_core::terminal::ProjectDirectory,
        scope: hisyocode_core::git::project_git::DiffScope,
        path: PathBuf,
        side: hisyocode_core::git::diff_review::FindingSide,
        snapshot_label: Option<&'static str>,
    },
}

struct LoadedPreview {
    editable: bool,
    document: Document,
    file: file_view::TextFile,
    text: Arc<str>,
    index: LineIndex,
}

enum PreviewTarget {
    File(LoadedPreview),
    Browser(String),
    Directory(PathBuf),
    External(PathBuf),
}

impl PreviewTarget {
    fn load(path: &Path, browser: bool) -> Result<Self, String> {
        let _span = hisyocode_core::dlog::slow("file_preview.load");
        let html = file_view::kind_for(path) == Kind::Html;
        let path = path.canonicalize().map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => "ファイルがありません",
            _ => "ファイルを開けません",
        })?;
        let path = hisyocode_core::git::checkpoint::strip_verbatim(path);
        if path.is_dir() {
            return Ok(Self::Directory(path));
        }
        if browser && (html || file_view::kind_for(&path) == Kind::Html) {
            return Ok(Self::Browser(file_view::html_file_url(&path)?.into()));
        }
        if file_view::needs_external(&path) {
            return Ok(Self::External(path));
        }
        let file = file_view::load(&path)?;
        let document = Document::load(&file)?;
        let mut loaded = LoadedPreview::prepare(file);
        loaded.editable = loaded.file.kind.editable();
        loaded.document = document;
        Ok(Self::File(loaded))
    }

    fn load_archive_diff(path: &Path) -> Result<Self, String> {
        let mut bytes = Vec::new();
        std::fs::File::open(path).map_err(|err| err.to_string())?
            .take(file_view::MAX_BYTES + 1).read_to_end(&mut bytes).map_err(|err| err.to_string())?;
        let truncated = bytes.len() as u64 > file_view::MAX_BYTES;
        bytes.truncate(file_view::MAX_BYTES as usize);
        let mut text = String::from_utf8_lossy(&bytes).into_owned();
        if truncated {
            text.push_str("\n\n差分が大きいため、先頭だけ表示しています。書き出したファイルに差分全体があります。\n");
        }
        Ok(Self::File(LoadedPreview::prepare(file_view::TextFile::from_source(path.to_owned(), Kind::Text, text))))
    }
}

impl LoadedPreview {
    fn prepare(file: file_view::TextFile) -> Self {
        let text = Arc::from(file.source_text());
        let index = LineIndex::new(&text, markdown_path(&file.path));
        Self { file, text, index, editable: false, document: Document::Plain }
    }

    fn editable(file: file_view::TextFile) -> Self {
        let document = Document::parse(&file);
        let mut loaded = Self::prepare(file);
        loaded.editable = true;
        loaded.document = document;
        loaded
    }

}

impl RootView {
    pub(in crate::root) fn file_tab_scope(&self) -> FileTabScope {
        if self.new_thread.open {
            let distro = match &self.new_thread.location {
                super::Location::Native => None,
                super::Location::Wsl { distro } => Some(distro.clone()),
            };
            FileTabScope::Draft {
                remote: self.new_thread.remote.clone(),
                distro,
                cwd: self.new_thread.cwd.clone(),
            }
        } else if let Some(key) = self.displayed_key() {
            FileTabScope::Thread(key)
        } else if let Some(id) = self.plugins.selected.as_ref() {
            FileTabScope::Plugin(id.clone())
        } else {
            FileTabScope::Unselected
        }
    }

    /// いま開いている手元のファイル。
    /// 表示中のローカルファイルと、読み込んだ本文の識別子。読み直すと変わる。
    pub(in crate::root) fn active_preview_path(&self) -> Option<(std::path::PathBuf, usize)> {
        self.active_file_preview().filter(|preview| !preview.remote && preview.snapshot_label.is_none())
            .map(|preview| (preview.file.path.clone(), Arc::as_ptr(&preview.text).cast::<u8>() as usize))
    }

    fn active_file_preview(&self) -> Option<&Rc<FilePreview>> {
        let tabs = self.file_tabs.get(&self.file_tab_scope())?;
        tabs.active.map(|index| &tabs.files[index].preview)
    }

    /// 選択中のファイル。会話タブを表示している間は空。
    pub fn file_view(&self) -> Option<&file_view::TextFile> {
        self.active_file_preview().map(|preview| &preview.file)
    }

    pub(crate) fn active_editor_location(&self) -> Option<(PathBuf, Option<usize>, Option<usize>)> {
        let preview = self.active_file_preview()?;
        Some((preview.file.path.clone(), preview.lines.target.map(|line| line + 1), None))
    }

    pub(crate) fn active_popout_editor_location(&self) -> Option<(PathBuf, Option<usize>, Option<usize>)> {
        if !self.popout_open() {
            return None;
        }
        self.right_panel.popout.active_location.borrow().clone()
    }

    pub(crate) fn request_toggle_popout(&mut self) {
        self.right_panel.popout.toggle_pending = true;
    }

    pub(crate) fn remote_file_preview(&self) -> bool {
        self.active_file_preview().is_some_and(|preview| preview.remote)
    }

    pub(crate) fn load_file_view(&mut self, path: &Path) -> Result<(), String> {
        self.queue_local_file(path, None, None, !self.displaying_web_plugin())
    }

    pub(crate) fn open_transcript_file(
        &mut self,
        path: &str,
        line: Option<usize>,
        cwd: Option<&Path>,
        location: &super::Location,
    ) -> Result<(), String> {
        if self.remote_selected.is_some() {
            let (remote, thread) = self.selected_remote().ok_or("つないだ PC が見つかりません")?;
            return self.load_remote_file(remote.thread_source(thread), path, line);
        }
        let path = crate::transcript::link::resolve_file(
            path, cwd, location, hisyocode_core::agent::location::HostOs::current(),
            Some(&hisyocode_core::sys::home_dir()), std::env::var("WSL_DISTRO_NAME").ok().as_deref(),
        )?;
        if line.is_some() {
            self.load_file_view_at(&path, line)
        } else {
            self.load_file_view(&path)
        }
    }

    pub(in crate::root) fn load_file_view_at(&mut self, path: &Path, line: Option<usize>) -> Result<(), String> {
        self.queue_local_file(path, line, None, false)
    }

    fn queue_local_file(&mut self, path: &Path, line: Option<usize>, palette: Option<u64>, browser: bool) -> Result<(), String> {
        let path = std::path::absolute(path).map_err(|err| err.to_string())?;
        self.queue_file_preview(PreviewSource::Local { path, browser }, line, palette);
        Ok(())
    }

    pub(in crate::root) fn load_head_file_view(
        &mut self, project: hisyocode_core::terminal::ProjectDirectory, path: PathBuf, line: usize,
    ) {
        self.queue_file_preview(PreviewSource::Head(project, path), Some(line), None);
    }

    pub(in crate::root) fn load_diff_review_file_view(
        &mut self, project: hisyocode_core::terminal::ProjectDirectory,
        scope: hisyocode_core::git::project_git::DiffScope, path: PathBuf,
        side: hisyocode_core::git::diff_review::FindingSide, line: Option<usize>,
    ) {
        use hisyocode_core::{git::diff_review::FindingSide, git::project_git::DiffScope};
        let snapshot_label = match (&scope, side) {
            (_, FindingSide::Old) => Some("変更前"),
            (DiffScope::Working | DiffScope::Unstaged | DiffScope::Turn { to_commit: None, .. }, FindingSide::New) => None,
            (_, FindingSide::New) => Some("変更後"),
        };
        self.queue_file_preview(PreviewSource::Review { project, scope, path, side, snapshot_label }, line, None);
    }

    pub(in crate::root) fn load_file_view_from_palette(&mut self, path: &Path) -> Result<(), String> {
        self.queue_local_file(path, None, Some(self.palette.generation), !self.displaying_web_plugin())
    }

    pub(in crate::root) fn load_remote_file(&mut self, source: RemoteThread, path: &str, line: Option<usize>) -> Result<(), String> {
        if self.panel_remote_thread().as_ref() != Some(&source) {
            return Err("つないだ PC が見つかりません".into());
        }
        self.queue_file_preview(PreviewSource::Remote(source, path.into()), line, None);
        Ok(())
    }

    fn queue_file_preview(&mut self, source: PreviewSource, line: Option<usize>, palette: Option<u64>) {
        let scope = self.file_tab_scope();
        if self.preview_loading.scope.as_ref() != Some(&scope) {
            self.cancel_file_preview();
            self.preview_loading.scope = Some(scope);
        }
        let pending = &mut self.preview_loading;
        if palette.is_some() && (pending.in_flight_palette == palette
            || pending.requests.iter().any(|request| request.palette == palette))
        {
            return;
        }
        pending.requests.push_back(PreviewRequest { source, line, palette });
    }

    fn preview_palette_current(&self, palette: Option<u64>) -> bool {
        palette.is_none_or(|generation| self.palette.open && self.palette.generation == generation)
    }

    fn cancel_file_preview(&mut self) {
        let generation = self.preview_loading.generation + 1;
        self.preview_loading = PreviewLoading { generation, ..Default::default() };
    }

    fn file_preview_pending(&self) -> bool {
        let pending = &self.preview_loading;
        pending.scope.as_ref() == Some(&self.file_tab_scope())
            && (pending.job.is_some() || !pending.requests.is_empty())
    }

    pub(in crate::root) fn archived_worktree_in_panel(&self) -> bool {
        self.displayed_key().and_then(|key| self.archived_worktree_previews.get(&key)).is_some_and(|path| {
            self.file_view().is_some_and(|file| file.path == *path)
                || self.preview_loading.in_flight_archive
                || self.preview_loading.requests.iter().any(|request| matches!(&request.source, PreviewSource::Local { path: p, .. } if p == path))
        })
    }

    pub(in crate::root) fn close_archived_worktree_preview(&mut self, path: &Path) {
        let displaying = self.file_view().is_some_and(|file| file.path == path);
        if self.preview_loading.in_flight_archive
            && self.displayed_key().and_then(|key| self.archived_worktree_previews.get(&key)).is_some_and(|file| file == path)
        {
            self.cancel_file_preview();
        } else {
            self.preview_loading.requests.retain(|request| !matches!(&request.source, PreviewSource::Local { path: file, .. } if file == path));
        }
        self.archived_worktree_previews.retain(|_, file| file != path);
        for tabs in self.file_tabs.values_mut() {
            if let Some(index) = tabs.files.iter().position(|preview| !preview.remote && preview.file.path == path) {
                tabs.close(index);
            }
        }
        if displaying {
            self.clear_readonly_selection();
            self.context_menu = None;
        }
    }

    pub(in crate::root) fn file_preview_visible(&self) -> bool {
        !self.popout_open()
            && (self.file_preview_pending() || self.file_view().is_some())
            && !self.archived_worktree_in_panel()
    }

    pub(in crate::root) fn sync_file_preview(&mut self, cx: &mut Context<Self>) {
        if self.preview_loading.scope.is_none() {
            return;
        }
        let scope = self.file_tab_scope();
        if self.preview_loading.scope.as_ref() != Some(&scope) {
            self.cancel_file_preview();
            return;
        }
        if !self.preview_palette_current(self.preview_loading.in_flight_palette) {
            self.preview_loading.in_flight_palette = None;
            self.preview_loading.in_flight_archive = false;
            self.preview_loading.job = None;
        }
        if self.preview_loading.job.is_some() {
            return;
        }
        let request = loop {
            let Some(request) = self.preview_loading.requests.pop_front() else { return };
            if self.preview_palette_current(request.palette) {
                break request;
            }
        };
        let PreviewRequest { source, line, palette } = request;
        let remote = match &source {
            PreviewSource::Remote(source, _) => Some(source.clone()),
            _ => None,
        };
        let agent = remote.as_ref().and_then(|source| self.panel_remote_agent(source));
        let snapshot_label = match &source {
            PreviewSource::Head(..) => Some("変更前"),
            PreviewSource::Review { snapshot_label, .. } => *snapshot_label,
            _ => None,
        };
        let generation = self.preview_loading.generation;
        let archive_preview = self.displayed_key().and_then(|key| self.archived_worktree_previews.get(&key))
            .is_some_and(|path| matches!(&source, PreviewSource::Local { path: p, .. } if p == path));
        self.preview_loading.in_flight_palette = palette;
        self.preview_loading.in_flight_archive = archive_preview;
        self.preview_loading.job = Some(cx.spawn(async move |root, cx| {
            let worker = cx.background_executor().clone();
            let target = worker.spawn(async move {
                match source {
                    PreviewSource::Local { path, .. } if archive_preview => PreviewTarget::load_archive_diff(&path),
                    PreviewSource::Local { path, browser } => PreviewTarget::load(&path, browser),
                    PreviewSource::Head(project, relative) => {
                        let text = hisyocode_core::git::project_git::head_file(&project, &relative)?;
                        let path = hisyocode_core::project::project_files::filesystem_root(&project)?.join(relative);
                        Ok(PreviewTarget::File(LoadedPreview::prepare(file_view::TextFile::from_source(path, Kind::Text, text))))
                    }
                    PreviewSource::Review { project, scope, path, side, snapshot_label } => {
                        let absolute = hisyocode_core::project::project_files::filesystem_root(&project)?.join(&path);
                        if snapshot_label.is_none() {
                            PreviewTarget::load(&absolute, false)
                        } else {
                            let text = hisyocode_core::git::project_git::review_snapshot(&project, &scope, &path, side)?;
                            Ok(PreviewTarget::File(LoadedPreview::prepare(file_view::TextFile::from_source(absolute, Kind::Text, text))))
                        }
                    }
                    PreviewSource::Remote(source, path) => {
                        let file = agent.ok_or("つないだ PC が見つかりません")?.project_file(&source.thread, &path)?;
                        Ok(PreviewTarget::File(LoadedPreview::prepare(file_view::TextFile {
                            path: file.path,
                            text: file.text,
                            kind: if file.html { Kind::Html } else { Kind::Text },
                            raw_text: None,
                        })))
                    }
                }
            }).await;
            let current = |root: &RootView| {
                root.preview_loading.generation == generation && root.file_tab_scope() == scope
            };
            let mut still_selected = || root.update(cx, |root, _| {
                current(root) && root.preview_palette_current(palette)
            }).unwrap_or(false);
            let result = match target {
                Ok(PreviewTarget::Directory(path)) if still_selected() => worker.spawn(async move {
                    hisyocode_core::sys::open_directory(&path).map(|()| None)
                }).await,
                Ok(PreviewTarget::Directory(_)) => Ok(None),
                Ok(PreviewTarget::External(path)) if still_selected() => worker.spawn(async move {
                    file_view::open_outside(&path).map(|()| None)
                }).await,
                Ok(PreviewTarget::External(_)) => Ok(None),
                Ok(preview) => Ok(Some(preview)),
                Err(error) => Err(error),
            };
            let _ = root.update(cx, |root, cx| {
                if current(root) {
                    root.preview_loading.job = None;
                    root.preview_loading.in_flight_palette = None;
                    root.preview_loading.in_flight_archive = false;
                    if root.preview_palette_current(palette)
                        && remote.as_ref().is_none_or(|source| root.panel_remote_thread().as_ref() == Some(source))
                    {
                        root.last_error = match result {
                            Ok(preview) => {
                                if palette.is_some() {
                                    root.palette.close();
                                    root.clear_diff_comment_target();
                                    root.focus = if root.settings.open { super::Focus::Settings } else { super::Focus::Composer };
                                    root.settings.focus_nav = root.settings.open;
                                }
                                match preview {
                                    Some(PreviewTarget::File(preview)) => {
                                        if let Some(handle) = root.right_panel.popout.active.clone().filter(|_| !archive_preview) {
                                            let LoadedPreview { file, text, index, editable, .. } = preview;
                                            let tab = super::code_reader::ReaderTab::with_line_index(
                                                file.path,
                                                text,
                                                index.ranges,
                                                index.widest,
                                                file.kind,
                                                editable,
                                                remote.is_some(),
                                                snapshot_label,
                                            );
                                            handle.reader.update(cx, |store, cx| {
                                                let pane_id = store.active_pane;
                                                store.open_tab_immediate(pane_id, tab, line, None, true, cx);
                                            });
                                            let win = handle.window;
                                            let _ = win.update(cx, |_, window, _| window.activate_window());
                                            None
                                        } else {
                                            let notify_open = (remote.is_none()
                                                && snapshot_label.is_none()
                                                && preview.file.kind == Kind::Text)
                                                .then(|| (preview.file.path.clone(), preview.text.clone()));
                                            root.apply_file_preview(scope.clone(), preview, line, remote.is_some(), snapshot_label);
                                            if let Some(index) = root.file_tabs.get(&scope).and_then(|tabs| tabs.active) {
                                                root.spawn_file_tab_highlight(scope.clone(), index, cx);
                                            }
                                            if let Some((path, text)) = notify_open {
                                                root.notify_lsp_on_open(&path, &text, cx);
                                            }
                                            None
                                        }
                                    }
                                    Some(PreviewTarget::Browser(url)) => root.open_html_preview(url).err(),
                                    _ => None,
                                }
                            }
                            Err(error) => Some(error),
                        };
                    }
                    let popped_out = root.popout_open();
                    root.sync_file_preview(cx);
                    if archive_preview { root.notify_right_panel(cx); }
                    if !popped_out {
                        cx.notify();
                    }
                }
            });
        }));
    }

    fn spawn_file_tab_highlight(&mut self, scope: FileTabScope, index: usize, cx: &mut Context<Self>) {
        let Some(tabs) = self.file_tabs.get_mut(&scope) else {
            return;
        };
        let latest = tabs.highlight_latest.clone();
        let Some(tab) = tabs.files.get_mut(index) else {
            return;
        };
        if tab.file.kind != Kind::Text || is_prose(&tab.file) {
            return;
        }
        let generation = latest.fetch_add(1, Ordering::AcqRel) + 1;
        tab.highlight_generation = generation;
        tab.highlights = None;
        let path = tab.file.path.clone();
        let text = tab.text.clone();
        let ranges = tab.lines.index.ranges.clone();
        cx.spawn(async move |root, cx| {
            let hl_path = path.clone();
            let highlighted = cx
                .background_executor()
                .spawn(async move {
                    // A newer job in this scope supersedes this one: skip the parse entirely.
                    (latest.load(Ordering::Acquire) == generation)
                        .then(|| super::code_reader::highlight_document(&hl_path, &text, &ranges))
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                let Some(tabs) = root.file_tabs.get_mut(&scope) else {
                    return;
                };
                let Some(tab) = tabs
                    .files
                    .iter_mut()
                    .find(|tab| tab.file.path == path && tab.highlight_generation == generation)
                else {
                    return;
                };
                match highlighted {
                    Some(lines) => tab.highlights = Some(lines),
                    None => {
                        tab.highlight_generation = 0;
                        return;
                    }
                }
                if !root.popout_open() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    /// Re-highlight the tab at `index` when it has no cached tokens and no job in flight.
    fn ensure_file_tab_highlight(&mut self, scope: FileTabScope, index: usize, cx: &mut Context<Self>) {
        let missing = self
            .file_tabs
            .get(&scope)
            .and_then(|tabs| tabs.files.get(index))
            .is_some_and(|tab| tab.highlights.is_none() && tab.highlight_generation == 0);
        if missing {
            self.spawn_file_tab_highlight(scope, index, cx);
        }
    }

    pub(in crate::root) fn export_active_scope_to_reader(
        &mut self,
    ) -> (Vec<super::code_reader::ReaderTab>, Option<usize>) {
        let scope = self.file_tab_scope();
        let Some(tabs) = self.file_tabs.get(&scope) else {
            return (Vec::new(), None);
        };
        let exported = tabs
            .files
            .iter()
            .map(|tab| {
                let mut exported = super::code_reader::ReaderTab::with_line_index(
                    tab.file.path.as_path(),
                    tab.text.clone(),
                    tab.lines.index.ranges.clone(),
                    tab.lines.index.widest,
                    tab.file.kind,
                    tab.editable,
                    tab.remote,
                    tab.snapshot_label,
                );
                exported.scroll = tab.lines.code_scroll.clone();
                exported.target = tab.lines.target;
                exported.highlights = tab.highlights.clone();
                exported.highlight_generation = tab.highlight_generation;
                exported
            })
            .collect();
        (exported, tabs.active)
    }

    /// Bring reader tabs back from the pop-out window. The line index (with Markdown fence
    /// data) is rebuilt per tab; structured documents (Markdown / HTML / table) are parsed in
    /// the background and swapped in when ready, so docking never blocks on a full parse.
    pub(in crate::root) fn import_tabs_from_reader(
        &mut self,
        reader_tabs: Vec<super::code_reader::ReaderTab>,
        active: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        if reader_tabs.is_empty() {
            return;
        }
        let scope = self.file_tab_scope();
        let tabs = self.file_tabs.entry(scope.clone()).or_default();
        let mut next_files = Vec::with_capacity(reader_tabs.len());
        let mut parse_jobs = Vec::new();
        for rt in reader_tabs {
            let existing = tabs.files.iter().position(|old| {
                old.remote == rt.remote
                    && old.snapshot_label == rt.snapshot_label
                    && *old.file.path == *rt.path
                    && Arc::ptr_eq(&old.text, &rt.text)
            });
            if let Some(pos) = existing {
                let mut old = tabs.files.remove(pos);
                if old.highlights.is_none() {
                    old.highlights = rt.highlights;
                }
                if let Some(preview) = Rc::get_mut(&mut old.preview) {
                    preview.lines.code_scroll = rt.scroll;
                    preview.lines.target = rt.target;
                } else {
                    let fp = FilePreview {
                        remote: old.remote,
                        editable: old.editable,
                        document: Document::Plain,
                        snapshot_label: old.snapshot_label,
                        file: old.file.clone(),
                        text: old.text.clone(),
                        lines: PreviewLines {
                            index: old.lines.index.clone(),
                            prose: old.lines.prose.clone(),
                            code_scroll: rt.scroll,
                            target: rt.target,
                        },
                    };
                    if needs_document_parse(&fp.file) {
                        parse_jobs.push((fp.file.path.clone(), fp.text.clone(), fp.file.kind));
                    }
                    old.preview = Rc::new(fp);
                }
                next_files.push(old);
            } else {
                let path = rt.path.to_path_buf();
                let index = LineIndex::new(&rt.text, markdown_path(&path));
                let file = file_view::TextFile::from_source(path, rt.kind, rt.text.to_string());
                let prose = is_prose(&file)
                    .then(|| ListState::new(index.ranges.len(), ListAlignment::Top, px(200.)));
                if needs_document_parse(&file) {
                    parse_jobs.push((file.path.clone(), rt.text.clone(), file.kind));
                }
                let preview = Rc::new(FilePreview {
                    remote: rt.remote,
                    editable: rt.editable,
                    document: Document::Plain,
                    snapshot_label: rt.snapshot_label,
                    file,
                    text: rt.text,
                    lines: PreviewLines {
                        index,
                        prose,
                        code_scroll: rt.scroll,
                        target: rt.target,
                    },
                });
                next_files.push(FileTab {
                    preview,
                    state: DocumentState::new(false, None),
                    highlights: rt.highlights,
                    highlight_generation: rt.highlight_generation,
                });
            }
        }
        tabs.files = next_files;
        tabs.select(active.filter(|&i| i < tabs.files.len()));
        for (path, text, kind) in parse_jobs {
            self.spawn_document_parse(scope.clone(), path, text, kind, cx);
        }
    }

    fn spawn_document_parse(
        &mut self,
        scope: FileTabScope,
        path: PathBuf,
        text: Arc<str>,
        kind: Kind,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |root, cx| {
            let parse_path = path.clone();
            let parse_text = text.clone();
            let document = cx
                .background_executor()
                .spawn(async move {
                    let file = file_view::TextFile::from_source(parse_path, kind, parse_text.to_string());
                    Document::parse(&file)
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                let Some(tab) = root.file_tabs.get_mut(&scope).and_then(|tabs| {
                    tabs.files
                        .iter_mut()
                        .find(|tab| tab.file.path == path && Arc::ptr_eq(&tab.text, &text))
                }) else {
                    return;
                };
                if let Some(preview) = Rc::get_mut(&mut tab.preview) {
                    preview.document = document;
                } else {
                    let old = &tab.preview;
                    tab.preview = Rc::new(FilePreview {
                        remote: old.remote,
                        editable: old.editable,
                        document,
                        snapshot_label: old.snapshot_label,
                        file: old.file.clone(),
                        text: old.text.clone(),
                        lines: PreviewLines {
                            index: old.lines.index.clone(),
                            prose: old.lines.prose.clone(),
                            code_scroll: old.lines.code_scroll.clone(),
                            target: old.lines.target,
                        },
                    });
                }
                if !root.popout_open() {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn apply_file_preview(
        &mut self,
        scope: FileTabScope,
        loaded: LoadedPreview,
        line: Option<usize>,
        remote: bool,
        snapshot_label: Option<&'static str>,
    ) {
        let LoadedPreview { file, text, index, editable, document } = loaded;
        let target = line.map(|line| line.saturating_sub(1).min(index.ranges.len() - 1));
        let prose = is_prose(&file).then(|| ListState::new(index.ranges.len(), ListAlignment::Top, px(200.)));
        let lines = PreviewLines { index, prose, code_scroll: UniformListScrollHandle::default(), target };
        if let Some(index) = target {
            if let Some(prose) = &lines.prose {
                prose.scroll_to(ListOffset { item_ix: index, offset_in_item: px(0.) });
            } else {
                lines.code_scroll.scroll_to_item_strict(index, ScrollStrategy::Center);
            }
        }
        let tabs = self.file_tabs.entry(scope.clone()).or_default();
        let existing = tabs.files.iter().position(|preview| preview.remote == remote && preview.snapshot_label == snapshot_label && preview.file.path == file.path);
        let draft = if editable && existing.is_none() {
            self.file_drafts.load(&scope, &file.path)
        } else {
            None
        };
        let source = target.is_some() && document.has_source();
        let preview = Rc::new(FilePreview { remote, editable, document, snapshot_label, text, file, lines });
        let tab = FileTab {
            preview,
            state: DocumentState::new(source, draft),
            highlights: None,
            highlight_generation: 0,
        };
        let index = existing.unwrap_or(tabs.files.len());
        if existing.is_none() {
            tabs.files.push(tab);
        } else if !tabs.files[index].state.editing() {
            tabs.files[index] = tab;
        }
        tabs.select(Some(index));
        if tabs.files[index].state.editing() {
            self.focus = super::Focus::FileDocument;
        }
        self.reset_file_document_input();
        self.clear_readonly_selection();
        self.context_menu = None;
    }

    /// Send `didClose` for `path` when no file tab in any scope still shows it locally.
    fn close_lsp_document_if_unused(&self, path: &Path) {
        let shown = self.file_tabs.values().any(|tabs| {
            tabs.files.iter().any(|tab| !tab.remote && tab.snapshot_label.is_none() && tab.file.path == path)
        });
        if shown {
            return;
        }
        let backend = &self.right_panel.lsp.backend;
        let Some(pool) = backend.pool_if_running() else {
            return;
        };
        let Some(super::super::panel::right_panel::lsp_panel::LspPanelSource::Local { root, location }) =
            self.lsp_panel_source()
        else {
            return;
        };
        let Some(server_id) = backend
            .catalog_cache(Some(&root))
            .and_then(|cache| cache.spec_for_path(path).map(|spec| spec.id.clone()))
        else {
            return;
        };
        // `close_document` only enqueues a command for the pool thread.
        pool.close_document(&root, &location, &server_id, path);
    }

    pub(in crate::root) fn show_conversation(&mut self) {
        self.cancel_file_preview();
        if let Some(tabs) = self.file_tabs.get_mut(&self.file_tab_scope()) {
            tabs.select(None);
        }
        self.clear_readonly_selection();
        self.context_menu = None;
        self.focus_composer();
    }

    pub(in crate::root) fn close_active_file_tab(&mut self) {
        if self.file_preview_pending() {
            self.cancel_file_preview();
            return;
        }
        if let Some(index) = self.file_tabs.get(&self.file_tab_scope()).and_then(|tabs| tabs.active) {
            self.close_file_tab(index);
        }
    }

    fn close_file_tab(&mut self, index: usize) {
        if self.request_close_edited_file(index) { return; }
        if let Some(tabs) = self.file_tabs.get_mut(&self.file_tab_scope()) {
            let closing_active = tabs.active == Some(index);
            let closed = tabs.files.get(index)
                .filter(|tab| !tab.remote && tab.snapshot_label.is_none() && tab.file.kind == Kind::Text)
                .map(|tab| tab.file.path.clone());
            tabs.close(index);
            if let Some(path) = closed {
                self.close_lsp_document_if_unused(&path);
            }
            if closing_active {
                self.reset_file_document_input();
                self.clear_readonly_selection();
                self.context_menu = None;
                self.focus_composer();
            }
        }
    }

    pub(in crate::root) fn cycle_file_tabs(&mut self, backwards: bool) {
        self.cancel_file_preview();
        if let Some(tabs) = self.file_tabs.get_mut(&self.file_tab_scope()) {
            let current = tabs.active.map_or(0, |index| index + 1);
            let count = tabs.files.len() + 1;
            let next = (current + if backwards { count - 1 } else { 1 }) % count;
            tabs.select(next.checked_sub(1));
            self.reset_file_document_input();
            self.clear_readonly_selection();
            self.context_menu = None;
            self.focus_composer();
        }
    }

    pub(in crate::root) fn render_file_tabs(&self, title: Option<&str>, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let theme = Theme::current();
        let tabs = self.file_tabs.get(&self.file_tab_scope()).filter(|tabs| !tabs.files.is_empty())?;
        let active = tabs.active;
        let strip = ui::tabs("main-pane-tabs", theme);
        let conversation = strip.item("conversation-tab", "会話", active.is_none(), true)
            .debug_selector(|| "conversation-tab".into())
            .flex_shrink_0()
            .when_some(title, |tab, title| tab.tooltip(theme::tooltip(title.to_owned())))
            .on_click(cx.listener(|root, _, window, cx| {
                root.show_conversation();
                root.ensure_focus_for_window(window, cx).focus(window);
                cx.notify();
            }));
        let files = div().id("open-file-tabs").flex().flex_1().min_w_0().gap(theme::SP_1).overflow_x_scroll()
            .track_scroll(&tabs.scroll)
            .children(tabs.files.iter().enumerate().map(|(index, preview)| {
                let path = &preview.file.path;
                let group: SharedString = format!("file-tab-{index}").into();
                let name = file_name(path);
                let label = preview.snapshot_label.map_or_else(|| name.clone(), |side| format!("{name} ({side})"));
                strip.item(("file-tab", index), label, active == Some(index), true)
                    .debug_selector({
                        let group = group.clone();
                        move || group.to_string()
                    })
                    .group(group.clone())
                    .max_w(theme::MENU_W_MIN).flex_shrink_0()
                    .tooltip(theme::tooltip(path.display().to_string()))
                    .on_click(cx.listener(move |root, _, window, cx| {
                        root.cancel_file_preview();
                        let scope = root.file_tab_scope();
                        if let Some(tabs) = root.file_tabs.get_mut(&scope) {
                            tabs.select(Some(index));
                        }
                        root.ensure_file_tab_highlight(scope, index, cx);
                        root.reset_file_document_input();
                        root.clear_readonly_selection();
                        root.context_menu = None;
                        root.focus_composer();
                        root.ensure_focus_for_window(window, cx).focus(window);
                        cx.notify();
                    }))
                    .on_mouse_up(MouseButton::Middle, cx.listener(move |root, _, window, cx| {
                        root.close_file_tab(index);
                        cx.stop_propagation();
                        root.ensure_focus_for_window(window, cx).focus(window);
                        cx.notify();
                    }))
                    .child(ui::icon_close_button(("file-tab-close", index), "閉じる", theme)
                        .when(active != Some(index), |close| {
                            close.invisible().group_hover(group, |style| style.visible())
                        })
                        .debug_selector(move || format!("file-tab-close-{index}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.close_file_tab(index);
                            cx.stop_propagation();
                            root.ensure_focus_for_window(window, cx).focus(window);
                            cx.notify();
                        })))
            }));
        Some(strip.row([conversation.into_any_element(), files.into_any_element()])
            .flex_shrink_0().w_full().min_w_0().px(theme::SP_2).py(theme::SP_1)
            .border_b_1().border_color(rgb(theme.line)))
    }

    fn preview_comment_path(&self, preview: &FilePreview) -> Option<(hisyocode_core::terminal::ProjectDirectory, PathBuf)> {
        if preview.remote || preview.snapshot_label.is_some() || !preview.file.kind.editable() {
            return None;
        }
        let project = self.terminal_project().ok()?;
        let cwd = hisyocode_core::project::project_files::filesystem_root(&project).ok()?;
        let path = preview.file.path.strip_prefix(cwd).ok()?.to_path_buf();
        Some((project, path))
    }

    fn comment_at_preview_line(&mut self, index: usize, shift: bool) -> Result<(), String> {
        let preview = self.active_file_preview().cloned().ok_or("ファイルがありません")?;
        let (project, path) = self.preview_comment_path(&preview).ok_or("作業フォルダのファイルがありません")?;
        if index >= preview.lines.index.ranges.len() {
            return Err("指定した行がありません".into());
        }
        self.comment_at_line(project, path, (index + 1) as u32, hisyocode_core::git::diff_comments::CommentSide::New, shift,
            |_, start, end| {
                let ranges = &preview.lines.index.ranges;
                let first = ranges[(start - 1) as usize].start;
                let last = ranges[((end.min(start + 5) - 1) as usize).min(ranges.len() - 1)].end;
                let text = &preview.text[first..last];
                Some(text[..text.floor_char_boundary(400)].to_owned())
            });
        Ok(())
    }

    fn preview_line_number(
        index: usize, digits: usize, can_comment: bool, preview: &Rc<FilePreview>, view: &gpui::Entity<Self>, theme: Theme,
    ) -> gpui::Stateful<gpui::Div> {
        div().id(("file-comment-line", index)).text_right().text_color(rgb(theme.fg[2]))
            .w(theme::text_units((digits as f32 + 1.5) * 8.)).flex_shrink_0()
            .child((index + 1).to_string())
            .when(can_comment, |cell| {
                let view = view.clone();
                let preview = preview.clone();
                cell.cursor_pointer().debug_selector(move || format!("file-comment-line-{}", index + 1))
                    .on_click(move |event: &ClickEvent, window, cx| {
                        view.update(cx, |root, cx| {
                            if root.active_file_preview().is_some_and(|current| Rc::ptr_eq(current, &preview)) {
                                root.last_error = root.comment_at_preview_line(index, event.modifiers().shift).err();
                                root.ensure_focus_for_window(window, cx).focus(window);
                                cx.notify();
                            }
                        });
                    })
            })
    }

    pub(in crate::root) fn render_file_view(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.file_preview_pending() {
            return div().id("file-view").debug_selector(|| "file-view".into())
                .flex_1().w_full().into_any_element();
        }
        let Some(preview) = self.active_file_preview() else {
            return div().into_any_element();
        };
        let FilePreview { remote, snapshot_label, file, text, lines, .. } = preview.as_ref();
        let head = snapshot_label.is_some();
        let theme = Theme::current();
        let path = file.path.display().to_string();
        let name = file_name(&file.path);
        let file_id: Arc<Path> = file.path.as_path().into();
        let path_selection = SelectableText::new(TextRegion::FileName(file_id.clone()), path.as_str().into(), None, cx);
        let mut label = lines.target.map_or_else(|| name.clone(), |index| format!("{name}:{}", index + 1));
        if let Some(side) = snapshot_label { label.push_str(&format!(" ({side})")); }
        let preview_name = path_selection.span(0..path.len()).atom(theme::single_line(label)).id("file-preview-name").tooltip(theme::tooltip(path)).flex_1().min_w_0();
        let preview_name = path_selection.with_context_menu(preview_name, None);
        let selection = SelectableText::new(TextRegion::File(file_id), text.clone(), None, cx);
        let (blame, ai_marks) = if *remote || head { (None, None) } else { self.preview_git_marks(&file.path) };
        let view = cx.entity();
        let can_comment = self.preview_comment_path(preview).is_some();
        let can_request = self.can_request_file_revision();
        let lang = self.fill.prefs.language;
        let lsp_badge = (!head && file.kind == Kind::Text)
            .then(|| self.lsp_badge_for_path(&file.path))
            .flatten();
        let lsp_badge_menu_open = self.right_panel.lsp.badge_menu_open;
        let override_body = self.render_document_override(preview, theme, cx);
        let use_line_selection = override_body.is_none() && file.kind.editable();
        let content = override_body.unwrap_or_else(|| match file.kind {
            Kind::Image => {
                let area_id = ("file-preview-image-area", Rc::as_ptr(preview) as usize);
                let preview = preview.clone();
                let close = move |root: &mut Self, _: &ClickEvent, window: &mut Window, cx: &mut Context<Self>| {
                    if !root.active_file_preview().is_some_and(|active| Rc::ptr_eq(active, &preview)) {
                        return;
                    }
                    root.close_active_file_tab();
                    cx.stop_propagation();
                    root.ensure_focus_for_window(window, cx).focus(window);
                    cx.notify();
                };
                let mut cache = ui::file_image_cache(&file.path);
                let resource = file.path.clone().into();
                let target = crate::transcript::image::ImageTarget::file(&file.path);
                let root = cx.weak_entity();
                let button = ui::icon_button(
                    "file-preview-image-close", ui::Icon::X, "閉じる",
                    ui::ButtonVariant::Secondary, false, true, theme,
                )
                .debug_selector(|| "file-preview-image-close".into())
                .absolute().top(theme::SP_2).right(theme::SP_2)
                .on_click(cx.listener(close.clone()));
                div().id(area_id)
                    .debug_selector(|| "file-preview-image-area".into())
                    .relative().flex_1().w_full().min_h_0()
                    .on_click(cx.listener(close))
                    .child(canvas(
                        move |area, window, cx| {
                            let image = cache.provide(window, cx).load(&resource, window, cx)
                                .and_then(Result::ok);
                            let bounds = image.as_ref().map_or(area, |image| {
                                ObjectFit::Contain.get_bounds(area, image.size(0))
                            });
                            let mut picture = div().relative().w(bounds.size.width).h(bounds.size.height)
                                .when_some(image, |picture, image| {
                                    let image_id = image.id.0;
                                    target.attach(picture, root).occlude()
                                        .debug_selector(|| "file-preview-image".into())
                                        .child(crate::transcript::image::preview_image(
                                            img(image).size_full(), ("file-preview-image", image_id), window, cx,
                                        ))
                                })
                                .child(button)
                                .into_any_element();
                            picture.prepaint_as_root(bounds.origin, bounds.size.map(AvailableSpace::Definite), window, cx);
                            picture
                        },
                        |_, mut picture, window, cx| picture.paint(window, cx),
                    ).absolute().inset_0())
                    .into_any_element()
            }
            Kind::Pdf | Kind::Archive => div().into_any_element(),
            Kind::Html | Kind::Text if is_prose(file) => {
                let digits = lines.index.ranges.len().to_string().len();
                let preview = preview.clone();
                let selection = selection.clone();
                list(lines.prose.as_ref().expect("prose preview has list state").clone(), move |index, _, _| {
                    let Some(range) = preview.lines.index.ranges.get(index) else {
                        return div().into_any_element();
                    };
                    let lines = &preview.lines;
                    let line = &preview.text[range.clone()];
                    let span = selection.span(range.clone());
                    div().flex().items_start().w_full().min_w_0().gap_3().pr_3()
                        .when(lines.target == Some(index), |row| row
                            .debug_selector(|| "file-preview-target".into()).bg(rgb(theme.bg[2])))
                        .children(can_request.then(|| Self::file_line_revision_button(index, &preview, &view, lang, theme)))
                        .child(Self::preview_line_number(index, digits, can_comment, &preview, &view, theme))
                        .child(if let Some(fence) = lines.index.fenced[index] {
                            let code = || div().font_family(crate::theme::font_mono()).whitespace_nowrap();
                            let Fence { lines: rows, widest, .. } = &lines.index.fences[fence];
                            let (_, widest) = super::code_reader::store::display_line(&preview.text[lines.index.ranges[*widest].clone()]);
                            let (shown, display) = super::code_reader::store::display_line(line);
                            div().flex_1().min_w_0().child(
                                ui::HorizontalScroll::new(("file-preview-code", fence), theme)
                                    .group(code().child(widest), index == rows.start, index + 1 == rows.end)
                                    .content(code().child(span.file_line(shown, display, Vec::new()))),
                            ).into_any_element()
                        } else {
                            div().flex_1().min_w_0().child(crate::transcript::prose::Prose::new(super::code_reader::store::display_prefix(line).0, Vec::new()).selectable(span)).into_any_element()
                        })
                        .into_any_element()
                })
                .text_size(crate::theme::TEXT_XS).flex_1().w_full().min_h_0().into_any_element()
            }
            Kind::Text | Kind::Html | Kind::Table => {
                let digits = lines.index.ranges.len().to_string().len();
                let cached_highlights = self
                    .file_tabs
                    .get(&self.file_tab_scope())
                    .and_then(|tabs| tabs.active.and_then(|idx| tabs.files.get(idx)))
                    .and_then(|tab| tab.highlights.clone());
                let preview = preview.clone();
                let selection = selection.clone();
                let (blame, ai_marks, view) = (blame.clone(), ai_marks.clone(), view.clone());
                let row = move |index: usize| {
                    let lines = &preview.lines;
                    let range = lines.index.ranges.get(index)?.clone();
                    let line = preview.text.get(range.clone())?;
                    let (shown, display) = super::code_reader::store::display_line(line);
                    let highlight = if preview.file.kind == Kind::Text {
                        match &cached_highlights {
                            Some(hl) => hl
                                .get(index)
                                .map(|tokens| super::code_reader::line_token_highlights(shown, tokens, &theme))
                                .unwrap_or_default(),
                            None => {
                                let tokens = super::code_reader::fast_fallback_line(&preview.file.path, line);
                                super::code_reader::line_token_highlights(shown, &tokens, &theme)
                            }
                        }
                    } else {
                        Vec::new()
                    };
                    Some(
                        div()
                            .flex()
                            .flex_shrink_0()
                            .gap_3()
                            .pr_3()
                            .h(crate::theme::text_units(19.))
                            .when(lines.target == Some(index), |row| row
                                .debug_selector(|| "file-preview-target".into()).bg(rgb(theme.bg[2])))
                            .children(blame.as_ref().and_then(|blame| blame.get(index)).map(|entry| {
                                let sha = entry.sha.clone();
                                let view = view.clone();
                                let label = if entry.committed() {
                                    format!("{} {}", entry.author, crate::settings::mcp_settings::relative_age(u64::try_from(entry.time).unwrap_or(0)))
                                } else {
                                    "未コミット".to_owned()
                                };
                                let tip = if entry.committed() {
                                    format!("{}\n{}", entry.summary, &entry.sha[..entry.sha.len().min(10)])
                                } else {
                                    label.clone()
                                };
                                div().id(("blame-line", index)).w(crate::theme::text_units(176.)).flex_shrink_0()
                                    .overflow_hidden().whitespace_nowrap().text_size(crate::theme::TEXT_MICRO)
                                    .text_color(rgb(theme.fg[1])).child(label).tooltip(crate::theme::tooltip(tip))
                                    .when(entry.committed(), |cell| cell.cursor_pointer().on_click(move |_, _, cx| {
                                        let sha = sha.clone();
                                        view.update(cx, |root, cx| root.open_commit(sha, cx));
                                    }))
                            }))
                            .children(ai_marks.as_ref().map(|marks| {
                                let ai = super::git_flow_view::key_of(line).is_some_and(|key| marks.contains(&key));
                                div().w(crate::theme::text_units(20.)).flex_shrink_0()
                                    .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.accent))
                                    .children(ai.then_some("AI"))
                            }))
                            .children(can_request.then(|| Self::file_line_revision_button(index, &preview, &view, lang, theme)))
                            .child(Self::preview_line_number(index, digits, can_comment, &preview, &view, theme))
                            .child(selection.span(range).file_line(shown, display, highlight)),
                    )
                };
                let widest = row(lines.index.widest);
                let bar = lines.code_scroll.0.borrow().base_handle.clone();
                div().flex().flex_col().flex_1().w_full().min_w_0().min_h_0()
                    .font_family(crate::theme::font_mono())
                    .text_size(crate::theme::TEXT_XS)
                    .child(uniform_list(
                        std::sync::Arc::<Path>::from(file.path.as_path()),
                        lines.index.ranges.len(),
                        move |range, _, _| range.filter_map(|index| row(index)).collect(),
                    )
                    .track_scroll(lines.code_scroll.clone())
                    .with_width_from_item(Some(lines.index.widest))
                    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                    .flex_1()
                    .w_full()
                    .min_h_0())
                    .child(ui::HorizontalScrollbarRow::new("file-code", bar, div().children(widest), theme))
                    .into_any_element()
            }
        });
        let content = if use_line_selection {
            let body = selection.wrap(div().debug_selector(|| "file-preview-text".into())
                .flex().flex_1().w_full().min_h_0().child(content), cx);
            selection.with_context_menu(body, None).into_any_element()
        } else {
            content
        };
        div()
            .id("file-view")
            .debug_selector(|| "file-view".into())
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .min_w_0()
            .min_h_0()
            .overflow_hidden()
            .bg(rgb(theme.log))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .px_3()
                    .min_h(theme::TOPBAR_H)
                    .flex_shrink_0()
                    .bg(rgb(theme.card))
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child(preview_name)
                    .when_some(lsp_badge, |header, badge| {
                        let sid = badge.server_id.clone();
                        header.child(
                            super::code_reader::render_lsp_badge(
                                "file-preview-lsp-badge",
                                "file-preview-lsp-badge".into(),
                                &badge,
                                theme,
                            )
                            .relative()
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.right_panel.lsp.badge_menu_open =
                                    !root.right_panel.lsp.badge_menu_open;
                                cx.notify();
                            }))
                            .when(lsp_badge_menu_open, |trigger| {
                                let running = matches!(
                                    badge.state,
                                    hisyocode_core::lsp::ServerState::Starting
                                        | hisyocode_core::lsp::ServerState::Indexing
                                        | hisyocode_core::lsp::ServerState::Ready
                                );
                                let installing = badge.state == hisyocode_core::lsp::ServerState::Installing;
                                let failed = badge.state == hisyocode_core::lsp::ServerState::Failed;
                                let unapproved = badge.project_command_unapproved;
                                let approval_cmd = badge.project_command.clone().unwrap_or_default();
                                let approval_root = badge
                                    .approval_root
                                    .clone()
                                    .or_else(|| self.lsp_panel_source().map(|s| s.root().to_path_buf()));
                                let mut log_lines = Vec::new();
                                if let Some(err) = &badge.last_error {
                                    log_lines.push(err.clone());
                                }
                                log_lines.extend(badge.stderr_tail.iter().cloned());
                                let s_restart = sid.clone();
                                let s_retry = sid.clone();
                                let s_stop = sid.clone();
                                let s_start = sid.clone();
                                let s_install = sid.clone();
                                let s_cancel = sid.clone();
                                let s_approve = sid.clone();
                                trigger.child(ui::trigger_popover(
                                    gpui::Corner::TopRight,
                                    ui::popover_surface(theme)
                                        .id("file-preview-lsp-menu")
                                        .debug_selector(|| "file-preview-lsp-menu".into())
                                        .w(px(if unapproved || (failed && !log_lines.is_empty()) {
                                            340.
                                        } else {
                                            240.
                                        }))
                                        .p(theme::SP_1)
                                        .flex()
                                        .flex_col()
                                        .gap(theme::SP_HALF)
                                        .when(unapproved, |menu| {
                                            let cmd_text = approval_cmd.clone();
                                            let cmd_click = approval_cmd.clone();
                                            let root_click = approval_root.clone();
                                            let s_approve = s_approve.clone();
                                            menu.child(
                                                div()
                                                    .px(theme::SP_2)
                                                    .py(theme::SP_1)
                                                    .flex()
                                                    .flex_col()
                                                    .gap(theme::SP_1_5)
                                                    .child(
                                                        div()
                                                            .text_size(theme::TEXT_XS)
                                                            .text_color(rgb(theme.fg[1]))
                                                            .child(format!(
                                                                ".hisyocode/lsp.toml のカスタムコマンド `{cmd_text}` の実行確認"
                                                            )),
                                                    )
                                                    .when_some(root_click, |el, root_path| {
                                                        el.child(
                                                            ui::compact_button(
                                                                "file-preview-lsp-approve",
                                                                "許可して起動",
                                                                ui::ButtonVariant::Primary,
                                                                false,
                                                                !cmd_click.is_empty(),
                                                                theme,
                                                            )
                                                            .debug_selector(|| {
                                                                "file-preview-lsp-approve".into()
                                                            })
                                                            .on_click(cx.listener(
                                                                move |root, _: &ClickEvent, _, cx| {
                                                                    cx.stop_propagation();
                                                                    root.right_panel.lsp.badge_menu_open = false;
                                                                    root.approve_project_lsp_command(
                                                                        root_path.clone(),
                                                                        s_approve.clone(),
                                                                        cmd_click.clone(),
                                                                        cx,
                                                                    );
                                                                },
                                                            )),
                                                        )
                                                    }),
                                            )
                                        })
                                        .when(failed && !log_lines.is_empty(), |menu| {
                                            menu.child(
                                                div()
                                                    .id("file-preview-lsp-stderr")
                                                    .mx(theme::SP_1)
                                                    .p(theme::SP_1_5)
                                                    .max_h(px(140.))
                                                    .overflow_y_scroll()
                                                    .rounded(theme::R_MD)
                                                    .bg(rgb(theme.bg[2]))
                                                    .font_family(theme::font_mono())
                                                    .text_size(theme::TEXT_MICRO)
                                                    .text_color(rgb(theme.fg[1]))
                                                    .children(log_lines.into_iter().map(|line| {
                                                        div().min_w_0().child(line)
                                                    })),
                                            )
                                        })
                                        .when(!badge.installed && badge.skip_reason.is_some(), |menu| {
                                            let reason = badge.skip_reason.clone().unwrap_or_default();
                                            menu.child(
                                                div()
                                                    .px(theme::SP_2)
                                                    .py(theme::SP_1)
                                                    .text_size(theme::TEXT_XS)
                                                    .text_color(rgb(theme.fg[1]))
                                                    .child(reason),
                                            )
                                        })
                                        .when(installing, |menu| {
                                            menu.child(
                                                ui::menu_row(
                                                    "file-preview-lsp-cancel-install",
                                                    Some(ui::Icon::CircleStop),
                                                    "中止",
                                                    false,
                                                    true,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    root.right_panel.lsp.badge_menu_open = false;
                                                    root.cancel_lsp_install(s_cancel.clone(), cx);
                                                })),
                                            )
                                        })
                                        .when(running && !unapproved, |menu| {
                                            menu.child(
                                                ui::menu_row(
                                                    "file-preview-lsp-restart",
                                                    Some(ui::Icon::RefreshCw),
                                                    "再起動",
                                                    false,
                                                    true,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    root.right_panel.lsp.badge_menu_open = false;
                                                    root.control_lsp_server(
                                                        s_restart.clone(),
                                                        hisyocode_core::lsp::ServerAction::Restart,
                                                        cx,
                                                    );
                                                })),
                                            )
                                            .child(
                                                ui::menu_row(
                                                    "file-preview-lsp-stop",
                                                    Some(ui::Icon::CircleStop),
                                                    "停止",
                                                    false,
                                                    true,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    root.right_panel.lsp.badge_menu_open = false;
                                                    root.control_lsp_server(
                                                        s_stop.clone(),
                                                        hisyocode_core::lsp::ServerAction::Stop,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .when(failed && !unapproved, |menu| {
                                            menu.child(
                                                ui::menu_row(
                                                    "file-preview-lsp-retry",
                                                    Some(ui::Icon::RefreshCw),
                                                    "再起動",
                                                    false,
                                                    true,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    root.right_panel.lsp.badge_menu_open = false;
                                                    root.control_lsp_server(
                                                        s_retry.clone(),
                                                        hisyocode_core::lsp::ServerAction::Restart,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .when(!running && !installing && !failed && badge.installed && !unapproved, |menu| {
                                            menu.child(
                                                ui::menu_row(
                                                    "file-preview-lsp-start",
                                                    Some(ui::Icon::Activity),
                                                    "起動",
                                                    false,
                                                    true,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    root.right_panel.lsp.badge_menu_open = false;
                                                    root.control_lsp_server(
                                                        s_start.clone(),
                                                        hisyocode_core::lsp::ServerAction::Start,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .when(!badge.installed && !installing && badge.can_install, |menu| {
                                            menu.child(
                                                ui::menu_row(
                                                    "file-preview-lsp-install",
                                                    Some(ui::Icon::Download),
                                                    "導入",
                                                    false,
                                                    true,
                                                    theme,
                                                )
                                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                    cx.stop_propagation();
                                                    root.right_panel.lsp.badge_menu_open = false;
                                                    root.install_lsp_server_action(
                                                        s_install.clone(),
                                                        crate::remote::LspInstallAction::Install,
                                                        cx,
                                                    );
                                                })),
                                            )
                                        })
                                        .child(
                                            ui::menu_row(
                                                "file-preview-lsp-open-panel",
                                                Some(ui::Icon::PanelRight),
                                                "LSP パネルを開く",
                                                false,
                                                true,
                                                theme,
                                            )
                                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                                cx.stop_propagation();
                                                root.right_panel.lsp.badge_menu_open = false;
                                                root.show_panel_tab(super::PanelTab::Lsp);
                                                root.notify_right_panel(cx);
                                                cx.notify();
                                            })),
                                        ),
                                    None,
                                ))
                            }),
                        )
                    })
                    .child(self.render_document_toolbar(preview, theme, cx))
                    .when(!remote && !head && file.kind == Kind::Text, |header| header.child(
                        toolbar_button("file-blame", "作者", "行ごとの作者を表示", theme)
                            .when(self.project_git.flow.blame_on, |button| button.text_color(rgb(theme.accent)))
                            .on_click(cx.listener(|root, _: &gpui::ClickEvent, _, cx| {
                                let flow = &mut root.project_git.flow;
                                flow.blame_on = !flow.blame_on;
                                cx.notify();
                            }))))
                    .child(super::command_button(cx, "composer.citePreview", "プレビュー注釈を入れる", theme))
                    .when(!remote && !head, |header| header
                        .child(super::command_button(cx, "file.openEditor", "エディタで開く", theme))
                        .child(super::command_button(cx, "file.reveal", "場所を表示", theme)))
            )
            .child(self.render_document_feedback(preview, theme, cx))
            .child(content)
            .into_any_element()
    }
}

fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

fn markdown_path(path: &Path) -> bool {
    path.extension().and_then(|ext| ext.to_str())
        .is_some_and(|ext| ["md", "markdown"].iter().any(|known| ext.eq_ignore_ascii_case(known)))
}

/// True when `Document::parse` would build a structured document (not `Document::Plain`).
fn needs_document_parse(file: &file_view::TextFile) -> bool {
    match file.kind {
        Kind::Table | Kind::Html => true,
        Kind::Text => markdown_path(&file.path),
        _ => false,
    }
}

fn is_prose(file: &file_view::TextFile) -> bool {
    file.kind == Kind::Html || markdown_path(&file.path)
        || file.path.extension().and_then(|ext| ext.to_str())
            .is_some_and(|ext| ["txt", "rst", "adoc"].iter().any(|known| ext.eq_ignore_ascii_case(known)))
        || file.path.file_name().and_then(|name| name.to_str())
            .is_some_and(|name| ["README", "CHANGELOG", "LICENSE", "COPYING", "NEWS"].iter()
                .any(|known| name.eq_ignore_ascii_case(known)))
}

#[derive(Clone, Copy)]
pub(in crate::root) struct Syntax {
    comment: &'static str,
    single_quoted: bool,
    keywords: &'static [&'static str],
}

impl Syntax {
    pub(in crate::root) fn for_path(path: &Path) -> Option<Self> {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        let (comment, single_quoted, keywords): (_, _, &[&str]) = match extension.as_str() {
            "rs" => (
                "//",
                false,
                &[
                    "as", "async", "await", "break", "const", "continue", "else", "enum", "false",
                    "fn", "for", "if", "impl", "in", "let", "match", "mod", "move", "mut", "pub",
                    "return", "self", "Self", "static", "struct", "super", "trait", "true", "type",
                    "unsafe", "use", "where", "while",
                ],
            ),
            "js" | "jsx" | "ts" | "tsx" | "go" | "c" | "cpp" | "h" => (
                "//",
                true,
                &[
                    "async", "await", "break", "case", "class", "const", "else", "export", "false",
                    "for", "func", "function", "if", "import", "let", "new", "null", "return",
                    "struct", "switch", "true", "type", "var", "while",
                ],
            ),
            "py" | "sh" | "bash" => (
                "#",
                true,
                &[
                    "as", "async", "await", "break", "class", "def", "do", "done", "else", "elif",
                    "except", "False", "fi", "for", "from", "if", "import", "in", "None", "pass",
                    "return", "then", "True", "try", "while", "with", "yield",
                ],
            ),
            "toml" | "yml" | "yaml" => ("#", true, &["false", "null", "true"]),
            "json" => ("", false, &["false", "null", "true"]),
            _ => return None,
        };
        Some(Self {
            comment,
            single_quoted,
            keywords,
        })
    }

    pub(in crate::root) fn highlights(self, line: &str, theme: Theme) -> Vec<(Range<usize>, HighlightStyle)> {
        let mut chars = line.char_indices().peekable();
        let mut spans = Vec::new();
        while let Some((start, ch)) = chars.next() {
            let color = if !self.comment.is_empty() && line[start..].starts_with(self.comment) {
                spans.push((
                    start..line.len(),
                    HighlightStyle {
                        color: Some(rgb(theme.fg[2]).into()),
                        ..Default::default()
                    },
                ));
                break;
            } else if ch == '"' || (ch == '\'' && self.single_quoted) {
                while let Some((_, next)) = chars.next() {
                    if next == '\\' {
                        chars.next();
                    } else if next == ch {
                        break;
                    }
                }
                theme.success
            } else if ch.is_alphanumeric() || ch == '_' {
                while chars
                    .peek()
                    .is_some_and(|(_, ch)| ch.is_alphanumeric() || *ch == '_')
                {
                    chars.next();
                }
                let end = chars.peek().map_or(line.len(), |(end, _)| *end);
                if self.keywords.contains(&&line[start..end]) {
                    theme.accent
                } else if ch.is_ascii_digit() {
                    theme.warn
                } else {
                    continue;
                }
            } else {
                continue;
            };
            let end = chars.peek().map_or(line.len(), |(end, _)| *end);
            spans.push((
                start..end,
                HighlightStyle {
                    color: Some(rgb(color).into()),
                    ..Default::default()
                },
            ));
        }
        spans
    }
}

#[cfg(test)]
mod tests;
