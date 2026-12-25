use std::collections::VecDeque;
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use gpui::prelude::*;
use gpui::{
    canvas, div, img, list, px, rgb, uniform_list, AnyElement, AvailableSpace, ClickEvent, Context,
    HighlightStyle, ImageCacheProvider, ListAlignment, ListHorizontalSizingBehavior, ListOffset,
    ListState, MouseButton, ObjectFit, ScrollHandle, ScrollStrategy, SharedString,
    UniformListScrollHandle, Window,
};
use hisyocode_core::file_view::{self, Kind};
use hisyocode_core::threads::ThreadKey;

use crate::remote::RemoteThread;
use crate::theme;
use crate::ui;

use super::{RootView, SelectableText, TextRegion, Theme, toolbar_button};

#[path = "file_preview_document.rs"]
mod document;
use document::{Document, DocumentState};
pub(super) use document::{FileDrafts, PreviewImage};

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
pub(super) enum FileTabScope {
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
pub(super) struct FileTabs {
    files: Vec<FileTab>,
    active: Option<usize>,
    scroll: ScrollHandle,
}

impl FileTabs {
    pub(super) fn remeasure_prose(&self, scale_change: f32) {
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

#[derive(Default)]
struct LineIndex {
    ranges: Vec<Range<usize>>,
    widest: usize,
    /// 行が入っているコードの囲みの番号。囲みの外なら `None`。
    fenced: Vec<Option<usize>>,
    fences: Vec<Fence>,
}

struct Fence {
    lines: Range<usize>,
    widest: usize,
    width: usize,
}

impl LineIndex {
    fn new(text: &str, markdown: bool) -> Self {
        let mut index = Self::default();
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
            let line_index = index.ranges.len();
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
            let width: usize = line
                .chars()
                .map(|ch| {
                    if ch == '\t' {
                        4
                    } else if ch.is_ascii() {
                        1
                    } else {
                        2
                    }
                })
                .sum();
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
            index.ranges.push(start..end);
            start += line.len() + 1;
        }
        index
    }
}

#[derive(Default)]
pub(super) struct PreviewLoading {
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
        scope: hisyocode_core::project_git::DiffScope,
        path: PathBuf,
        side: hisyocode_core::diff_review::FindingSide,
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
        let path = hisyocode_core::checkpoint::strip_verbatim(path);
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
    pub(super) fn file_tab_scope(&self) -> FileTabScope {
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
    pub(super) fn active_preview_path(&self) -> Option<(std::path::PathBuf, usize)> {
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
        let path = crate::transcript_link::resolve_file(
            path, cwd, location, hisyocode_core::agent::location::HostOs::current(),
            Some(&hisyocode_core::sys::home_dir()), std::env::var("WSL_DISTRO_NAME").ok().as_deref(),
        )?;
        if line.is_some() {
            self.load_file_view_at(&path, line)
        } else {
            self.load_file_view(&path)
        }
    }

    pub(super) fn load_file_view_at(&mut self, path: &Path, line: Option<usize>) -> Result<(), String> {
        self.queue_local_file(path, line, None, false)
    }

    fn queue_local_file(&mut self, path: &Path, line: Option<usize>, palette: Option<u64>, browser: bool) -> Result<(), String> {
        let path = std::path::absolute(path).map_err(|err| err.to_string())?;
        self.queue_file_preview(PreviewSource::Local { path, browser }, line, palette);
        Ok(())
    }

    pub(super) fn load_head_file_view(
        &mut self, project: hisyocode_core::terminal::ProjectDirectory, path: PathBuf, line: usize,
    ) {
        self.queue_file_preview(PreviewSource::Head(project, path), Some(line), None);
    }

    pub(super) fn load_diff_review_file_view(
        &mut self, project: hisyocode_core::terminal::ProjectDirectory,
        scope: hisyocode_core::project_git::DiffScope, path: PathBuf,
        side: hisyocode_core::diff_review::FindingSide, line: Option<usize>,
    ) {
        use hisyocode_core::{diff_review::FindingSide, project_git::DiffScope};
        let snapshot_label = match (&scope, side) {
            (_, FindingSide::Old) => Some("変更前"),
            (DiffScope::Working | DiffScope::Unstaged | DiffScope::Turn { to_commit: None, .. }, FindingSide::New) => None,
            (_, FindingSide::New) => Some("変更後"),
        };
        self.queue_file_preview(PreviewSource::Review { project, scope, path, side, snapshot_label }, line, None);
    }

    pub(super) fn load_file_view_from_palette(&mut self, path: &Path) -> Result<(), String> {
        self.queue_local_file(path, None, Some(self.palette.generation), !self.displaying_web_plugin())
    }

    pub(super) fn load_remote_file(&mut self, source: RemoteThread, path: &str, line: Option<usize>) -> Result<(), String> {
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

    pub(super) fn archived_worktree_in_panel(&self) -> bool {
        self.displayed_key().and_then(|key| self.archived_worktree_previews.get(&key)).is_some_and(|path| {
            self.file_view().is_some_and(|file| file.path == *path)
                || self.preview_loading.in_flight_archive
                || self.preview_loading.requests.iter().any(|request| matches!(&request.source, PreviewSource::Local { path: p, .. } if p == path))
        })
    }

    pub(super) fn close_archived_worktree_preview(&mut self, path: &Path) {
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

    pub(super) fn file_preview_visible(&self) -> bool {
        (self.file_preview_pending() || self.file_view().is_some()) && !self.archived_worktree_in_panel()
    }

    pub(super) fn sync_file_preview(&mut self, cx: &mut Context<Self>) {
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
                        let text = hisyocode_core::project_git::head_file(&project, &relative)?;
                        let path = hisyocode_core::project_files::filesystem_root(&project)?.join(relative);
                        Ok(PreviewTarget::File(LoadedPreview::prepare(file_view::TextFile::from_source(path, Kind::Text, text))))
                    }
                    PreviewSource::Review { project, scope, path, side, snapshot_label } => {
                        let absolute = hisyocode_core::project_files::filesystem_root(&project)?.join(&path);
                        if snapshot_label.is_none() {
                            PreviewTarget::load(&absolute, false)
                        } else {
                            let text = hisyocode_core::project_git::review_snapshot(&project, &scope, &path, side)?;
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
                                        root.apply_file_preview(scope.clone(), preview, line, remote.is_some(), snapshot_label);
                                        None
                                    }
                                    Some(PreviewTarget::Browser(url)) => root.open_html_preview(url).err(),
                                    _ => None,
                                }
                            }
                            Err(error) => Some(error),
                        };
                    }
                    root.sync_file_preview(cx);
                    if archive_preview { root.notify_right_panel(cx); }
                    cx.notify();
                }
            });
        }));
    }

    fn apply_file_preview(&mut self, scope: FileTabScope, loaded: LoadedPreview, line: Option<usize>, remote: bool, snapshot_label: Option<&'static str>) {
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
        let tab = FileTab { preview, state: DocumentState::new(source, draft) };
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

    pub(super) fn show_conversation(&mut self) {
        self.cancel_file_preview();
        if let Some(tabs) = self.file_tabs.get_mut(&self.file_tab_scope()) {
            tabs.select(None);
        }
        self.clear_readonly_selection();
        self.context_menu = None;
        self.focus_composer();
    }

    pub(super) fn close_active_file_tab(&mut self) {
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
            tabs.close(index);
            if closing_active {
                self.reset_file_document_input();
                self.clear_readonly_selection();
                self.context_menu = None;
                self.focus_composer();
            }
        }
    }

    pub(super) fn cycle_file_tabs(&mut self, backwards: bool) {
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

    pub(super) fn render_file_tabs(&self, title: Option<&str>, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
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
                root.ensure_focus(cx).focus(window);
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
                        root.reset_file_document_input();
                        root.clear_readonly_selection();
                        root.context_menu = None;
                        root.focus_composer();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))
                    .on_mouse_up(MouseButton::Middle, cx.listener(move |root, _, window, cx| {
                        root.close_file_tab(index);
                        cx.stop_propagation();
                        root.ensure_focus(cx).focus(window);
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
                            root.ensure_focus(cx).focus(window);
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
        let cwd = hisyocode_core::project_files::filesystem_root(&project).ok()?;
        let path = preview.file.path.strip_prefix(cwd).ok()?.to_path_buf();
        Some((project, path))
    }

    fn comment_at_preview_line(&mut self, index: usize, shift: bool) -> Result<(), String> {
        let preview = self.active_file_preview().cloned().ok_or("ファイルがありません")?;
        let (project, path) = self.preview_comment_path(&preview).ok_or("作業フォルダのファイルがありません")?;
        if index >= preview.lines.index.ranges.len() {
            return Err("指定した行がありません".into());
        }
        self.comment_at_line(project, path, (index + 1) as u32, hisyocode_core::diff_comments::CommentSide::New, shift,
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
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }
                        });
                    })
            })
    }

    pub(super) fn render_file_view(&self, cx: &mut Context<Self>) -> AnyElement {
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
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                };
                let mut cache = ui::file_image_cache(&file.path);
                let resource = file.path.clone().into();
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
                                    picture.occlude()
                                        .debug_selector(|| "file-preview-image".into())
                                        .child(crate::transcript_image::preview_image(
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
                            let widest = preview.text[lines.index.ranges[*widest].clone()].replace('\t', "    ");
                            div().flex_1().min_w_0().child(
                                ui::HorizontalScroll::new(("file-preview-code", fence), theme)
                                    .group(code().child(widest), index == rows.start, index + 1 == rows.end)
                                    .content(code().child(span.file_line(line, line.replace('\t', "    "), Vec::new()))),
                            ).into_any_element()
                        } else {
                            div().flex_1().min_w_0().child(crate::prose::Prose::new(line, Vec::new()).selectable(span)).into_any_element()
                        })
                        .into_any_element()
                })
                .text_size(crate::theme::TEXT_XS).flex_1().w_full().min_h_0().into_any_element()
            }
            Kind::Text | Kind::Html | Kind::Table => {
                let digits = lines.index.ranges.len().to_string().len();
                let syntax = if file.kind == Kind::Text {
                    Syntax::for_path(&file.path)
                } else {
                    None
                };
                let preview = preview.clone();
                let selection = selection.clone();
                let (blame, ai_marks, view) = (blame.clone(), ai_marks.clone(), view.clone());
                let row = move |index: usize| {
                    let lines = &preview.lines;
                    let range = lines.index.ranges.get(index)?.clone();
                    let line = preview.text.get(range.clone())?;
                    let display = line.replace('\t', "    ");
                    let highlight = syntax.map_or_else(Vec::new, |syntax| {
                        syntax.highlights(&display, theme)
                    });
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
                                    format!("{} {}", entry.author, crate::mcp_settings::relative_age(u64::try_from(entry.time).unwrap_or(0)))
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
                            .child(selection.span(range).file_line(line, display, highlight)),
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

fn is_prose(file: &file_view::TextFile) -> bool {
    file.kind == Kind::Html || markdown_path(&file.path)
        || file.path.extension().and_then(|ext| ext.to_str())
            .is_some_and(|ext| ["txt", "rst", "adoc"].iter().any(|known| ext.eq_ignore_ascii_case(known)))
        || file.path.file_name().and_then(|name| name.to_str())
            .is_some_and(|name| ["README", "CHANGELOG", "LICENSE", "COPYING", "NEWS"].iter()
                .any(|known| name.eq_ignore_ascii_case(known)))
}

#[derive(Clone, Copy)]
pub(super) struct Syntax {
    comment: &'static str,
    single_quoted: bool,
    keywords: &'static [&'static str],
}

impl Syntax {
    pub(super) fn for_path(path: &Path) -> Option<Self> {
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

    pub(super) fn highlights(self, line: &str, theme: Theme) -> Vec<(Range<usize>, HighlightStyle)> {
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
mod tests {
    use super::*;

    fn click_preview(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    fn open_document<'a>(
        cx: &'a mut gpui::TestAppContext, dir: &Path, path: &Path,
    ) -> (gpui::Entity<RootView>, &'a mut gpui::VisualTestContext) {
        open_document_at(cx, dir, path, None, None)
    }

    fn open_document_at<'a>(
        cx: &'a mut gpui::TestAppContext,
        dir: &Path,
        path: &Path,
        line: Option<usize>,
        draft_home: Option<&Path>,
    ) -> (gpui::Entity<RootView>, &'a mut gpui::VisualTestContext) {
        let (view, cx) = cx.add_window_view(|window, cx| {
            let mut root = RootView::new();
            if let Some(home) = draft_home {
                root.start_file_draft_store(home, cx);
                super::super::observe_main_window_close(window, cx);
            }
            root.open_folder_path(dir).unwrap();
            root.load_file_view_at(path, line).unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        view.update(cx, |root, cx| root.sync_file_preview(cx));
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        (view, cx)
    }

    #[gpui::test]
    fn file_preview_formatted_documents_select_and_copy(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        for (name, source, selector, expected) in [
            ("report.csv", "Name,Value\nMay,123\n", "file-table-cell-2-2", "Name\tValue\nMay\t123\n"),
            ("report.tsv", "Name\tValue\nMay\t123\n", "file-table-cell-2-2", "Name\tValue\nMay\t123\n"),
            ("report.html", "<head><title>Hidden</title><h1>Report</h1><p>May 123</p>", "file-html", "Report\nMay 123\n"),
        ] {
            let path = folder.path().join(name);
            std::fs::write(&path, source).unwrap();
            let (_, visual) = open_document(cx, folder.path(), &path);
            let bounds = visual.debug_bounds(selector).unwrap();
            let point = bounds.center();
            let open_menu = |visual: &mut gpui::VisualTestContext| {
                let modifiers = gpui::Modifiers::default();
                visual.simulate_mouse_move(point, None, modifiers);
                visual.simulate_mouse_down(point, MouseButton::Right, modifiers);
                visual.simulate_mouse_up(point, MouseButton::Right, modifiers);
                visual.update(crate::ui_diagnostics::draw_for_bounds);
            };
            open_menu(visual);
            click_preview(visual, "text-menu-select-all");
            open_menu(visual);
            click_preview(visual, "text-menu-copy");
            visual.update(|_, cx| {
                assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some(expected), "{name}");
            });
            if selector == "file-table-cell-2-2" {
                let modifiers = gpui::Modifiers::default();
                let start = gpui::point(bounds.left() + px(1.), point.y);
                visual.simulate_mouse_move(start, None, modifiers);
                visual.simulate_mouse_down(start, MouseButton::Left, modifiers);
                visual.simulate_mouse_move(point, MouseButton::Left, modifiers);
                visual.simulate_mouse_up(point, MouseButton::Left, modifiers);
                visual.update(crate::ui_diagnostics::draw_for_bounds);
                open_menu(visual);
                click_preview(visual, "text-menu-copy");
                visual.update(|_, cx| {
                    assert_eq!(cx.read_from_clipboard().and_then(|item| item.text()).as_deref(), Some("123"), "{name}");
                });
            }
        }
    }

    #[gpui::test]
    fn wide_file_previews_scroll_sideways(cx: &mut gpui::TestAppContext) {
        use crate::ui::scroll_tests::{assert_bar_row_drags, assert_scrolls_sideways};
        let folder = tempfile::tempdir().unwrap();
        let wide = "wide_value ".repeat(60);
        for (name, source, ids) in [
            ("code.rs", format!("fn main() {{}}\n// {wide}\n"), &[][..]),
            ("table.csv", format!("{}\n{}\n", vec!["列"; 30].join(","), vec!["値"; 30].join(",")), &[]),
            ("page.html", format!("<h1>表</h1><table><tr>{0}</tr><tr>{0}</tr></table><pre>{wide}</pre>", "<td>値</td>".repeat(20)),
                &["file-html-scroll-1", "file-html-scroll-3"]),
        ] {
            let path = folder.path().join(name);
            std::fs::write(&path, source).unwrap();
            let (_, cx) = open_document_at(cx, folder.path(), &path, (name == "code.rs").then_some(2), None);
            for id in ids {
                assert_scrolls_sideways(cx, id, 0);
            }
            match name {
                "code.rs" => assert_bar_row_drags(cx, "file-code", "file-preview-target", "file-preview-target"),
                "table.csv" => assert_bar_row_drags(cx, "file-table-bar", "file-table-line-1", "file-table-cell-1-30"),
                _ => {}
            }
        }
    }

    #[gpui::test]
    fn fenced_lines_in_a_prose_preview_scroll_together(cx: &mut gpui::TestAppContext) {
        use crate::ui::scroll_tests::{assert_scrolls_sideways, draw};
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("notes.md");
        std::fs::write(&path, format!("説明\n```sh\nshort\n{}\n```\n続き\n", "long-argument ".repeat(60))).unwrap();
        let (_, cx) = open_document(cx, folder.path(), &path);
        if cx.debug_bounds("file-markdown").is_some() {
            click_preview(cx, "file-toggle-source");
        }
        draw(cx);
        assert_scrolls_sideways(cx, "file-preview-code-0", 0);
    }

    #[gpui::test]
    fn file_preview_csv_table_and_position_request(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("report.csv");
        std::fs::write(&path, "Month,Revenue\nMay,123\nJune,456\n").unwrap();
        let (view, cx) = open_document(cx, folder.path(), &path);
        assert!(cx.debug_bounds("file-table").is_some());
        assert!(cx.debug_bounds("file-table-cell-1-2").is_some());
        click_preview(cx, "file-toggle-source");
        assert!(cx.debug_bounds("file-preview-text").is_some());
        click_preview(cx, "file-toggle-source");
        view.update(cx, |root, _| {
            root.composer.draft = "Existing draft".into();
            root.fill.prefs.language = hisyocode_core::ui_prefs::UiLanguage::Ja;
        });
        click_preview(cx, "file-table-cell-3-2");
        cx.simulate_input("Update the forecast");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click_preview(cx, "file-revision-insert");
        view.update(cx, |root, _| {
            assert!(root.file_view().is_none());
            assert_eq!(root.focus, super::super::Focus::Composer);
            let draft = &root.composer.draft;
            assert!(draft.starts_with("Existing draft\n\n"));
            assert!(draft.contains("report.csv 3行目・2列目 (Revenue)"), "{draft}");
            assert!(draft.contains("> 456"));
            assert!(draft.contains("Update the forecast"));
        });
    }

    #[gpui::test]
    fn file_preview_table_line_requests_the_whole_source_record(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("forecast.csv");
        std::fs::write(&path, "Month,Revenue\r\nMay,\"first\r\nsecond\"\r\nJune,456\r\n").unwrap();
        let (view, cx) = open_document(cx, folder.path(), &path);
        click_preview(cx, "file-table-line-2");
        cx.simulate_input("Review the row");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click_preview(cx, "file-revision-insert");
        view.read_with(cx, |root, _| {
            let draft = &root.composer.draft;
            assert!(draft.contains("forecast.csv:2"), "{draft}");
            assert!(draft.contains("> May,\"first\n> second\""), "{draft}");
            assert!(!draft.contains("June"), "{draft}");
            assert!(draft.contains("Review the row"));
        });
    }

    #[gpui::test]
    fn file_preview_arrow_keys_keep_composer_history_out_of_document_fields(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("note.txt");
        std::fs::write(&path, "first\nlast").unwrap();
        let (view, cx) = open_document(cx, folder.path(), &path);
        let check_arrows = |cx: &mut gpui::VisualTestContext, field, text| {
            view.update(cx, |root, _| {
                root.composer.set_draft("a sent prompt longer than either document field");
                root.composer.take_sent().unwrap();
                root.composer.set_draft("unsent composer");
            });
            cx.simulate_keystrokes("ctrl-home up");
            view.update(cx, |root, _| {
                assert_eq!(root.composer.draft, "unsent composer");
                assert_eq!(root.file_document_text(field), text);
                assert!(root.composer.recall_previous());
            });
            cx.simulate_keystrokes("ctrl-end down");
            view.read_with(cx, |root, _| {
                assert_eq!(root.composer.draft, "a sent prompt longer than either document field");
                assert_eq!(root.file_document_text(field), text);
            });
        };
        click_preview(cx, "file-edit");
        check_arrows(cx, super::super::InputField::FileEditor, "first\nlast");
        click_preview(cx, "file-cancel-edit");
        click_preview(cx, "file-revision-line-1");
        cx.simulate_input("top");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("bottom");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        check_arrows(cx, super::super::InputField::FileRevision, "top\nbottom");
    }

    #[gpui::test]
    fn file_preview_crlf_editor_saves_csv_without_splitting_rows(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("report.csv");
        std::fs::write(&path, "Name,Notes\r\nMay,old\r\n").unwrap();
        let (view, cx) = open_document(cx, folder.path(), &path);
        click_preview(cx, "file-edit");
        view.read_with(cx, |root, _| {
            assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "Name,Notes\nMay,old\n");
        });
        cx.simulate_keystrokes("ctrl-home down home ctrl-shift-end");
        cx.write_to_clipboard(gpui::ClipboardItem::new_string("May,\"first\"\r\nJune,last\r\n".into()));
        cx.simulate_keystrokes("ctrl-v ctrl-home down end left enter");
        cx.simulate_input("second!");
        cx.simulate_keystrokes("backspace ctrl-s");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert_eq!(saved, "Name,Notes\r\nMay,\"first\r\nsecond\"\r\nJune,last\r\n");
        let table = file_view::Table::parse(&path, &saved).unwrap();
        assert_eq!(table.rows.len(), 2);
        assert_eq!(table.rows[0].cells, ["May", "first\r\nsecond"]);
        assert_eq!(table.rows[1].line, 4);
        assert!(cx.debug_bounds("file-table-cell-4-2").is_some());
    }

    #[gpui::test]
    fn file_preview_saves_mixed_line_endings(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("mixed.txt");
        std::fs::write(&path, b"a\r\nb\n").unwrap();
        let (_, cx) = open_document(cx, folder.path(), &path);
        click_preview(cx, "file-edit");
        cx.simulate_keystrokes("ctrl-home shift-end");
        cx.simulate_input("A");
        cx.simulate_keystrokes("ctrl-s");
        assert_eq!(std::fs::read(&path).unwrap(), b"A\r\nb\n");

        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click_preview(cx, "file-edit");
        cx.simulate_keystrokes("ctrl-home end delete ctrl-s");
        assert_eq!(std::fs::read(&path).unwrap(), b"Ab\n");
    }

    #[gpui::test]
    fn file_preview_restores_only_the_current_threads_draft_and_keeps_palette_focus(cx: &mut gpui::TestAppContext) {
        use super::super::{tests::session, Focus, InputField};
        use hisyocode_core::session::TurnStatus;

        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("note.txt");
        std::fs::write(&path, "base").unwrap();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut root = RootView::with_sessions(vec![
                session("file-draft-a", "A", TurnStatus::Completed),
                session("file-draft-b", "B", TurnStatus::Completed),
            ]);
            root.start_file_draft_store(folder.path(), cx);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        let open = |cx: &mut gpui::VisualTestContext, index| {
            view.update(cx, |root, cx| {
                root.select_key(&ThreadKey::of(&root.list.sessions[index]));
                root.load_file_view(&path).unwrap();
                root.sync_file_preview(cx);
            });
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };
        for (index, draft) in [(0, "draft A"), (1, "draft B")] {
            open(cx, index);
            click_preview(cx, "file-edit");
            cx.simulate_keystrokes("ctrl-a");
            cx.simulate_input(draft);
        }
        open(cx, 0);
        click_preview(cx, "file-cancel-edit");
        click_preview(cx, "file-discard-edit");
        view.update(cx, |root, cx| {
            assert!(root.file_drafts.load(&root.file_tab_scope(), root.file_view().unwrap().path.as_path()).is_none());
            let key = ThreadKey::of(&root.list.sessions[1]);
            root.file_tabs.remove(&FileTabScope::Thread(key.clone()));
            root.select_key(&key);
            root.palette.begin(false);
            root.palette.argument = Some(("file.open", "ファイルを開く"));
            root.palette.edit_query(path.display().to_string());
            root.focus = Focus::Palette;
            root.open_file_from_palette().unwrap();
            root.sync_file_preview(cx);
        });
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            assert!(!root.palette.open);
            assert_eq!(root.focus, Focus::FileDocument);
            assert_eq!(root.file_document_text(InputField::FileEditor), "draft B");
        });
        cx.simulate_input("!");
        view.read_with(cx, |root, _| assert!(root.file_document_text(InputField::FileEditor).contains('!')));
    }

    #[gpui::test]
    fn file_preview_restores_drafts_after_close_and_quit_and_clears_them(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("note.txt");
        std::fs::write(&path, "base\r\n").unwrap();
        let path = hisyocode_core::checkpoint::strip_verbatim(path.canonicalize().unwrap());
        let home = folder.path();
        {
            let (view, visual) = open_document_at(cx, home, &path, None, Some(home));
            click_preview(visual, "file-edit");
            visual.simulate_keystrokes("ctrl-a");
            visual.simulate_input("close draft");
            let key = view.read_with(visual, |root, _| root.file_tab_scope().draft_key());
            assert!(file_view::FileDraft::load(home, &key, &path).unwrap().is_none());
            assert!(visual.simulate_close());
            visual.update(|window, _| window.remove_window());
        }
        {
            let (view, visual) = open_document_at(cx, home, &path, None, Some(home));
            assert!(visual.debug_bounds("file-editor").is_some());
            view.read_with(visual, |root, _| {
                assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "close draft");
            });
            click_preview(visual, "file-save");
            assert_eq!(std::fs::read(&path).unwrap(), b"close draft");
            let key = view.read_with(visual, |root, _| root.file_tab_scope().draft_key());
            assert!(file_view::FileDraft::load(home, &key, &path).unwrap().is_none());
            click_preview(visual, "file-edit");
            visual.simulate_keystrokes("ctrl-a");
            visual.simulate_input("quit draft");
        }
        cx.update(|app| app.shutdown());
        // Restore against the original base even when the disk copy changed while closed.
        std::fs::write(&path, "external").unwrap();
        {
            let (view, visual) = open_document_at(cx, home, &path, None, Some(home));
            assert!(visual.debug_bounds("file-editor").is_some());
            view.read_with(visual, |root, _| {
                assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "quit draft");
            });
            click_preview(visual, "file-save");
            assert!(visual.debug_bounds("file-reload").is_some());
            assert_eq!(std::fs::read(&path).unwrap(), b"external");
            click_preview(visual, "file-cancel-edit");
            click_preview(visual, "file-discard-edit");
            let key = view.read_with(visual, |root, _| root.file_tab_scope().draft_key());
            assert!(file_view::FileDraft::load(home, &key, &path).unwrap().is_none());
        }
        let (_, visual) = open_document_at(cx, home, &path, None, Some(home));
        assert!(visual.debug_bounds("file-editor").is_none());
        assert!(visual.debug_bounds("file-edit").is_some());
    }

    #[gpui::test]
    fn file_preview_zip_list_entry_and_return(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("archive.zip");
        // Deflated folder/data.csv with one header and one data row.
        let zip = b"\
            \x50\x4b\x03\x04\x14\x00\x00\x00\x08\x00\x00\x00\x21\x00\xe6\x69\
            \x9e\x81\x18\x00\x00\x00\x16\x00\x00\x00\x0f\x00\x00\x00\x66\x6f\
            \x6c\x64\x65\x72\x2f\x64\x61\x74\x61\x2e\x63\x73\x76\xf3\x4b\xcc\
            \x4d\xd5\x09\x4b\xcc\x29\x4d\xe5\x8a\xca\x2c\x50\x28\xca\x2f\xd7\
            \x31\x31\xe2\x02\x00\x50\x4b\x01\x02\x14\x03\x14\x00\x00\x00\x08\
            \x00\x00\x00\x21\x00\xe6\x69\x9e\x81\x18\x00\x00\x00\x16\x00\x00\
            \x00\x0f\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x00\x80\x01\x00\
            \x00\x00\x00\x66\x6f\x6c\x64\x65\x72\x2f\x64\x61\x74\x61\x2e\x63\
            \x73\x76\x50\x4b\x05\x06\x00\x00\x00\x00\x01\x00\x01\x00\x3d\x00\
            \x00\x00\x45\x00\x00\x00\x00\x00\
        ";
        std::fs::write(&path, zip).unwrap();
        let (view, cx) = open_document_at(cx, folder.path(), &path, Some(4), None);
        assert!(cx.debug_bounds("file-archive-list").is_some());
        click_preview(cx, "file-archive-row-0");
        assert!(cx.debug_bounds("file-archive-entry").is_some());
        assert!(cx.debug_bounds("file-table-cell-2-2").is_some());
        assert!(cx.debug_bounds("file-edit").is_none());
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1);
        click_preview(cx, "file-archive-back");
        assert!(cx.debug_bounds("file-archive-list").is_some());
        click_preview(cx, "file-archive-row-0");
        click_preview(cx, "file-archive-revision");
        cx.simulate_input("Update the archive data");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click_preview(cx, "file-revision-insert");
        view.update(cx, |root, _| {
            assert!(root.composer.draft.contains("archive.zip / folder/data.csv"));
            assert!(root.composer.draft.contains("> Zip row,42"));
        });
    }

    #[gpui::test]
    fn file_preview_edit_save_refresh_and_protect_external_changes(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("note.txt");
        std::fs::write(&path, "first\nsecond").unwrap();
        let (view, cx) = open_document(cx, folder.path(), &path);
        std::fs::write(&path, "fresh\nsecond").unwrap();
        click_preview(cx, "file-edit");
        assert!(cx.debug_bounds("file-editor").is_some());
        view.read_with(cx, |root, _| {
            assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "fresh\nsecond");
            assert_eq!(root.file_view().unwrap().source_text(), "fresh\nsecond");
        });
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("changed");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("saved line");
        cx.simulate_keystrokes("ctrl-s");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "changed\nsaved line");
        assert!(cx.debug_bounds("file-preview-text").is_some());
        view.update(cx, |root, _| assert_eq!(root.file_view().unwrap().text, "changed\nsaved line"));

        click_preview(cx, "file-edit");
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("unsaved draft");
        std::fs::write(&path, "external write").unwrap();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click_preview(cx, "file-save");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "external write");
        view.update(cx, |root, _| {
            assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "unsaved draft");
            assert_eq!(root.file_view().unwrap().text, "changed\nsaved line");
        });
        click_preview(cx, "file-reload");
        click_preview(cx, "file-keep-edit");
        view.update(cx, |root, _| {
            assert_eq!(root.file_document_text(super::super::InputField::FileEditor), "unsaved draft");
        });
        click_preview(cx, "file-reload");
        click_preview(cx, "file-discard-edit");
        view.update(cx, |root, _| assert_eq!(root.file_view().unwrap().text, "external write"));
        click_preview(cx, "file-revision-line-1");
        cx.simulate_input("Fix the first line");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click_preview(cx, "file-revision-insert");
        view.update(cx, |root, _| {
            assert!(root.composer.draft.contains("note.txt:1"));
            assert!(root.composer.draft.contains("> external write"));
        });
    }

    #[gpui::test]
    fn file_preview_pdf_page_navigation_and_request(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("paper.pdf");
        let apply = |root: &mut RootView, pages| {
            let file = file_view::TextFile::from_source(path.clone(), Kind::Pdf, String::new());
            let mut loaded = LoadedPreview::prepare(file);
            loaded.document = Document::Pdf(pages);
            root.apply_file_preview(root.file_tab_scope(), loaded, Some(4), false, None);
        };
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.open_folder_path(folder.path()).unwrap();
            apply(&mut root, Vec::new());
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("file-open-external").is_some());
        assert!(cx.debug_bounds("file-pdf-next").is_none());
        view.update(cx, |root, cx| {
            apply(root, vec![document::Page::Text("Abstract".into()), document::Page::Text("Conclusion".into())]);
            root.fill.prefs.language = hisyocode_core::ui_prefs::UiLanguage::En;
            cx.notify();
        });
        view.update(cx, |root, cx| {
            apply(root, vec![document::Page::Text(format!("{}\n{}", "wide ".repeat(300), "行\n".repeat(200))), document::Page::Text("Conclusion".into())]);
            cx.notify();
        });
        crate::ui::scroll_tests::assert_scrolls_sideways(cx, "file-pdf-text-0", 0);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click_preview(cx, "file-pdf-next");
        click_preview(cx, "file-pdf-revision");
        cx.simulate_input("Update the conclusion");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click_preview(cx, "file-revision-insert");
        view.update(cx, |root, _| {
            assert!(root.composer.draft.contains("paper.pdf (page 2)"));
            assert!(root.composer.draft.contains("> Conclusion"));
            assert!(root.composer.draft.contains("Update the conclusion"));
        });
    }

    #[gpui::test]
    fn file_preview_markdown_and_html_switch_to_source(cx: &mut gpui::TestAppContext) {
        let folder = tempfile::tempdir().unwrap();
        let markdown = folder.path().join("guide.md");
        let html = folder.path().join("guide.html");
        std::fs::write(&markdown, "# Heading\n\n- Item\n").unwrap();
        std::fs::write(&html, "<h1>Heading</h1><ul><li>Item</li></ul>").unwrap();
        let (view, cx) = open_document(cx, folder.path(), &markdown);
        assert!(cx.debug_bounds("file-markdown").is_some());
        click_preview(cx, "file-toggle-source");
        assert!(cx.debug_bounds("file-preview-text").is_some());
        view.update(cx, |root, cx| {
            root.load_file_view_at(&html, None).unwrap();
            root.sync_file_preview(cx);
        });
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("file-html").is_some());
        assert!(cx.debug_bounds("file-open-external").is_some());
        click_preview(cx, "file-toggle-source");
        assert!(cx.debug_bounds("file-preview-text").is_some());
        click_preview(cx, "file-edit");
        view.update(cx, |root, _| {
            assert_eq!(root.file_document_text(super::super::InputField::FileEditor),
                "<h1>Heading</h1><ul><li>Item</li></ul>");
        });
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("<h1>Updated</h1>");
        cx.simulate_keystrokes("ctrl-s");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(std::fs::read_to_string(&html).unwrap(), "<h1>Updated</h1>");
        view.update(cx, |root, _| {
            let file = root.file_view().unwrap();
            assert_eq!(file.text, "Updated");
            assert_eq!(file.source_text(), "<h1>Updated</h1>");
        });

    }

    #[gpui::test]
    fn file_preview_diff_comment_click_and_shift_save(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::diff_comments::{self, CommentSide};

        let home = tempfile::tempdir().unwrap();
        let cwd = hisyocode_core::checkpoint::strip_verbatim(home.path().canonicalize().unwrap());
        let path = cwd.join("example.rs");
        std::fs::write(&path, "first\nsecond\nthird\n").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.term_base = Some(cwd.clone());
            root.open_folder_path(&cwd).unwrap();
            root.load_file_view(&path).unwrap();
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        view.update(cx, |root, cx| root.sync_file_preview(cx));
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector, shift| {
            let row = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}"));
            cx.simulate_click(row.center(), gpui::Modifiers { shift, ..Default::default() });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };
        click(cx, "file-comment-line-3", false);
        view.update(cx, |root, _| {
            assert_eq!(root.palette.argument_hint.as_deref(), Some("example.rs:3 へコメント"));
            root.palette.query = "単一行".into();
            root.dispatch("diff.comment").unwrap();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click(cx, "file-comment-line-1", true);
        view.update(cx, |root, _| {
            assert_eq!(root.palette.argument_hint.as_deref(), Some("example.rs:1-3 へコメント"));
            root.palette.query = "範囲".into();
            root.dispatch("diff.comment").unwrap();
        });
        let comments = diff_comments::list(&cwd, &cwd);
        assert_eq!(comments.len(), 2);
        let single = &comments[0];
        assert_eq!((single.line, single.end_line, single.side, single.excerpt.as_deref()),
            (3, None, Some(CommentSide::New), Some("third")));
        let range = &comments[1];
        assert_eq!((range.line, range.end_line, range.excerpt.as_deref()), (1, Some(3), Some("first\nsecond\nthird")));
    }

    #[gpui::test]
    fn image_preview_closes_from_the_margin_and_image_close_button(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("wide.png");
        image::RgbImage::new(400, 100).save(&path).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| RootView::new());
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));

        let open = |cx: &mut gpui::VisualTestContext, path: &Path| {
            view.update(cx, |root, cx| {
                root.load_file_view(path).unwrap();
                root.sync_file_preview(cx);
            });
            for _ in 0..3 {
                cx.run_until_parked();
                cx.update(crate::ui_diagnostics::draw_for_bounds);
            }
        };
        let open_tabs = |cx: &gpui::VisualTestContext| {
            view.read_with(cx, |root, _| root.file_tabs[&root.file_tab_scope()].files.len())
        };

        open(cx, &path);
        let area = cx.debug_bounds("file-preview-image-area").unwrap();
        let image = cx.debug_bounds("file-preview-image").unwrap();
        let close = cx.debug_bounds("file-preview-image-close").unwrap();
        assert!(image.contains(&close.center()));
        assert!(close.center().x > image.center().x && close.center().y < image.center().y);
        cx.simulate_click(image.center(), gpui::Modifiers::default());
        assert_eq!(open_tabs(cx), 1);

        let margin = gpui::point(area.center().x, (area.top() + image.top()) / 2.);
        assert!(area.contains(&margin) && !image.contains(&margin));
        cx.simulate_click(margin, gpui::Modifiers::default());
        assert_eq!(open_tabs(cx), 0);

        open(cx, &path);
        let close = cx.debug_bounds("file-preview-image-close").unwrap().center();
        cx.simulate_click(close, gpui::Modifiers::default());
        assert_eq!(open_tabs(cx), 0);

        let second = dir.path().join("second.png");
        std::fs::copy(&path, &second).unwrap();
        let second = hisyocode_core::checkpoint::strip_verbatim(second.canonicalize().unwrap());
        open(cx, &path);
        cx.simulate_mouse_down(margin, MouseButton::Left, gpui::Modifiers::default());
        open(cx, &second);
        cx.simulate_mouse_up(margin, MouseButton::Left, gpui::Modifiers::default());
        assert_eq!(open_tabs(cx), 2);
        assert!(view.read_with(cx, |root, _| root.file_view().unwrap().path == second));
    }

    #[gpui::test]
    fn file_tabs_switch_and_close_without_losing_the_conversation(cx: &mut gpui::TestAppContext) {
        use super::super::right_panel::PanelTab;
        use super::super::tests::{session, temp_home};
        use hisyocode_core::{session::TurnStatus, threads::ThreadKey};

        let dir = temp_home("file-tabs");
        std::fs::create_dir_all(&dir).unwrap();
        let first = dir.join("one.txt");
        let second = dir.join("two.rs");
        std::fs::write(&first, "first file").unwrap();
        std::fs::write(&second, "fn second() {}").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut first_thread = session("file-tabs-one", "最初の会話", TurnStatus::Completed);
            first_thread.cwd = Some(dir.clone());
            let second_thread = session("file-tabs-two", "別の会話", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![first_thread, second_thread]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Files);
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            let position = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(position, gpui::Modifiers::default());
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };
        let active = |cx: &gpui::VisualTestContext| {
            view.read_with(cx, |root, _| root.file_view().map(|file| file.path.clone()))
        };
        let open_tabs = |cx: &gpui::VisualTestContext| {
            view.read_with(cx, |root, _| {
                root.file_tabs.get(&root.file_tab_scope()).map_or(0, |tabs| tabs.files.len())
            })
        };

        let initial_detail = cx.debug_bounds("detail").unwrap();
        assert!(cx.debug_bounds("conversation-tab").is_none());
        assert_eq!(open_tabs(cx), 0);
        click(cx, "project-file-0");
        assert_eq!(active(cx).as_ref(), Some(&first));
        assert!(cx.debug_bounds("file-tab-0").is_some());
        assert!(cx.debug_bounds("file-view").is_some());
        assert!(cx.debug_bounds("composer.citePreview").is_some());
        assert!(cx.debug_bounds("file.openEditor").is_some());
        assert_eq!(open_tabs(cx), 1);

        cx.simulate_resize(gpui::size(px(1300.), px(800.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click(cx, "conversation-tab");
        assert!(active(cx).is_none());
        let restored_detail = cx.debug_bounds("detail").unwrap();
        assert!(restored_detail.size.width > initial_detail.size.width);
        assert!(cx.debug_bounds("composer").is_some());
        assert!(cx.debug_bounds("file-tab-0").is_some());
        click(cx, "file-tab-0");
        assert_eq!(active(cx).as_ref(), Some(&first));

        cx.simulate_keystrokes("escape");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(active(cx).is_none());
        assert_eq!(open_tabs(cx), 1);

        cx.simulate_keystrokes("ctrl-tab");
        assert_eq!(active(cx).as_ref(), Some(&first));
        cx.simulate_keystrokes("ctrl-w");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(active(cx).is_none());
        assert_eq!(open_tabs(cx), 0);
        assert_eq!(cx.debug_bounds("detail").unwrap().top(), initial_detail.top());

        click(cx, "project-file-0");
        click(cx, "project-file-1");
        click(cx, "project-file-1");
        assert_eq!(active(cx).as_ref(), Some(&second));
        assert!(cx.debug_bounds("file-tab-1").is_some());
        assert_eq!(open_tabs(cx), 2);
        cx.simulate_keystrokes("escape");
        assert!(active(cx).is_none());
        cx.simulate_keystrokes("ctrl-shift-tab");
        assert_eq!(active(cx).as_ref(), Some(&second));

        for index in [1, 0] {
            view.update(cx, |root, cx| {
                root.select_key(&ThreadKey::of(&root.list.sessions[index]));
                cx.notify();
            });
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            if index == 1 {
                assert!(active(cx).is_none());
                assert_eq!(open_tabs(cx), 0);
            }
        }
        assert_eq!(active(cx).as_ref(), Some(&second));
        assert!(cx.debug_bounds("file-tab-1").is_some());

        let position = cx.debug_bounds("file-tab-0").unwrap().center();
        cx.simulate_mouse_down(position, MouseButton::Middle, gpui::Modifiers::default());
        cx.simulate_mouse_up(position, MouseButton::Middle, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(active(cx).as_ref(), Some(&second));
        assert_eq!(open_tabs(cx), 1);

        let position = cx.debug_bounds("file-tab-0").unwrap().center();
        cx.simulate_event(gpui::MouseMoveEvent { position, ..Default::default() });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click(cx, "file-tab-close-0");
        assert!(active(cx).is_none());
        assert_eq!(open_tabs(cx), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[gpui::test]
    fn preview_loads_tabs_in_order_and_cancels_obsolete_line_jump(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let first = home.path().join("first.txt");
        let second = home.path().join("second.rs");
        std::fs::write(&first, "one\ntwo").unwrap();
        std::fs::write(&second, "one\ntwo").unwrap();
        let view = cx.new(|_| RootView::new());
        view.update(cx, |root, cx| {
            root.load_file_view(&first).unwrap();
            root.load_file_view_at(&second, Some(2)).unwrap();
            root.sync_file_preview(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            let tabs = &root.file_tabs[&root.file_tab_scope()];
            assert_eq!(tabs.files[0].file.path, first);
            assert_eq!(tabs.files[1].file.path, second);
            assert_eq!(root.active_file_preview().unwrap().lines.target, Some(1));
            root.load_file_view_at(&first, Some(2)).unwrap();
            root.sync_file_preview(cx);
            root.show_conversation();
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert!(root.file_view().is_none());
            let tabs = &root.file_tabs[&root.file_tab_scope()];
            assert!(tabs.files[0].lines.target.is_none());
            root.load_file_view(&home.path().join("missing.txt")).unwrap();
            root.sync_file_preview(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, _| {
            assert_eq!(root.last_error.as_deref(), Some("ファイルがありません"));
            assert_eq!(root.file_tabs[&root.file_tab_scope()].files.len(), 2);
        });
    }

    #[gpui::test]
    fn remote_files_browse_and_jump_to_the_linked_line(cx: &mut gpui::TestAppContext) {
        use super::super::right_panel::PanelTab;
        use hisyocode_core::agent::{location::Location, FakeAdapter, FakeScript, ProviderId, StartParams, Supervisor};
        use hisyocode_core::links::{self, Remote};
        use hisyocode_server::{backend::MemoryBackend, pairing::OsIssuer, ws::Server};

        let base = tempfile::tempdir().unwrap();
        let project = base.path().join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        let file = project.join("src/hello.rs");
        let contents = "fn main() {\n    println!(\"remote\");\n}\n";
        std::fs::write(&file, contents).unwrap();
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("remote-files-ui")))]);
        let thread = supervisor.start(&ProviderId("fake".into()), StartParams {
            project: None,
            cwd: project.clone(), additional_folders: Vec::new(), model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised, initial_prompt: None,
            resume_native_id: None, fork_from_native_id: None, effort: None, location: Location::Native,
            side_session: false,
            account_profile: None, service_tier: None,
        }).unwrap();
        let mut server = Server::bind(
            ([127, 0, 0, 1], 0).into(), OsIssuer, MemoryBackend::with_supervisor(supervisor),
            Arc::new(std::time::SystemTime::now),
        ).unwrap();
        let (id, token) = {
            let _links = crate::remote::LINK_FIXTURES.lock().unwrap();
            links::issue("remote files UI").unwrap()
        };
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(Vec::new());
            root.set_remotes(vec![Remote {
                id: id.clone(), name: "remote".into(), token, origin: format!("http://{}", server.local_addr()),
                routes: Vec::new(),
            }]);
            root.new_thread.open = true;
            root.new_thread.remote = Some(id.clone());
            root.start_folder_picker(base.path().display().to_string());
            root
        });
        view.update(cx, |root, cx| root.sync_folder_browser(cx));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            for key in ["down", "down", "right"] {
                assert!(root.composer_menu_key(key));
            }
            root.sync_folder_browser(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert!(root.composer_menu_key("enter"));
            assert_eq!(
                Path::new(&root.new_thread.cwd).canonicalize().ok(),
                Some(project.canonicalize().unwrap()),
                "folder picker path={:?}", root.new_thread.cwd,
            );
            root.select_remote(id.clone(), thread);
            root.show_panel_tab(PanelTab::Files);
            root.sync_project_files(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.project_files_key("right").unwrap().unwrap();
            root.sync_project_files(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.project_files_key("down").unwrap().unwrap();
            root.project_files_key("enter").unwrap().unwrap();
            root.sync_file_preview(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert!(root.remote_file_preview());
            assert_eq!(root.file_view().unwrap().text, contents);
            root.show_conversation();
            root.open_transcript_file("src/hello.rs", Some(2), None, &Location::Native).unwrap();
            root.sync_file_preview(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let preview = root.active_file_preview().unwrap();
            assert_eq!(preview.file.path.canonicalize().unwrap(), file.canonicalize().unwrap());
            assert_eq!(preview.lines.target, Some(1));
            assert_eq!(root.file_tabs[&root.file_tab_scope()].files.len(), 1);
        });
        server.shutdown();
        let _links = crate::remote::LINK_FIXTURES.lock().unwrap();
        links::revoke(&id).unwrap();
    }

    #[test]
    fn compare_folder_is_a_directory_target_not_a_failed_file_preview() {
        let temp = tempfile::tempdir().unwrap();
        let folder = temp.path().join("compare");
        std::fs::create_dir(&folder).unwrap();
        let file = folder.join("before-after.jpg");
        std::fs::write(&file, b"stub image").unwrap();
        assert!(matches!(PreviewTarget::load(&folder, true), Ok(PreviewTarget::Directory(path))
            if path == hisyocode_core::checkpoint::strip_verbatim(folder.canonicalize().unwrap())));
        assert!(matches!(PreviewTarget::load(&file, true), Ok(PreviewTarget::File(preview))
            if preview.file.kind == Kind::Image));
    }

    #[test]
    fn large_audio_is_an_external_target() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("audio.m4a");
        std::fs::File::create(&file).unwrap().set_len(file_view::MAX_BYTES + 1).unwrap();
        assert!(matches!(PreviewTarget::load(&file, true), Ok(PreviewTarget::External(path))
            if path == hisyocode_core::checkpoint::strip_verbatim(file.canonicalize().unwrap())));
    }

    #[gpui::test]
    fn draft_preview_resolves_on_load_and_stays_with_its_pc_and_distro(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("notes.txt");
        let view = cx.new(|_| RootView::new());
        view.update(cx, |root, cx| {
            root.new_thread.open = true;
            root.new_thread.cwd = dir.path().to_string_lossy().into_owned();
            root.open_transcript_file("notes.txt", None, Some(dir.path()), &super::super::Location::Native).unwrap();
            std::fs::write(&path, "local").unwrap();
            root.sync_file_preview(cx);
        });
        cx.run_until_parked();
        view.update(cx, |root, _| {
            assert_eq!(root.file_view().unwrap().text, "local");
            root.new_thread.remote = Some("other".into());
            assert!(root.file_view().is_none());
            root.new_thread.remote = None;
            root.new_thread.location = super::super::Location::Wsl { distro: "Ubuntu".into() };
            assert!(root.file_view().is_none());
            let ubuntu = root.file_tab_scope();
            root.new_thread.location = super::super::Location::Wsl { distro: "Debian".into() };
            assert!(root.file_tab_scope() != ubuntu);
            root.new_thread.location = super::super::Location::Native;
            assert_eq!(root.file_view().unwrap().path, hisyocode_core::checkpoint::strip_verbatim(path.canonicalize().unwrap()));
        });
    }

    #[test]
    fn japanese_markdown_lines_wrap_outside_code_fences() {
        let text = "日本語の文章
````text
日本語のコード
```
まだコード
````
続きの文章";
        let lines = LineIndex::new(text, true);
        assert_eq!(lines.fenced, [None, Some(0), Some(0), Some(0), Some(0), Some(0), None]);
        assert_eq!((lines.fences[0].lines.clone(), lines.fences[0].widest), (1..6, 2));
        assert_eq!(&text[lines.ranges[0].clone()], "日本語の文章");
        assert_eq!(&text[lines.ranges[6].clone()], "続きの文章");
    }
}
