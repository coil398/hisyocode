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

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum FileTabScope {
    Thread(ThreadKey),
    Draft { remote: Option<String>, distro: Option<String>, cwd: String },
    Plugin(String),
    Unselected,
}

#[derive(Default)]
pub(super) struct FileTabs {
    files: Vec<Rc<FilePreview>>,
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

struct FilePreview {
    remote: bool,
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
    fenced: Vec<bool>,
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
            index.fenced.push(fence.is_some() || marker.is_some());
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
                index.widest = index.ranges.len();
                max_width = width;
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
    Local(PathBuf),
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
    file: file_view::TextFile,
    text: Arc<str>,
    index: LineIndex,
}

enum PreviewTarget {
    File(LoadedPreview),
    Directory(PathBuf),
}

impl PreviewTarget {
    fn load(path: &Path) -> Result<Self, String> {
        let _span = hisyocode_core::dlog::slow("file_preview.load");
        let path = path.canonicalize().map_err(|err| match err.kind() {
            std::io::ErrorKind::NotFound => "ファイルがありません",
            _ => "ファイルを開けません",
        })?;
        let path = hisyocode_core::checkpoint::strip_verbatim(path);
        if path.is_dir() {
            return Ok(Self::Directory(path));
        }
        file_view::load(&path).map(|file| Self::File(LoadedPreview::prepare(file)))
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
        Ok(Self::File(LoadedPreview::prepare(file_view::TextFile { path: path.to_owned(), text, kind: Kind::Text })))
    }
}

impl LoadedPreview {
    fn prepare(file: file_view::TextFile) -> Self {
        let text = Arc::from(file.text.as_str());
        let index = LineIndex::new(&text, markdown_path(&file.path));
        Self { file, text, index }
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
        tabs.active.map(|index| &tabs.files[index])
    }

    /// 選択中のファイル。会話タブを表示している間は空。
    pub fn file_view(&self) -> Option<&file_view::TextFile> {
        self.active_file_preview().map(|preview| &preview.file)
    }

    pub(crate) fn remote_file_preview(&self) -> bool {
        self.active_file_preview().is_some_and(|preview| preview.remote)
    }

    pub(crate) fn load_file_view(&mut self, path: &Path) -> Result<(), String> {
        self.load_file_view_at(path, None)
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
        self.load_file_view_at(&path, line)
    }

    pub(super) fn load_file_view_at(&mut self, path: &Path, line: Option<usize>) -> Result<(), String> {
        let path = std::path::absolute(path).map_err(|err| err.to_string())?;
        self.queue_file_preview(PreviewSource::Local(path), line, None);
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
        let path = std::path::absolute(path).map_err(|err| err.to_string())?;
        self.queue_file_preview(PreviewSource::Local(path), None, Some(self.palette.generation));
        Ok(())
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
                || self.preview_loading.requests.iter().any(|request| matches!(&request.source, PreviewSource::Local(p) if p == path))
        })
    }

    pub(super) fn close_archived_worktree_preview(&mut self, path: &Path) {
        let displaying = self.file_view().is_some_and(|file| file.path == path);
        if self.preview_loading.in_flight_archive
            && self.displayed_key().and_then(|key| self.archived_worktree_previews.get(&key)).is_some_and(|file| file == path)
        {
            self.cancel_file_preview();
        } else {
            self.preview_loading.requests.retain(|request| !matches!(&request.source, PreviewSource::Local(file) if file == path));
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
            .is_some_and(|path| matches!(&source, PreviewSource::Local(p) if p == path));
        self.preview_loading.in_flight_palette = palette;
        self.preview_loading.in_flight_archive = archive_preview;
        self.preview_loading.job = Some(cx.spawn(async move |root, cx| {
            let worker = cx.background_executor().clone();
            let target = worker.spawn(async move {
                match source {
                    PreviewSource::Local(path) if archive_preview => PreviewTarget::load_archive_diff(&path),
                    PreviewSource::Local(path) => PreviewTarget::load(&path),
                    PreviewSource::Head(project, relative) => {
                        let text = hisyocode_core::project_git::head_file(&project, &relative)?;
                        let path = hisyocode_core::project_files::filesystem_root(&project)?.join(relative);
                        Ok(PreviewTarget::File(LoadedPreview::prepare(file_view::TextFile { path, text, kind: Kind::Text })))
                    }
                    PreviewSource::Review { project, scope, path, side, snapshot_label } => {
                        let absolute = hisyocode_core::project_files::filesystem_root(&project)?.join(&path);
                        if snapshot_label.is_none() {
                            PreviewTarget::load(&absolute)
                        } else {
                            let text = hisyocode_core::project_git::review_snapshot(&project, &scope, &path, side)?;
                            Ok(PreviewTarget::File(LoadedPreview::prepare(file_view::TextFile { path: absolute, text, kind: Kind::Text })))
                        }
                    }
                    PreviewSource::Remote(source, path) => {
                        let file = agent.ok_or("つないだ PC が見つかりません")?.project_file(&source.thread, &path)?;
                        Ok(PreviewTarget::File(LoadedPreview::prepare(file_view::TextFile {
                            path: file.path,
                            text: file.text,
                            kind: if file.html { Kind::Html } else { Kind::Text },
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
                Ok(PreviewTarget::File(loaded)) if loaded.file.kind == Kind::Pdf && still_selected() => {
                    let mut file = loaded.file;
                    worker.spawn(async move {
                        let _span = hisyocode_core::dlog::slow("file_preview.pdf");
                        file.text = file_view::open_external(&file.path)?;
                        Ok(Some(LoadedPreview::prepare(file)))
                    }).await
                }
                Ok(PreviewTarget::File(loaded)) => Ok(Some(loaded)),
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
                        root.last_error = result.map(|preview| {
                            if let Some(preview) = preview {
                                root.apply_file_preview(scope.clone(), preview, line, remote.is_some(), snapshot_label);
                            }
                        }).err();
                        if palette.is_some() && root.last_error.is_none() {
                            root.palette.close();
                            root.clear_diff_comment_target();
                            root.focus = if root.settings.open { super::Focus::Settings } else { super::Focus::Composer };
                            root.settings.focus_nav = root.settings.open;
                        }
                    }
                    root.sync_file_preview(cx);
                    if archive_preview { root.notify_right_panel(cx); }
                    cx.notify();
                }
            });
        }));
    }

    fn apply_file_preview(&mut self, scope: FileTabScope, loaded: LoadedPreview, line: Option<usize>, remote: bool, snapshot_label: Option<&'static str>) {
        let LoadedPreview { file, text, index } = loaded;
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
        let tabs = self.file_tabs.entry(scope).or_default();
        let existing = tabs.files.iter().position(|preview| preview.remote == remote && preview.snapshot_label == snapshot_label && preview.file.path == file.path);
        let preview = Rc::new(FilePreview { remote, snapshot_label, text, file, lines });
        let index = existing.unwrap_or(tabs.files.len());
        if existing.is_some() {
            tabs.files[index] = preview;
        } else {
            tabs.files.push(preview);
        }
        tabs.select(Some(index));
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
        if let Some(tabs) = self.file_tabs.get_mut(&self.file_tab_scope()) {
            let closing_active = tabs.active == Some(index);
            tabs.close(index);
            if closing_active {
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
        if preview.remote || preview.snapshot_label.is_some() || !matches!(preview.file.kind, Kind::Text | Kind::Html) {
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
        let FilePreview { remote, snapshot_label, file, text, lines } = preview.as_ref();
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
        let content = match file.kind {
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
                                    picture.occlude()
                                        .debug_selector(|| "file-preview-image".into())
                                        .child(img(image).size_full())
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
            Kind::Pdf => div().p_4().child(file.text.clone()).into_any_element(),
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
                        .child(Self::preview_line_number(index, digits, can_comment, &preview, &view, theme))
                        .child(if lines.index.fenced[index] {
                            div().id(("file-preview-code", index)).flex_1().min_w_0().overflow_x_scroll()
                                .font_family(crate::theme::font_mono()).whitespace_nowrap()
                                .child(span.file_line(line, line.replace('\t', "    "), Vec::new())).into_any_element()
                        } else {
                            div().flex_1().min_w_0().child(crate::prose::Prose::new(line, Vec::new()).selectable(span)).into_any_element()
                        })
                        .into_any_element()
                })
                .text_size(crate::theme::TEXT_XS).flex_1().w_full().min_h_0().into_any_element()
            }
            Kind::Text | Kind::Html => {
                let digits = lines.index.ranges.len().to_string().len();
                let syntax = if file.kind == Kind::Text {
                    Syntax::for_path(&file.path)
                } else {
                    None
                };
                let preview = preview.clone();
                let selection = selection.clone();
                let (blame, ai_marks, view) = (blame.clone(), ai_marks.clone(), view.clone());
                uniform_list(
                    std::sync::Arc::<Path>::from(file.path.as_path()),
                    lines.index.ranges.len(),
                    move |range, _, _| {
                        let lines = &preview.lines;
                        range
                            .filter_map(|index| {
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
                                        .child(Self::preview_line_number(index, digits, can_comment, &preview, &view, theme))
                                        .child(selection.span(range).file_line(line, display, highlight)),
                                )
                            })
                            .collect()
                    },
                )
                .track_scroll(lines.code_scroll.clone())
                .with_width_from_item(Some(lines.index.widest))
                .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                .font_family(crate::theme::font_mono())
                .text_size(crate::theme::TEXT_XS)
                .flex_1()
                .w_full()
                .min_h_0()
                .into_any_element()
            }
        };
        let content = if matches!(file.kind, Kind::Text | Kind::Html) {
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
                    .px_3()
                    .h(theme::TOPBAR_H)
                    .flex_shrink_0()
                    .bg(rgb(theme.card))
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child(preview_name)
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
        assert!(matches!(PreviewTarget::load(&folder), Ok(PreviewTarget::Directory(path))
            if path == hisyocode_core::checkpoint::strip_verbatim(folder.canonicalize().unwrap())));
        assert!(matches!(PreviewTarget::load(&file), Ok(PreviewTarget::File(preview))
            if preview.file.kind == Kind::Image));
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
        assert_eq!(lines.fenced, [false, true, true, true, true, true, false]);
        assert_eq!(&text[lines.ranges[0].clone()], "日本語の文章");
        assert_eq!(&text[lines.ranges[6].clone()], "続きの文章");
    }
}
