//! Composer branch controls and the working-tree diff panel.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, StyledText, div, px, rgb};
use hisyocode_core::project_git::{self, Branches, FileDiff};
use hisyocode_core::terminal::ProjectDirectory;
use hisyocode_core::watch::ProjectWatcher;

use super::{RootView, Theme, file_preview::Syntax, toolbar_button};

#[derive(Default)]
pub(super) struct ProjectGit {
    project: Option<ProjectDirectory>,
    revision: usize,
    pub(super) branches: Option<Branches>,
    last_read: Option<Instant>,
    reading: bool,
    dirty: bool,
    pub(super) switching: bool,
    pub(super) picker: bool,
    open_projects: HashSet<String>,
    files: Option<Result<Vec<FileDiff>, String>>,
    watcher: Option<ProjectWatcher>,
    collapsed: HashSet<PathBuf>,
    comment: Option<(ProjectDirectory, PathBuf, u32)>,
}

impl RootView {
    pub(super) fn sync_project_git(&mut self, cx: &mut Context<Self>) {
        let project = self.terminal_project().ok();
        let state = &mut self.project_git;
        if state.project != project {
            state.project = project.clone();
            state.revision += 1;
            state.branches = None;
            state.last_read = None;
            state.reading = false;
            state.picker = false;
            state.files = None;
            state.watcher = None;
            state.collapsed.clear();
        }
        let Some(project) = project else { return };
        if state.reading || state.switching {
            return;
        }
        let diff_open = state.open_projects.contains(&project.key());
        let timed = state.last_read.is_none_or(|last| last.elapsed() >= Duration::from_secs(3));
        let wanted = diff_open && (state.files.is_none() || state.dirty);
        if !timed && !wanted && !state.dirty {
            return;
        }
        state.dirty = false;
        state.reading = true;
        let revision = state.revision;
        let key = project.key();
        let previous = state.branches.as_ref().map(|b| (b.current.clone(), b.changed, b.has_head));
        let mut watcher = state.watcher.take();
        cx.spawn(async move |view, cx| {
            let (branches, files, watcher) = cx.background_executor().spawn(async move {
                let started = Instant::now();
                let branches = project_git::branches(&project).map_err(|err| {
                    hisyocode_core::dlog::err("project_git.branches", &err);
                    err
                });
                let files = match &branches {
                    Ok(Some(branches))
                        if diff_open && (wanted || watcher.is_none()
                            || matches!(project.location, hisyocode_core::agent::location::Location::Wsl { .. })
                            || previous != Some((branches.current.clone(), branches.changed, branches.has_head))) =>
                    {
                        Some(project_git::working_diff(&project, branches).map(|diff| {
                            if watcher.is_none() {
                                watcher = ProjectWatcher::new().map_err(|error| {
                                    hisyocode_core::dlog::err("project_git.watch", &error.to_string());
                                }).ok();
                            }
                            if let Some(watcher) = &mut watcher {
                                watcher.sync(diff.watch);
                            }
                            hisyocode_core::dlog::kv("project_git.diff", &[
                                ("files", &diff.files.len().to_string()),
                                ("ms", &started.elapsed().as_millis().to_string()),
                            ]);
                            diff.files
                        }).map_err(|err| {
                            hisyocode_core::dlog::err("project_git.diff", &err);
                            err
                        }))
                    }
                    Err(error) if diff_open => Some(Err(error.clone())),
                    _ => None,
                };
                (branches.ok().flatten(), files, watcher)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.project_git;
                if state.revision != revision {
                    return;
                }
                state.reading = false;
                state.last_read = Some(Instant::now());
                state.branches = branches;
                if state.open_projects.contains(&key) {
                    if let Some(files) = files {
                        state.files = Some(files);
                    }
                    state.watcher = watcher;
                }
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

    pub(super) fn toggle_diff(&mut self) -> Result<(), String> {
        let key = self.terminal_project()?.key();
        let state = &mut self.project_git;
        if !state.open_projects.remove(&key) {
            state.open_projects.insert(key);
        }
        state.files = None;
        state.watcher = None;
        state.picker = false;
        self.focus_composer();
        Ok(())
    }

    pub(super) fn close_diff(&mut self) -> bool {
        let Ok(project) = self.terminal_project() else { return false };
        if self.project_git.open_projects.remove(&project.key()) {
            self.project_git.files = None;
            self.project_git.watcher = None;
            true
        } else {
            false
        }
    }

    pub(super) fn diff_panel_width(&self, available: f32) -> f32 {
        self.open_diff_project().map_or(0., |key| self.saved_diff_width(&key, available))
    }

    fn open_diff_project(&self) -> Option<String> {
        self.project_git.branches.as_ref()?;
        let key = self.terminal_project().ok()?.key();
        self.project_git.open_projects.contains(&key).then_some(key)
    }

    pub(super) fn render_diff_toggle(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.project_git.branches.is_none() {
            return div().into_any_element();
        }
        let theme = Theme::current();
        toolbar_button("project-diff-toggle", "差分", "作業中の差分", theme)
            .when(self.open_diff_project().is_some(), |button| button.text_color(rgb(theme.accent)))
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                let _ = root.dispatch("diff.toggle");
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn fresh_worktree(&self) -> bool {
        self.new_thread.workspace.is_none()
            && self.new_thread.worktree.unwrap_or_else(|| self.resolved_features().auto_worktree)
            && self.project_git.branches.as_ref().is_some_and(|b| b.has_head)
            && self.project_git.project.as_ref() == self.terminal_project().ok().as_ref()
    }

    fn change_branch(&mut self, name: String, create: bool) -> Result<(), String> {
        self.project_git.picker = false;
        if self.new_thread.open && self.fresh_worktree() {
            self.new_thread.prepared_worktree = None;
            if create {
                // git validates the new name when starting the worktree.
                self.new_thread.worktree_branch = Some(name);
            } else {
                self.new_thread.worktree_base = Some(name);
            }
            return Ok(());
        }
        let project = self.terminal_project()?;
        let repo = self.project_git.branches.as_ref().ok_or("Git リポジトリが無い")?;
        if self.project_git.switching {
            return Err("ブランチを切り替え中".into());
        }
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
                    dir.cwd.starts_with(&repo.root)
                        && (dir.location == project.location || cfg!(unix))
                })
        }) {
            return Err("この作業場所でスレッドが実行中".into());
        }
        self.queue_remote(move || {
            let result = project_git::switch(&project, &name, create);
            Ok(Box::new(move |root| {
                root.project_git.switching = false;
                root.project_git.dirty = true;
                result
            }))
        })?;
        self.project_git.switching = true;
        Ok(())
    }

    pub(super) fn create_branch(&mut self) -> Result<(), String> {
        let name = self.palette_query();
        if name.is_empty() {
            return Err("ブランチ名が空".into());
        }
        self.change_branch(name, true)
    }

    pub(super) fn render_branch_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(branches) = &self.project_git.branches else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let worktree = self.new_thread.open && self.fresh_worktree();
        let current = branches.current.as_deref().unwrap_or("detached HEAD");
        let branch = if worktree {
            self.new_thread.worktree_base.as_deref().unwrap_or(current)
        } else {
            current
        };
        let label = if self.project_git.switching { "切り替え中…".into() } else { format!("⎇ {branch} ▾") };
        div().id("composer-branch-bar").flex().items_center().gap_1()
            .min_w_0().pb_2().text_size(crate::theme::TEXT_XS)
            .child(div().relative().min_w_0()
                .child(toolbar_button("composer-branch", &label, "ブランチを選ぶ", theme)
                    .max_w(px(220.)).on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.focus_composer();
                        root.project_git.picker = !root.project_git.picker;
                        cx.notify();
                    })))
                .when(self.project_git.picker, |row| row.child(gpui::deferred(
                    gpui::anchored().anchor(gpui::Corner::BottomLeft)
                        .snap_to_window_with_margin(px(8.))
                        .child(div().id("branch-picker").occlude().w(px(248.)).p_1()
                            .rounded(crate::theme::R_MD).bg(rgb(theme.card))
                            .border_1().border_color(rgb(theme.line_strong))
                            .child(div().id("branch-options").max_h(px(210.)).overflow_y_scroll()
                                .children(branches.local.iter().enumerate().map(|(i, name)| {
                                    let name = name.clone();
                                    toolbar_button(("local-branch", i), &name, &name, theme)
                                        .justify_start().max_w_full().my_1()
                                        .when(name == branch, |row| row.text_color(rgb(theme.accent)))
                                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                            root.last_error = root.change_branch(name.clone(), false).err();
                                            cx.notify();
                                        }))
                                })))
                            .child(toolbar_button("create-branch", "新しいブランチ", "新しいブランチ", theme)
                                .justify_start().on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.project_git.picker = false;
                                    root.edit_settings_key("git.createBranch");
                                    if let Some(name) = root.new_thread.worktree_branch.clone().filter(|_| root.fresh_worktree()) {
                                        root.type_text(&name);
                                    }
                                    cx.notify();
                                })))),
                ).with_priority(2))))
            .child(div().id("branch-change-count").text_color(rgb(theme.fg[1]))
                .child(format!("変更 {} 件", branches.changed)))
            .when(self.new_thread.open && self.new_thread.workspace.is_none() && branches.has_head, |row| row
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

    pub(super) fn render_diff_panel(&self, width: f32, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let body = match &self.project_git.files {
            None => div().p_3().child("読み込み中").into_any_element(),
            Some(Err(error)) => div().p_3().text_color(rgb(theme.danger)).child(error.clone()).into_any_element(),
            Some(Ok(files)) if files.is_empty() => div().p_3().child("差分なし").into_any_element(),
            Some(Ok(files)) => div().id("diff-scroll").flex_1().min_h_0().overflow_y_scroll()
                .children(files.iter().enumerate().map(|(index, file)| self.render_file_diff(index, file, cx)))
                .into_any_element(),
        };
        div().id("diff-panel").relative().w(px(width)).h_full().flex().flex_col().flex_shrink_0()
            .bg(rgb(theme.card)).border_l_1().border_color(rgb(theme.line))
            .child(div().flex().items_center().justify_between().h(px(42.)).px_3().flex_shrink_0()
                .border_b_1().border_color(rgb(theme.line)).child("差分")
                .child(toolbar_button("close-diff", "×", "差分を閉じる", theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        let _ = root.dispatch("diff.toggle");
                        cx.notify();
                    }))))
            .child(div().flex().flex_wrap().gap_1().px_2().py_1().flex_shrink_0()
                .child(super::command_button(cx, "diff.turn", "ターンの差分", theme))
                .child(super::command_button(cx, "git.compare", "ブランチを比較", theme))
                .child(super::command_button(cx, "review.guide", "レビュー案内", theme)))
            .child(body)
            .child(div().id("diff-resize").absolute().top_0().bottom_0().left_0().w(px(6.))
                .cursor(gpui::CursorStyle::ResizeLeftRight)
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(
                    move |root, event: &gpui::MouseDownEvent, _, _| root.begin_diff_drag(event.position.x, width),
                )))
            .into_any_element()
    }

    fn render_file_diff(&self, index: usize, file: &FileDiff, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let path = file.path.clone();
        let open_path = path.clone();
        let collapsed = self.project_git.collapsed.contains(&path);
        let name = hisyocode_core::project_files::relative_label(&path);
        let syntax = Syntax::for_path(&path);
        div().id(("diff-file", index)).border_b_1().border_color(rgb(theme.line))
            .child(div().flex().items_center().gap_1().p_1().bg(rgb(theme.bg[1]))
                .child(toolbar_button(("diff-collapse", index), &format!("{} {name}", if collapsed { "▸" } else { "▾" }), &name, theme)
                    .justify_start().flex_1().flex_shrink().min_w_0()
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if !root.project_git.collapsed.remove(&path) {
                            root.project_git.collapsed.insert(path.clone());
                        }
                        cx.notify();
                    })))
                .child(div().text_color(rgb(theme.success)).text_size(crate::theme::TEXT_MICRO).child(format!("+{}", file.added)))
                .child(div().text_color(rgb(theme.danger)).text_size(crate::theme::TEXT_MICRO).child(format!("−{}", file.removed)))
                .when(!file.deleted, |header| header.child(
                    toolbar_button(("diff-view-file", index), "ファイルを開く", "ファイルを開く", theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_diff_file(&open_path).err();
                            cx.notify();
                        })))))
            .when(!collapsed, |section| section
                .children(file.summary.iter().map(|line| div().px_2().py_1().text_size(crate::theme::TEXT_XS).child(line.clone())))
                .children(file.hunks.iter().enumerate().map(|(i, hunk)| {
                    let path = file.path.clone();
                    let line = hunk.lines.iter().find(|line| line.mark == '+').and_then(|line| line.new)
                        .or_else(|| hunk.lines.iter().find_map(|line| line.new))
                        .or_else(|| hunk.lines.iter().find_map(|line| line.old));
                    div().id(("diff-hunk", i))
                        .child(div().flex().items_center().gap_1().px_2().py_1().bg(rgb(theme.bg[2]))
                            .text_color(rgb(theme.fg[1])).text_size(crate::theme::TEXT_XS)
                            .child(crate::theme::single_line(hunk.header.clone()).flex_1())
                            .when_some(line, |header, line| header.child(
                                toolbar_button("diff-comment-hunk", "コメント", "差分にコメント", theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error = root.comment_at(path.clone(), line).err();
                                        cx.notify();
                                    })))))
                        .child(div().id("diff-lines").overflow_x_scroll()
                            .font_family(crate::theme::font_mono())
                            .text_size(crate::theme::TEXT_XS)
                            .children(hunk.lines.iter().map(|line| {
                                let text = line.text.replace('\t', "    ").trim_end_matches('\r').to_owned();
                                let colors = syntax.map_or_else(Vec::new, |syntax| syntax.highlights(&text, theme));
                                let number = |value: Option<u32>| value.map(|n| n.to_string()).unwrap_or_default();
                                div().flex().whitespace_nowrap().min_w_full()
                                    .when(line.mark == '+', |row| row.bg(Theme::mix(theme.success, theme.card, 13)))
                                    .when(line.mark == '-', |row| row.bg(Theme::mix(theme.danger, theme.card, 13)))
                                    .children([line.old, line.new].map(|n| div().w(px(36.)).pr_1().flex_shrink_0()
                                        .text_right().text_color(rgb(theme.fg[1])).child(number(n))))
                                    .child(div().w(px(18.)).flex_shrink_0().child(line.mark.to_string()))
                                    .child(StyledText::new(text).with_highlights(colors))
                            })))
                })))
            .into_any_element()
    }

    fn open_diff_file(&mut self, path: &Path) -> Result<(), String> {
        let project = self.terminal_project()?;
        let repo = &self.project_git.branches.as_ref().ok_or("Git リポジトリが無い")?.root;
        let repo = ProjectDirectory::new(repo, project.location.clone())?;
        let root = hisyocode_core::project_files::filesystem_root(&repo)?;
        self.load_file_view(&root.join(path))?;
        self.project_files.opened_project = Some(project.key());
        Ok(())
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
                return Err("コメントの作業場所が変わりました".into());
            }
            let path = hisyocode_core::project_files::relative_label(path);
            let cwd = self.diff_comment_cwd()?;
            hisyocode_core::diff_comments::add(&hisyocode_core::sys::home_dir(), &cwd, &path, *line, body)?;
            Ok(())
        })())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::TurnStatus;

    #[test]
    fn diff_visibility_follows_the_project_only_within_the_current_process() {
        let session = |id: &str, cwd: &str| {
            let mut session = super::super::tests::session(id, id, TurnStatus::Completed);
            session.cwd = Some(cwd.into());
            session
        };
        let sessions = vec![session("one", "/project/one"), session("same", "/project/one"), session("two", "/project/two")];
        let mut root = RootView::with_sessions(sessions.clone());
        root.list.select(0);
        let first = root.terminal_project().unwrap().key();
        root.toggle_diff().unwrap();
        root.list.select(1);
        assert!(root.project_git.open_projects.contains(&root.terminal_project().unwrap().key()));
        root.list.select(2);
        assert!(!root.close_diff());
        assert!(root.project_git.open_projects.contains(&first));
        root.list.select(0);
        assert!(root.close_diff());
        assert!(!root.project_git.open_projects.contains(&first));
        root.toggle_diff().unwrap();
        assert!(RootView::with_sessions(sessions).project_git.open_projects.is_empty());
    }
}
