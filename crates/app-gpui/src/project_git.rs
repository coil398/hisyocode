//! Composer branch controls and the working-tree diff panel.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use crate::{theme, ui::{self, ButtonVariant, Icon}};
use gpui::{AnyElement, ClickEvent, Context, ListAlignment, ListState, StyledText, div, list, px, rgb};
use hisyocode_core::git_flow;
use hisyocode_core::project_git::{self, Branches, FileDiff, PatchRequest, PatchUpdate, UntrackedPatch};
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::watch::ProjectWatcher;

use super::{RootView, Theme, file_preview::Syntax, git_flow_view::{Author, GitFlow}, project_terminal::ProjectTarget, right_panel::PanelTab, toolbar_button};

#[derive(Clone, Copy, PartialEq, Eq)]
enum DiffTab {
    Turn,
    Branch,
    History,
}

#[derive(Default)]
pub(super) struct ProjectGit {
    pub(super) project: Option<ProjectTarget>,
    pub(super) revision: usize,
    /// コミットやブランチの変更で増える。blame の読み直しに使う。
    pub(super) content_revision: usize,
    pub(super) branches: Option<Branches>,
    last_read: Option<Instant>,
    pub(super) reading: bool,
    pub(super) dirty: bool,
    pub(super) switching: bool,
    pub(super) picker: bool,
    pub(super) files_revision: u64,
    pub(super) files: Option<Result<Vec<FileDiff>, String>>,
    watcher: Option<ProjectWatcher>,
    display: HashMap<(PathBuf, bool), FileDisplay>,
    patches: HashMap<PathBuf, UntrackedPatch>,
    loading: HashSet<PathBuf>,
    list: DiffList,
    comment: Option<(ProjectDirectory, PathBuf, u32)>,
    summary: Option<(DiffTab, String)>,
    pub(super) flow: GitFlow,
    selected_tab: Option<DiffTab>,
    change_cursor: Option<(usize, usize)>,
}

const PATCH_PAGE_LINES: usize = 160;
const TRACKED_UNTRACKED_LIMIT: usize = 50;

/// 現在のページに出る範囲を、ハンクの番号と行で返す。
fn page_slices(file: &FileDiff, page: usize) -> (usize, Vec<(usize, &[project_git::Line])>) {
    let total: usize = file.hunks.iter().map(|hunk| hunk.lines.len()).sum();
    let page = page.min(total.saturating_sub(1) / PATCH_PAGE_LINES);
    let (first, end) = (page * PATCH_PAGE_LINES, (page + 1) * PATCH_PAGE_LINES);
    let mut start = 0;
    let mut slices = Vec::new();
    for (index, hunk) in file.hunks.iter().enumerate() {
        let hunk_start = start;
        start += hunk.lines.len();
        if start <= first {
            continue;
        }
        if hunk_start >= end {
            break;
        }
        slices.push((index, &hunk.lines[first.saturating_sub(hunk_start)..(end - hunk_start).min(hunk.lines.len())]));
    }
    (page, slices)
}

#[derive(Default)]
struct FileDisplay {
    open: bool,
    page: usize,
}

struct DiffList(ListState);

impl Default for DiffList {
    fn default() -> Self {
        Self(ListState::new(0, ListAlignment::Top, px(160.)))
    }
}

impl ProjectGit {
    fn open(&self, file: &FileDiff, file_count: usize) -> bool {
        self.display.get(&(file.path.clone(), file.untracked)).map_or_else(
            || !file.untracked && file_count <= 40 && file.added + file.removed <= PATCH_PAGE_LINES,
            |display| display.open,
        )
    }

    fn clear_diff(&mut self) {
        self.flow.clear();
        self.summary = None;
        self.selected_tab = None;
        self.change_cursor = None;
        self.revision += 1;
        self.files_revision += 1;
        self.files = None;
        self.watcher = None;
        self.display.clear();
        self.patches.clear();
        self.loading.clear();
        self.list.0.reset(0);
    }

    fn set_files(&mut self, files: Result<Vec<FileDiff>, String>, reload: &mut Vec<PathBuf>) {
        let old = self.files.as_ref().and_then(|files| files.as_ref().ok());
        let new = files.as_ref().ok();
        if let Some(files) = new {
            let untracked: HashSet<_> = files.iter().filter(|file| file.untracked).map(|file| &file.path).collect();
            self.patches.retain(|path, _| untracked.contains(path));
            self.display.retain(|(path, was_untracked), _| !was_untracked || untracked.contains(path));
            reload.retain(|path| untracked.contains(path));
        }
        let len = new.map_or(0, Vec::len);
        let same_rows = old.zip(new).is_some_and(|(old, new)| {
            old.len() == new.len() && old.iter().zip(new)
                .all(|(a, b)| a.path == b.path && a.untracked == b.untracked)
        });
        if !same_rows {
            let list = &self.list.0;
            let top = list.logical_scroll_top();
            list.reset(len);
            if top.item_ix < len {
                list.scroll_to(top);
            }
        }
        self.files_revision += 1;
        self.files = Some(files);
    }
}

impl RootView {
    fn project_diff_visible(&self) -> bool {
        match self.panel_tab() {
            Some(PanelTab::Diff) => true,
            Some(PanelTab::Artifacts) => !self.terminal_remote(),
            _ => false,
        }
    }

    pub(super) fn sync_project_git(&mut self, cx: &mut Context<Self>) {
        let project = self.project_target().ok();
        let panel_open = self.project_diff_visible();
        let busy = self.project_git.branches.as_ref().is_some_and(|branches| self.repo_busy(&branches.root));
        let busy_cwds = self.busy_cwds().collect::<Vec<_>>();
        let selected = self.project_git.branches.as_ref().map(|branches| branches.root.clone());
        self.project_git.flow.note_away(busy_cwds, selected.as_deref());
        let state = &mut self.project_git;
        if state.project != project {
            state.project = project.clone();
            state.branches = None;
            state.last_read = None;
            state.reading = false;
            state.picker = false;
            state.clear_diff();
        }
        let Some(project) = project else { return };
        if state.reading || state.switching {
            return;
        }
        if !panel_open && state.files.is_some() {
            state.clear_diff();
        }
        // パネルを閉じていても、エージェントの実行中とその直後、初めて開いた作業フォルダでは差分を読んで行の持ち主を記録する。
        let tracking = !panel_open && state.branches.as_ref().is_some_and(|branches| {
            busy || state.flow.agent_ran(&branches.root) || !state.flow.is_baselined(&branches.root)
        });
        let diff_open = panel_open;
        let with_diff = panel_open || tracking;
        let interval = if with_diff || state.picker { Duration::from_secs(3) } else { Duration::from_secs(10) };
        let timed = state.last_read.is_none_or(|last| last.elapsed() >= interval);
        let wanted = diff_open && state.files.is_none()
            && (state.last_read.is_none() || state.branches.is_some());
        if !timed && !wanted && !state.dirty {
            return;
        }
        state.dirty = false;
        state.reading = true;
        let revision = state.revision;
        let repo_root = state.branches.as_ref().map(|branches| branches.root.clone());
        let by_agent = busy || repo_root.as_deref().is_some_and(|root| state.flow.agent_ran(root));
        if with_diff {
            if let Some(root) = &repo_root {
                state.flow.set_agent_prev(root, busy);
            }
        }
        let cached = state.patches.iter().map(|(path, patch)| PatchRequest {
            path: path.clone(),
            version: patch.version.clone(),
            open: state.display.get(&(path.clone(), true)).is_some_and(|display| display.open),
        }).collect::<Vec<_>>();
        let mut watcher = state.watcher.take();
        cx.spawn(async move |view, cx| {
            let (branches, files, updated, watcher, flow, tracked) = cx.background_executor().spawn(async move {
                let started = Instant::now();
                let mut updated = Vec::new();
                let refresh = match &project {
                    ProjectTarget::Local(project) => project_git::refresh(project, with_diff, &cached),
                    ProjectTarget::Remote { directory, agent, .. } => agent.project_git(directory, with_diff, &cached),
                };
                let (branches, files) = match refresh {
                    Ok(Some(refresh)) => {
                        let files = refresh.diff.map(|diff| diff.map(|diff| {
                            if watcher.is_none() && !diff.watch.is_empty() {
                                watcher = ProjectWatcher::new().map_err(|error| {
                                    hisyocode_core::dlog::err("project_git.watch", &error.to_string());
                                }).ok();
                            }
                            if let Some(watcher) = &mut watcher {
                                watcher.sync(diff.watch);
                            }
                            updated = cached.into_iter().zip(diff.patches)
                                .filter(|(_, update)| !matches!(update, PatchUpdate::Unchanged))
                                .collect();
                            hisyocode_core::dlog::kv("project_git.diff", &[
                                ("files", &diff.files.len().to_string()),
                                ("patches", &updated.len().to_string()),
                                ("ms", &started.elapsed().as_millis().to_string()),
                            ]);
                            diff.files
                        }).inspect_err(|err| hisyocode_core::dlog::err("project_git.diff", err)));
                        (Some(refresh.branches), files)
                    }
                    Ok(None) => (None, None),
                    Err(error) => {
                        hisyocode_core::dlog::err(if with_diff { "project_git.diff" } else { "project_git.branches" }, &error);
                        (None, with_diff.then_some(Err(error)))
                    }
                };
                let flow = match &project {
                    ProjectTarget::Local(project) if diff_open && branches.is_some() => git_flow::state(project)
                        .inspect_err(|error| hisyocode_core::dlog::err("git_flow.state", error)).ok(),
                    _ => None,
                };
                // 閉じているパネルでは新規ファイルの本文を開くまで読まないので、記録のために読む。
                let mut tracked = Vec::new();
                if !diff_open {
                    if let (Some(Ok(files)), Some(root)) = (&files, &repo_root) {
                        for file in files.iter().filter(|file| file.untracked).take(TRACKED_UNTRACKED_LIMIT) {
                            let patch = match &project {
                                ProjectTarget::Local(project) => ProjectDirectory::new(root, project.location.clone())
                                    .map(|repo| project_git::untracked_patch(&repo, &file.path)),
                                ProjectTarget::Remote { directory, agent, .. } => agent.project_patch(directory, &file.path),
                            };
                            if let Ok(UntrackedPatch { result: Ok(file), .. }) = patch {
                                tracked.push(file);
                            }
                        }
                    }
                }
                (branches, files, updated, watcher, flow, tracked)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let diff_open = root.project_diff_visible();
                let author = branches.as_ref().map_or(Author::Hand, |branches| {
                    root.project_git.flow.author(&branches.root, by_agent || root.repo_busy(&branches.root))
                });
                let state = &mut root.project_git;
                if state.revision != revision {
                    return;
                }
                state.reading = false;
                state.last_read = Some(Instant::now());
                let branches_changed = state.branches != branches;
                if state.branches.as_ref().map(|b| &b.root) != branches.as_ref().map(|b| &b.root)
                    || (branches.is_none() && files.is_none() && state.files.is_some())
                {
                    state.clear_diff();
                }
                if branches_changed {
                    state.flow.reload_history();
                    state.content_revision += 1;
                }
                state.branches = branches;
                state.flow.set_root(state.branches.as_ref().map(|branches| branches.root.clone()));
                if with_diff && matches!(files, Some(Ok(_))) {
                    if let Some(branches) = &state.branches {
                        let root = branches.root.clone();
                        state.flow.mark_baselined(&root);
                        state.flow.settle_away(&root);
                    }
                }
                if diff_open {
                    state.flow.state = flow;
                    let mut reload = Vec::new();
                    if let Some(files) = files {
                        for (request, update) in updated {
                            let path = request.path;
                            if state.patches.get(&path).is_none_or(|patch| patch.version != request.version) {
                                continue;
                            }
                            match update {
                                PatchUpdate::Loaded(patch) => {
                                    if let Ok(file) = &patch.result {
                                        state.flow.record(&path, file, author);
                                    }
                                    state.patches.insert(path, patch);
                                }
                                PatchUpdate::Invalidated => {
                                    state.patches.remove(&path);
                                    if state.display.get(&(path.clone(), true)).is_some_and(|display| display.open) {
                                        reload.push(path);
                                    }
                                }
                                PatchUpdate::Unchanged => {}
                            }
                        }
                        state.set_files(files, &mut reload);
                        if let Some(Ok(files)) = &state.files {
                            for file in files.iter().filter(|file| !file.untracked) {
                                state.flow.record(&file.path, file, author);
                            }
                        }
                    }
                    state.watcher = watcher;
                    for path in reload {
                        root.load_untracked_patch(path, cx);
                    }
                } else if with_diff {
                    if let Some(Ok(files)) = &files {
                        for file in files.iter().filter(|file| !file.untracked).chain(&tracked) {
                            state.flow.record(&file.path, file, author);
                        }
                    }
                    state.watcher = watcher;
                }
                if diff_open || branches_changed {
                    cx.notify();
                }
            });
        }).detach();
    }

    fn load_untracked_patch(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let state = &mut self.project_git;
        let Some((project, branches)) = state.project.clone().zip(state.branches.as_ref()) else { return };
        let repo_root = branches.root.clone();
        if !state.loading.insert(path.clone()) {
            return;
        }
        let revision = state.revision;
        cx.spawn(async move |view, cx| {
            let (path, patch) = cx.background_executor().spawn(async move {
                let patch = match project {
                    ProjectTarget::Local(project) => ProjectDirectory::new(&repo_root, project.location)
                        .map(|repo| project_git::untracked_patch(&repo, &path)),
                    ProjectTarget::Remote { directory, agent, .. } => agent.project_patch(&directory, &path),
                }.unwrap_or_else(|error| UntrackedPatch { version: String::new(), result: Err(error) });
                (path, patch)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let author = root.project_git.branches.as_ref().map_or(Author::Hand, |branches| {
                    root.project_git.flow.author(&branches.root, root.repo_busy(&branches.root))
                });
                let state = &mut root.project_git;
                if state.revision != revision || !state.loading.remove(&path) {
                    return;
                }
                if let Ok(file) = &patch.result {
                    state.flow.record(&path, file, author);
                }
                state.patches.insert(path, patch);
                cx.notify();
            });
        }).detach();
    }

    pub(super) fn poll_project_git(&mut self) -> bool {
        let state = &mut self.project_git;
        if state.watcher.as_ref().is_some_and(ProjectWatcher::take_changes) {
            state.dirty = true;
            true
        } else {
            false
        }
    }

    pub(super) fn fresh_worktree(&self) -> bool {
        !self.terminal_remote()
            && self.new_thread.workspace.is_none()
            && self.new_thread.worktree.unwrap_or_else(|| self.resolved_features().auto_worktree)
            && self.project_git.branches.as_ref().is_some_and(|b| b.has_head)
            && self.project_git.project.as_ref() == self.project_target().ok().as_ref()
    }

    fn change_branch(&mut self, name: String, create: bool) -> Result<(), String> {
        self.project_git.picker = false;
        if self.new_thread.open && self.fresh_worktree() {
            if create {
                // git validates the new name when starting the worktree.
                self.new_thread.worktree_branch = Some(name);
            } else {
                self.new_thread.worktree_base = Some(format!("refs/heads/{name}"));
            }
            return Ok(());
        }
        let project = self.project_target()?;
        if self.project_git.project.as_ref() != Some(&project) {
            return Err("作業場所が変わった".into());
        }
        let repo = self.project_git.branches.as_ref().ok_or("Git リポジトリがない")?;
        let root = repo.root.clone();
        match project {
            ProjectTarget::Local(project) => {
                let target = project.clone();
                self.queue_branch_switch(&project, &root, move || project_git::switch(&target, &name, create))
            }
            ProjectTarget::Remote { directory, agent, .. } => {
                self.submit_branch_switch(move || agent.switch_branch(&directory, &name, create))
            }
        }
    }

    pub(super) fn queue_branch_switch(
        &mut self,
        project: &ProjectDirectory,
        repo_root: &Path,
        switch: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.list.sessions.iter().any(|session| {
            let status = self.live.thread_info(&session.id.0).map(|info| info.status);
            let busy = if let Some(status) = status {
                matches!(status, hisyocode_core::agent::SessionStatus::Running | hisyocode_core::agent::SessionStatus::WaitingApproval)
            } else {
                session.turns.last().is_some_and(|turn| matches!(turn.status,
                    hisyocode_core::session::TurnStatus::Running | hisyocode_core::session::TurnStatus::WaitingApproval))
            };
            busy && ProjectDirectory::new(session.cwd.as_deref().unwrap_or(Path::new("")),
                self.live.session_location(session)).is_ok_and(|dir| {
                    dir.cwd.starts_with(repo_root)
                        && (dir.location == project.location || cfg!(unix))
                })
        }) {
            return Err("この作業場所でスレッドが実行中".into());
        }
        self.submit_branch_switch(switch)
    }

    fn submit_branch_switch(
        &mut self,
        switch: impl FnOnce() -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
        self.queue_remote(move || {
            let result = switch();
            Ok(Box::new(move |root| {
                root.project_git.switching = false;
                root.project_git.dirty = true;
                result
            }))
        })?;
        self.project_git.switching = true;
        Ok(())
    }

    /// 入力したリモートブランチかコミットを worktree の起点にする。
    pub(super) fn set_worktree_base(&mut self) -> Result<(), String> {
        let project = self.terminal_project()?;
        let base = hisyocode_core::github::resolve_start(&project, &self.palette_query())?;
        self.new_thread.worktree_base = Some(base);
        self.palette.close();
        Ok(())
    }

    pub(super) fn create_branch(&mut self) -> Result<(), String> {
        let name = self.palette_query();
        if name.is_empty() {
            return Err("ブランチ名が空".into());
        }
        self.change_branch(name, true)
    }

    pub(super) fn render_fresh_git_controls(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(branches) = &self.project_git.branches else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let worktree = self.new_thread.open && self.fresh_worktree();
        let current = branches.current.as_deref().unwrap_or("detached HEAD");
        let branch = if worktree {
            self.new_thread.worktree_base.as_deref().map_or(current, base_label)
        } else {
            current
        };
        let label = if self.project_git.switching { "切り替え中…" } else { branch };
        div().id("fresh-git-controls").flex().items_center().gap_1()
            .min_w_0().text_size(crate::theme::TEXT_XS)
            .child(div().relative().min_w_0()
                .child(toolbar_button("composer-branch", label, "ブランチを選ぶ", theme)
                    .debug_selector(|| "composer-branch".into())
                    .child(crate::ui::icon(crate::ui::Icon::ChevronDown, px(12.), theme.fg[1]))
                    .max_w(px(220.)).on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.focus_composer();
                        root.project_git.picker = !root.project_git.picker;
                        cx.notify();
                    })))
                .when(self.project_git.picker, |row| {
                    row.child(
                        div().absolute().top_0().left_0().child(
                            gpui::deferred(
                                gpui::anchored()
                                    .anchor(gpui::Corner::BottomLeft)
                                    .offset(gpui::point(px(0.), px(-6.)))
                                    .snap_to_window_with_margin(px(8.))
                                    .child(self.render_branch_picker(branches, branch, cx)),
                            )
                            .with_priority(crate::theme::Z_POPOVER),
                        ),
                    )
                }))
            .when(branches.changed > 0, |row| row.child(div().id("branch-change-count").flex_shrink_0()
                .text_color(rgb(theme.fg[1])).child(format!("変更 {} 件", branches.changed))))
            .when(self.new_thread.open && !self.terminal_remote() && self.new_thread.workspace.is_none() && branches.has_head, |row| row
                .children([("この場所で", false), ("新しい worktree", true)].map(|(label, mode)| {
                    toolbar_button(("workspace-mode", usize::from(mode)), label, label, theme)
                        .when(mode == worktree, |button| button.text_color(rgb(theme.accent)))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.new_thread.worktree = Some(mode);
                            root.project_git.picker = false;
                            cx.notify();
                        }))
                })))
            .when_some(self.new_thread.worktree_branch.as_ref().filter(|_| worktree), |row, name| {
                row.child(crate::theme::single_line(name.clone()).text_color(rgb(theme.fg[1])))
            })
            .into_any_element()
    }

    pub(super) fn render_branch_picker(
        &self,
        branches: &Branches,
        current: &str,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        crate::ui::popover_surface(theme)
            .id("branch-picker")
            .debug_selector(|| "branch-picker".into())
            .w(theme::MENU_W_MIN)
            .p(theme::SP_1)
            .child(div().id("branch-options").max_h(px(210.)).overflow_y_scroll()
                .children(branches.local.iter().enumerate().map(|(i, name)| {
                    let name = name.clone();
                    ui::menu_row(("local-branch", i), None, name.clone(), name == current, true, theme)
                        .tooltip(theme::tooltip(name.clone()))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.change_branch(name.clone(), false).err();
                            cx.notify();
                        }))
                })))
            .when(self.new_thread.open && self.fresh_worktree(), |picker| picker.child(
                ui::menu_row("worktree-base", Some(Icon::GitBranch), "起点を指定", false, true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.project_git.picker = false;
                        root.edit_settings_key("git.worktreeBase");
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))))
            .child(ui::menu_row("create-branch", Some(Icon::Plus), "新しいブランチ", false, true, theme)
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.project_git.picker = false;
                    root.close_thread_info();
                    root.edit_settings_key("git.createBranch");
                    root.ensure_focus(cx).focus(window);
                    if let Some(name) = root.new_thread.worktree_branch.clone().filter(|_| root.fresh_worktree()) {
                        root.type_text(&name);
                    }
                    cx.notify();
                })))
    }

    pub(super) fn render_diff_panel(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let body = match &self.project_git.files {
            None => {
                let label = if self.project_git.project.is_none() {
                    self.folder_unavailable().map(Into::into)
                } else if self.project_git.last_read.is_some() && self.project_git.branches.is_none() {
                    Some("Git リポジトリがありません".into())
                } else if self.project_git.reading {
                    Some("読み込み中…".into())
                } else {
                    None
                };
                crate::ui::empty_message(label, theme).into_any_element()
            }
            Some(Err(error)) => match self.folder_unavailable() {
                Some(reason) => crate::ui::empty_message(Some(reason.into()), theme).into_any_element(),
                None => div().p(theme::SP_3).child(ui::error_banner_shell(theme)
                    .id("diff-error").tooltip(theme::tooltip(error.clone()))
                    .child("差分を読み込めませんでした")).into_any_element(),
            },
            Some(Ok(files)) if files.is_empty() => crate::ui::empty_message(Some("変更なし".into()), theme).into_any_element(),
            Some(Ok(_)) => list(self.project_git.list.0.clone(), cx.processor(|root, index, _, cx| {
                let file = root.project_git.files.as_ref().and_then(|files| files.as_ref().ok())
                    .and_then(|files| files.get(index).map(|file| (file, files.len())));
                file.map_or_else(|| div().into_any_element(), |(file, count)| root.render_file_diff(index, file, count, cx))
            })).flex_1().min_h_0().into_any_element(),
        };
        let tabs = crate::ui::tabs("diff-tabs", theme);
        let summary = self.project_git.summary.as_ref();
        let history = self.project_git.flow.history_open && !self.terminal_remote();
        let selected_tab = self.project_git.selected_tab.unwrap_or(DiffTab::Turn);
        let (split, ignore) = (self.fill.prefs.diff_split, self.fill.prefs.diff_ignore_whitespace);
        let layout = ui::segment_control("diff-layout", theme);
        div().id("diff-panel").flex().flex_col().flex_1().min_h_0().min_w_0()
            .children(self.render_flow_bar(cx))
            .child(div().flex().flex_wrap().items_center().gap(theme::SP_1)
                .px(theme::SP_3).py(theme::SP_2).flex_shrink_0()
                .when(!self.terminal_remote(), |row| row.child(tabs.row([
                    (DiffTab::Turn, "ターンの差分"),
                    (DiffTab::Branch, "ブランチを比較"),
                    (DiffTab::History, "履歴"),
                ].map(|(tab, label)| {
                    let selected = if tab == DiffTab::History {
                        history
                    } else {
                        !history && selected_tab == tab
                    };
                    tabs.item(label, label, selected, true)
                        .debug_selector(move || format!("diff-tab-{label}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            if tab == DiffTab::History {
                                root.project_git.flow.history_open = true;
                                cx.notify();
                                return;
                            }
                            root.project_git.flow.history_open = false;
                            root.project_git.selected_tab = Some(tab);
                            let result = match tab {
                                DiffTab::Turn => root.turn_diff_summary(),
                                _ => root.branch_compare_summary(),
                            };
                            match result {
                                Ok(text) => {
                                    root.project_git.summary = Some((tab, text));
                                    root.last_error = None;
                                }
                                Err(error) => root.last_error = Some(error),
                            }
                            cx.notify();
                        }))
                }))))
                .child(layout.row([(false, "一列"), (true, "左右並べ")].map(|(value, label)| {
                    layout.item(label, label, split == value, true)
                        .debug_selector(move || format!("diff-layout-{label}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.fill.prefs.diff_split = value;
                            root.save_right_panel();
                            cx.notify();
                        }))
                })))
                .child(ui::button_shell("diff-ignore-whitespace", ButtonVariant::Ghost, ignore, true, theme)
                    .h(theme::CONTROL_SM_H).px_2()
                    .child(theme::single_line("空白を無視").text_size(theme::TEXT_XS))
                    .debug_selector(|| "diff-ignore-whitespace".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.fill.prefs.diff_ignore_whitespace = !root.fill.prefs.diff_ignore_whitespace;
                        root.save_right_panel();
                        cx.notify();
                    })))
                .when(!self.terminal_remote(), |row| row
                    .child(super::command_button(cx, "review.guide", "レビュー", theme))))
            .when_some(summary.filter(|_| !history), |panel, (_, text)| panel.child(
                ui::surface_motion(("diff-summary-motion", summary.map_or(0, |(tab, _)| *tab as usize)),
                    div().id("diff-summary").max_h(theme::SP_12 * 3.).overflow_y_scroll()
                        .px(theme::SP_3).py(theme::SP_2).border_b_1().border_color(rgb(theme.line))
                        .text_size(theme::TEXT_SM).text_color(rgb(theme.fg[1])).child(text.clone()),
                    theme::MOTION_FAST, px(0.)),
            ))
            .child(if history { self.render_history(cx) } else { body })
            .into_any_element()
    }

    fn render_file_diff(&self, index: usize, file: &FileDiff, count: usize, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let state = &self.project_git;
        let path = file.path.clone();
        let open_path = path.clone();
        let open = state.open(file, count);
        let untracked = file.untracked;
        let name = hisyocode_core::project_files::relative_label(&path);
        let patch = if untracked { state.patches.get(&path).map(|patch| patch.result.as_ref()) } else { Some(Ok(file)) };
        let filtered = self.fill.prefs.diff_ignore_whitespace
            .then(|| patch.and_then(Result::ok).map(project_git::ignore_whitespace)).flatten();
        let patch = filtered.as_ref().map_or(patch, |filtered| Some(Ok(filtered)));
        let page = state.display.get(&(path.clone(), untracked)).map_or(0, |display| display.page);
        div().id(("diff-file", index)).border_b_1().border_color(rgb(theme.line))
            .child(div().flex().items_center().gap_1().px_1().h(theme::DIFF_FILE_H).bg(rgb(theme.bg[1]))
                .child(ui::button_shell(("diff-collapse", index), ButtonVariant::Ghost, false, true, theme)
                    .tooltip(theme::tooltip(name.clone()))
                    .child(ui::animated_disclosure_icon(open, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                    .child(ui::icon(Icon::FileDiff, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                    .child(crate::theme::single_line(name.clone()))
                    .justify_start().flex_1().flex_shrink().min_w_0()
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        let state = &mut root.project_git;
                        state.display.entry((path.clone(), untracked)).or_default().open = !open;
                        if untracked && !open {
                            if state.patches.get(&path).is_some_and(|patch| patch.result.is_err()) {
                                state.patches.remove(&path);
                            }
                            if !state.patches.contains_key(&path) {
                                root.load_untracked_patch(path.clone(), cx);
                            }
                        }
                        cx.notify();
                    })))
                .when(untracked, |header| header.child(
                    div().text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[1])).child("新規")))
                .when_some(patch.and_then(Result::ok), |header, patch| header
                    .when(patch.added > 0, |header| header.child(
                        div().text_color(rgb(theme.success)).text_size(theme::TEXT_MICRO)
                            .font_family(theme::font_mono()).child(format!("+{}", patch.added))))
                    .when(patch.removed > 0, |header| header.child(
                        div().text_color(rgb(theme.danger)).text_size(theme::TEXT_MICRO)
                            .font_family(theme::font_mono()).child(format!("−{}", patch.removed)))))
                .when(!file.deleted && !self.terminal_remote(), |header| header.child(
                    toolbar_button(("diff-view-file", index), "ファイルを開く", "ファイルを開く", theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_diff_file(&open_path).err();
                            cx.notify();
                        })))))
            .when(open, |section| section.child(match patch {
                Some(Ok(patch)) => self.render_patch(index, patch, page, None, cx),
                Some(Err(error)) => div().px_2().py_1().text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.danger)).child(error.clone()).into_any_element(),
                None => div().px_2().py_1().text_size(crate::theme::TEXT_XS)
                    .child("読み込み中…").into_any_element(),
            }))
            .into_any_element()
    }

    pub(super) fn render_patch(&self, index: usize, file: &FileDiff, page: usize, commit: Option<&str>, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let syntax = Syntax::for_path(&file.path);
        let total: usize = file.hunks.iter().map(|hunk| hunk.lines.len()).sum();
        let (page, hunks) = page_slices(file, page);
        let end = (page + 1) * PATCH_PAGE_LINES;
        let split = self.fill.prefs.diff_split;
        let key = (file.path.clone(), file.untracked);
        let flow = &self.project_git.flow;
        let show_owner = commit.is_none() && flow.tracks(&file.path);
        let prepare = |line: &project_git::Line| {
            let limit = line.text.floor_char_boundary(2048);
            let mut text = line.text[..limit].replace('\t', "    ").trim_end_matches('\r').to_owned();
            if limit < line.text.len() {
                text.push('…');
            }
            let colors = syntax.map_or_else(Vec::new, |syntax| syntax.highlights(&text, theme));
            StyledText::new(text).with_highlights(colors)
        };
        let number = |value: Option<u32>| value.map(|n| n.to_string()).unwrap_or_default();
        let tint = |mark: char| match mark {
            '+' => Some(Theme::mix(theme.success, theme.card, 13)),
            '-' => Some(Theme::mix(theme.danger, theme.card, 13)),
            _ => None,
        };
        div()
            .children(file.summary.iter().map(|line| div().h(theme::DIFF_LINE_H).flex().items_center().px_2()
                .text_size(crate::theme::TEXT_XS).child(line.clone())))
            .children(hunks.into_iter().map(|(hunk_index, lines)| {
                let hunk = &file.hunks[hunk_index];
                let path = file.path.clone();
                let target = lines.iter().find(|line| line.mark == '+').and_then(|line| line.new)
                    .or_else(|| lines.iter().find_map(|line| line.new))
                    .or_else(|| lines.iter().find_map(|line| line.old));
                div().id(("diff-hunk", hunk_index))
                    .child(div().flex().items_center().gap_1().px_2().h(theme::DIFF_HUNK_H).bg(rgb(theme.bg[2]))
                        .text_color(rgb(theme.fg[1])).text_size(crate::theme::TEXT_XS)
                        .child(crate::theme::single_line(hunk.header.clone()).flex_1())
                        .when_some(target.filter(|_| commit.is_none() && !self.terminal_remote()), |header, line| header.child(
                            toolbar_button("diff-comment-hunk", "コメント", "差分にコメント", theme)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.comment_at(path.clone(), line).err();
                                    cx.notify();
                                })))))
                    .child(if split {
                        div().id("diff-lines")
                            .font_family(crate::theme::font_mono())
                            .text_size(crate::theme::TEXT_XS)
                            .children(project_git::split_rows(lines).into_iter().map(|(left, right)| {
                                let cell = |line: Option<&project_git::Line>, old: bool| {
                                    div().flex().flex_1().min_w_0().h_full().overflow_hidden().whitespace_nowrap()
                                        .when_some(line.and_then(|line| tint(line.mark)), |cell, color| cell.bg(color))
                                        .when_some(line, |cell, line| cell
                                            .child(div().w(px(36.)).pr_1().flex_shrink_0().text_right()
                                                .text_color(rgb(theme.fg[1]))
                                                .child(number(if old { line.old } else { line.new })))
                                            .when(show_owner && !old, |cell| {
                                                let owner = (line.mark == '+').then(|| flow.is_ai(&file.path, &line.text)).flatten();
                                                cell.child(div().w(px(22.)).flex_shrink_0()
                                                    .text_size(crate::theme::TEXT_MICRO)
                                                    .text_color(rgb(if owner == Some(true) { theme.accent } else { theme.fg[1] }))
                                                    .children(owner.map(|ai| if ai { "AI" } else { "手" })))
                                            })
                                            .child(prepare(line)))
                                };
                                div().flex().w_full().h(theme::DIFF_LINE_H)
                                    .child(cell(left, true))
                                    .child(div().w(px(1.)).h_full().flex_shrink_0().bg(rgb(theme.line)))
                                    .child(cell(right, false))
                            })).into_any_element()
                    } else {
                        div().id("diff-lines").overflow_x_scroll()
                            .font_family(crate::theme::font_mono())
                            .text_size(crate::theme::TEXT_XS)
                            .children(lines.iter().map(|line| {
                                let owner = (line.mark == '+').then(|| flow.is_ai(&file.path, &line.text)).flatten();
                                div().flex().items_center().h(theme::DIFF_LINE_H).whitespace_nowrap().min_w_full()
                                    .when_some(tint(line.mark), |row, color| row.bg(color))
                                    .children([line.old, line.new].map(|n| div().w(px(36.)).pr_1().flex_shrink_0()
                                        .text_right().text_color(rgb(theme.fg[1])).child(number(n))))
                                    .when(show_owner, |row| row.child(div().w(px(22.)).flex_shrink_0()
                                        .text_size(crate::theme::TEXT_MICRO)
                                        .text_color(rgb(if owner == Some(true) { theme.accent } else { theme.fg[1] }))
                                        .children(owner.map(|ai| if ai { "AI" } else { "手" }))))
                                    .child(div().w(px(18.)).flex_shrink_0().child(line.mark.to_string()))
                                    .child(prepare(line))
                            })).into_any_element()
                    })
            }))
            .when(total > PATCH_PAGE_LINES, |body| body.child(
                div().flex().items_center().gap_1().p_1()
                    .children([
                        ("diff-prev", "前の行", page.checked_sub(1)),
                        ("diff-next", "次の行", (end < total).then_some(page + 1)),
                    ].into_iter().filter_map(|(id, label, target)| {
                        let target = target?;
                        let key = key.clone();
                        let sha = commit.map(str::to_owned);
                        Some(toolbar_button(id, label, label, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                let state = &mut root.project_git;
                                if let Some(sha) = &sha {
                                    state.flow.set_commit_page(sha, &key.0, target);
                                    cx.notify();
                                    return;
                                }
                                state.display.insert(key.clone(), FileDisplay { open: true, page: target });
                                state.list.0.scroll_to(gpui::ListOffset {
                                    item_ix: index,
                                    offset_in_item: px(0.),
                                });
                                cx.notify();
                            })))
                    }))))
            .into_any_element()
    }

    /// 開いているファイルの変更箇所へ順に移る。
    pub(super) fn step_diff_change(&mut self, forward: bool) {
        if self.panel_tab() != Some(PanelTab::Diff) {
            return;
        }
        let state = &self.project_git;
        let Some(Ok(files)) = &state.files else { return };
        let rem = theme::text_rem_size(self.fill.prefs.text_size);
        let (line, hunk, file_head) = (
            theme::DIFF_LINE_H.to_pixels(rem), theme::DIFF_HUNK_H.to_pixels(rem), theme::DIFF_FILE_H.to_pixels(rem),
        );
        let mut targets = Vec::new();
        for (file_index, file) in files.iter().enumerate() {
            if !state.open(file, files.len()) {
                continue;
            }
            let patch = if file.untracked {
                state.patches.get(&file.path).and_then(|patch| patch.result.as_ref().ok())
            } else {
                Some(file)
            };
            let Some(patch) = patch else { continue };
            let filtered = self.fill.prefs.diff_ignore_whitespace.then(|| project_git::ignore_whitespace(patch));
            let patch = filtered.as_ref().unwrap_or(patch);
            let page = state.display.get(&(file.path.clone(), file.untracked)).map_or(0, |display| display.page);
            let mut offset = file_head + line * patch.summary.len() as f32;
            for (hunk_index, lines) in page_slices(patch, page).1 {
                targets.push((file_index, hunk_index, offset));
                let rows = if self.fill.prefs.diff_split { project_git::split_rows(lines).len() } else { lines.len() };
                offset += hunk + line * rows as f32;
            }
        }
        let current = state.change_cursor;
        let target = if forward {
            targets.iter().find(|(file, hunk, _)| current.is_none_or(|cursor| (*file, *hunk) > cursor)).or(targets.first())
        } else {
            targets.iter().rev().find(|(file, hunk, _)| current.is_some_and(|cursor| (*file, *hunk) < cursor)).or(targets.last())
        };
        let Some(&(file, hunk, offset)) = target else { return };
        let state = &mut self.project_git;
        state.change_cursor = Some((file, hunk));
        state.list.0.scroll_to(gpui::ListOffset { item_ix: file, offset_in_item: offset });
    }

    pub(super) fn open_diff_file(&mut self, path: &Path) -> Result<(), String> {
        let project = self.terminal_project()?;
        let repo = &self.project_git.branches.as_ref().ok_or("Git リポジトリがありません")?.root;
        let repo = ProjectDirectory::new(repo, project.location.clone())?;
        let root = hisyocode_core::project_files::filesystem_root(&repo)?;
        self.load_file_view(&root.join(path))
    }

    fn comment_at(&mut self, path: PathBuf, line: u32) -> Result<(), String> {
        let project = self.terminal_project()?;
        self.edit_settings_key("diff.comment");
        self.palette.argument = Some(("diff.comment", "コメントを入力"));
        self.project_git.comment = Some((project, path, line));
        Ok(())
    }

    pub(super) fn clear_diff_comment_target(&mut self) {
        self.project_git.comment = None;
    }

    pub(super) fn save_hunk_comment(&self, body: &str) -> Option<Result<(), String>> {
        let (project, path, line) = self.project_git.comment.as_ref()?;
        Some((|| {
            if self.terminal_project().as_ref() != Ok(project) {
                return Err("作業場所が変わりました".into());
            }
            let path = hisyocode_core::project_files::relative_label(path);
            let (project, line, body) = (project.clone(), *line, body.to_owned());
            self.save_state_file("diff.comment.add", move || {
                let cwd = hisyocode_core::project_files::filesystem_root(&project)?;
                hisyocode_core::diff_comments::add(&hisyocode_core::sys::home_dir(), &cwd, &path, line, &body).map(|_| ())
            })
        })())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::TurnStatus;

    #[test]
    fn returning_untracked_file_starts_closed() {
        let path = PathBuf::from("new.txt");
        let file = || FileDiff {
            path: path.clone(), deleted: false, untracked: true, added: 1, removed: 0,
            hunks: Vec::new(), summary: Vec::new(),
        };
        let mut state = ProjectGit::default();
        let mut reload = Vec::new();
        state.set_files(Ok(vec![file()]), &mut reload);
        state.display.insert((path.clone(), true), FileDisplay { open: true, page: 1 });
        state.set_files(Ok(vec![file()]), &mut reload);
        assert!(state.open(&file(), 1));
        state.set_files(Ok(Vec::new()), &mut reload);
        state.set_files(Ok(vec![file()]), &mut reload);
        assert!(!state.open(&file(), 1));
    }

    #[test]
    fn diff_visibility_is_shared_between_projects() {
        let session = |id: &str, cwd: &str| {
            let mut session = super::super::tests::session(id, id, TurnStatus::Completed);
            session.cwd = Some(cwd.into());
            session
        };
        let sessions = vec![session("one", "/project/one"), session("same", "/project/one"), session("two", "/project/two")];
        let mut root = RootView::with_sessions(sessions.clone());
        root.list.select(0);
        root.show_panel_tab(PanelTab::Diff);
        root.list.select(1);
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        root.list.select(2);
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        root.list.select(0);
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        root.toggle_right_panel();
        assert_eq!(root.panel_tab(), None);
        root.toggle_right_panel();
        assert_eq!(root.panel_tab(), Some(PanelTab::Diff));
        assert_eq!(RootView::with_sessions(sessions).panel_tab(), None);
    }
}

/// 起点の表示名。ローカルブランチは名前、コミットは先頭 8 文字。
fn base_label(base: &str) -> &str {
    let name = base.strip_prefix("refs/heads/").unwrap_or(base);
    if name.len() == 40 && name.bytes().all(|b| b.is_ascii_hexdigit()) { &name[..8] } else { name }
}
