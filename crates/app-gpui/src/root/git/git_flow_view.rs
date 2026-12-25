//! 同期・競合の片づけ・コミット履歴・blame・AI 行の印。

use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{AnyElement, ClickEvent, Context, div, rgb};
use hisyocode_core::git::git_flow::{self, Action, BlameLine, Commit, FlowState};
use hisyocode_core::git::project_git::FileDiff;
use hisyocode_core::terminal::ProjectDirectory;

use super::{RootView, Theme, project_terminal::ProjectTarget, right_panel::PanelTab, toolbar_button};
use crate::{theme, ui::{self, ButtonVariant, Icon}};

const HISTORY_LIMIT: usize = 300;
const FRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);

#[derive(Default)]
pub(in crate::root) struct GitFlow {
    pub(in crate::root) state: Option<FlowState>,
    pub(in crate::root) history_open: bool,
    history: Option<Result<Vec<Commit>, String>>,
    history_loading: bool,
    opened: Option<String>,
    opened_files: Option<(String, Result<Vec<FileDiff>, String>)>,
    opened_loading: bool,
    /// コミットの差分の表示位置。作業ツリーの差分とは別に持つ。
    commit_pages: HashMap<(String, PathBuf), usize>,
    history_scroll: gpui::ScrollHandle,
    fresh_at: Option<Instant>,
    /// 作業フォルダごとの AI 行の記録。差分パネルの開閉やブランチの変更では消えない。
    ai: HashMap<PathBuf, AiLines>,
    root: Option<PathBuf>,
    baselined: HashSet<PathBuf>,
    /// 前回の差分読み込みの開始時にエージェントが動いていた作業フォルダ。
    agent_prev: HashSet<PathBuf>,
    /// 選ばれていない間にエージェントが動いていたフォルダ。そこで増えた行の持ち主は分からない。
    away: HashSet<PathBuf>,
    pub(in crate::root) blame_on: bool,
    blame: Option<BlameView>,
}

/// 追加行の持ち主。見ていない間に増えた行は分からないので印を付けない。
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(in crate::root) enum Author {
    Hand,
    Agent,
    Unknown,
}

struct BlameView {
    path: PathBuf,
    stamp: usize,
    revision: usize,
    lines: Option<Result<Arc<Vec<BlameLine>>, String>>,
}

#[derive(Default)]
struct AiLines {
    ai: Arc<HashSet<u64>>,
    hand: HashSet<u64>,
    seen: HashSet<u64>,
}

fn line_key(text: &str) -> Option<u64> {
    let text = text.trim();
    (text.chars().count() >= 3).then(|| {
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        hasher.finish()
    })
}

impl GitFlow {
    pub(in crate::root) fn clear(&mut self) {
        let kept = Self {
            fresh_at: self.fresh_at,
            blame_on: self.blame_on,
            ai: std::mem::take(&mut self.ai),
            baselined: std::mem::take(&mut self.baselined),
            agent_prev: std::mem::take(&mut self.agent_prev),
            away: std::mem::take(&mut self.away),
            root: self.root.take(),
            ..Self::default()
        };
        *self = kept;
    }

    pub(in crate::root) fn set_root(&mut self, root: Option<PathBuf>) {
        self.root = root;
    }

    /// 作業フォルダの差分を一度でも読んだか。読む前の行は自分の行になる。
    pub(in crate::root) fn is_baselined(&self, root: &Path) -> bool {
        self.baselined.contains(root)
    }

    pub(in crate::root) fn mark_baselined(&mut self, root: &Path) {
        self.baselined.insert(root.to_path_buf());
    }

    /// この作業フォルダの追加行を、いま誰のものとして記録するか。
    pub(in crate::root) fn author(&self, root: &Path, busy: bool) -> Author {
        if busy || self.agent_prev.contains(root) {
            Author::Agent
        } else if self.away.iter().any(|cwd| cwd.starts_with(root)) {
            Author::Unknown
        } else {
            Author::Hand
        }
    }

    pub(in crate::root) fn agent_ran(&self, root: &Path) -> bool {
        self.agent_prev.contains(root)
    }

    pub(in crate::root) fn set_agent_prev(&mut self, root: &Path, busy: bool) {
        if busy {
            self.agent_prev.insert(root.to_path_buf());
        } else {
            self.agent_prev.remove(root);
        }
    }

    /// 選ばれていない作業フォルダで動いているエージェントの cwd を覚える。選ばれたら `settle_away` で消す。
    pub(in crate::root) fn note_away(&mut self, busy_cwds: impl IntoIterator<Item = PathBuf>, selected: Option<&Path>) {
        self.away.extend(busy_cwds.into_iter().filter(|cwd| selected.is_none_or(|root| !cwd.starts_with(root))));
    }

    pub(in crate::root) fn settle_away(&mut self, root: &Path) {
        self.away.retain(|cwd| !cwd.starts_with(root));
    }

    fn key_path(&self, path: &Path) -> Option<PathBuf> {
        self.root.as_ref().map(|root| root.join(path))
    }

    pub(in crate::root) fn reload_history(&mut self) {
        self.history = None;
        self.opened_files = None;
        self.commit_pages.clear();
    }

    pub(in crate::root) fn commit_page(&self, sha: &str, path: &Path) -> usize {
        self.commit_pages.get(&(sha.to_owned(), path.to_path_buf())).copied().unwrap_or(0)
    }

    pub(in crate::root) fn set_commit_page(&mut self, sha: &str, path: &Path, page: usize) {
        self.commit_pages.insert((sha.to_owned(), path.to_path_buf()), page);
    }

    /// 開いたコミットの行が履歴にあれば、見える位置へ送る。
    fn scroll_to_opened(&self) {
        let Some(Ok(commits)) = &self.history else { return };
        if let Some(index) = commits.iter().position(|commit| Some(commit.sha.as_str()) == self.opened.as_deref()) {
            self.history_scroll.scroll_to_top_of_item(index);
        }
    }

    /// 作業フォルダの差分に現れた追加行を、持ち主ごとに覚える。`Unknown` は印を付けない。
    pub(in crate::root) fn record(&mut self, path: &Path, file: &FileDiff, author: Author) {
        let Some(key) = self.key_path(path) else { return };
        let lines = self.ai.entry(key).or_default();
        let mut added = Vec::new();
        for line in file.hunks.iter().flat_map(|hunk| &hunk.lines).filter(|line| line.mark == '+') {
            let Some(key) = line_key(&line.text) else { continue };
            if lines.seen.insert(key) {
                match author {
                    Author::Agent => added.push(key),
                    Author::Hand => {
                        lines.hand.insert(key);
                    }
                    Author::Unknown => {}
                }
            }
        }
        if !added.is_empty() {
            Arc::make_mut(&mut lines.ai).extend(added);
        }
    }

    pub(in crate::root) fn tracks(&self, path: &Path) -> bool {
        self.key_path(path).and_then(|key| self.ai.get(&key)).is_some_and(|lines| !lines.ai.is_empty())
    }

    pub(in crate::root) fn is_ai(&self, path: &Path, text: &str) -> Option<bool> {
        let key = line_key(text)?;
        let lines = self.key_path(path).and_then(|path| self.ai.get(&path))?;
        if lines.ai.contains(&key) {
            Some(true)
        } else {
            lines.hand.contains(&key).then_some(false)
        }
    }

    fn ai_marks(&self, path: &Path) -> Option<Arc<HashSet<u64>>> {
        self.key_path(path).and_then(|key| self.ai.get(&key)).map(|lines| lines.ai.clone()).filter(|marks| !marks.is_empty())
    }
}

impl RootView {
    /// 実行中のスレッドが、このリポジトリの中で動いているか。
    pub(in crate::root) fn repo_busy(&self, repo_root: &Path) -> bool {
        self.busy_cwds().any(|cwd| cwd.starts_with(repo_root))
    }

    /// 実行中のスレッドの作業フォルダ。
    pub(in crate::root) fn busy_cwds(&self) -> impl Iterator<Item = PathBuf> + '_ {
        self.list.sessions.iter().filter(|session| {
            let status = self.live.thread_info(&session.id.0).map(|info| info.status);
            if let Some(status) = status {
                matches!(status, hisyocode_core::agent::SessionStatus::Running | hisyocode_core::agent::SessionStatus::WaitingApproval)
            } else {
                session.turns.last().is_some_and(|turn| matches!(turn.status,
                    hisyocode_core::session::TurnStatus::Running | hisyocode_core::session::TurnStatus::WaitingApproval))
            }
        }).filter_map(|session| session.cwd.clone())
    }

    pub(in crate::root) fn run_git_flow(&mut self, action: Action, cx: &mut Context<Self>) -> Result<(), String> {
        let Some(ProjectTarget::Local(project)) = self.project_git.project.clone() else {
            return Err("この作業場所では使えません".into());
        };
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move { git_flow::run(&project, &action) }).await;
            let _ = view.update(cx, |root, cx| {
                root.project_git.dirty = true;
                root.project_git.flow.reload_history();
                match result {
                    Ok(text) => {
                        if !text.is_empty() {
                            root.fill.note(text);
                        }
                    }
                    Err(error) => root.last_error = Some(error),
                }
                cx.notify();
            });
        }).detach();
        Ok(())
    }

    fn ask_ai_to_resolve(&mut self) -> Result<(), String> {
        let state = self.project_git.flow.state.as_ref().ok_or("途中の操作がありません")?;
        let operation = state.operation.ok_or("途中の操作がありません")?;
        let files = state.conflicts.iter().map(|path| format!("- {}", path.display())).collect::<Vec<_>>().join("\n");
        let prompt = format!(
            "{}の途中で競合しています。次のファイルの競合を解決してください。解決したら git add までにして、続行は私が行います。\n{files}",
            operation.label(),
        );
        self.composer.insert_text(&prompt);
        self.focus_composer();
        Ok(())
    }

    pub(in crate::root) fn open_commit(&mut self, sha: String, cx: &mut Context<Self>) {
        self.show_panel_tab(PanelTab::Diff);
        let flow = &mut self.project_git.flow;
        flow.history_open = true;
        flow.opened = Some(sha);
        flow.scroll_to_opened();
        cx.notify();
    }

    /// 履歴・コミットの差分・blame の読み込みと、既定ブランチの定期更新。
    pub(in crate::root) fn sync_git_flow(&mut self, cx: &mut Context<Self>) {
        let Some(ProjectTarget::Local(project)) = self.project_git.project.clone() else { return };
        if self.project_git.branches.is_none() {
            return;
        }
        let revision = self.project_git.revision;
        let keep_fresh = self.fill.prefs.keep_default_fresh;
        let preview = self.active_preview_path();
        let blame_revision = self.project_git.content_revision;
        let flow = &mut self.project_git.flow;
        if flow.history_open && flow.history.is_none() && !flow.history_loading {
            flow.history_loading = true;
            let project = project.clone();
            cx.spawn(async move |view, cx| {
                let result = cx.background_executor().spawn(async move { git_flow::log(&project, HISTORY_LIMIT) }).await;
                let _ = view.update(cx, |root, cx| {
                    let flow = &mut root.project_git.flow;
                    flow.history_loading = false;
                    if root.project_git.revision == revision {
                        root.project_git.flow.history = Some(result);
                        root.project_git.flow.scroll_to_opened();
                    }
                    cx.notify();
                });
            }).detach();
        }
        let flow = &mut self.project_git.flow;
        if let Some(sha) = flow.opened.clone().filter(|_| flow.history_open) {
            if flow.opened_files.as_ref().is_none_or(|(loaded, _)| *loaded != sha) && !flow.opened_loading {
                flow.opened_loading = true;
                let project = project.clone();
                cx.spawn(async move |view, cx| {
                    let target = sha.clone();
                    let result = cx.background_executor().spawn(async move { git_flow::commit_files(&project, &target) }).await;
                    let _ = view.update(cx, |root, cx| {
                        let flow = &mut root.project_git.flow;
                        flow.opened_loading = false;
                        if root.project_git.revision == revision {
                            root.project_git.flow.opened_files = Some((sha, result));
                        }
                        cx.notify();
                    });
                }).detach();
            }
        }
        let flow = &mut self.project_git.flow;
        if !flow.blame_on {
            flow.blame = None;
        }
        let wanted = preview.filter(|_| flow.blame_on);
        if let Some((path, stamp)) = wanted {
            if flow.blame.as_ref().is_none_or(|view| view.path != path || view.stamp != stamp || view.revision != blame_revision) {
                flow.blame = Some(BlameView { path: path.clone(), stamp, revision: blame_revision, lines: None });
                let location = project.location.clone();
                cx.spawn(async move |view, cx| {
                    let target = path.clone();
                    let result = cx.background_executor().spawn(async move {
                        let name = target.file_name().ok_or("ファイルを確認してください")?;
                        let dir = ProjectDirectory::new(target.parent().unwrap_or(Path::new("")), location)?;
                        git_flow::blame(&dir, Path::new(name)).map(Arc::new)
                    }).await;
                    let _ = view.update(cx, |root, cx| {
                        if let Some(blame) = root.project_git.flow.blame.as_mut().filter(|blame| blame.path == path && blame.stamp == stamp && blame.revision == blame_revision) {
                            if let Err(error) = &result {
                                hisyocode_core::dlog::err("git_flow.blame", error);
                            }
                            blame.lines = Some(result);
                        }
                        cx.notify();
                    });
                }).detach();
            }
        }
        if keep_fresh && self.project_git.flow.fresh_at.is_none_or(|at| at.elapsed() >= FRESH_INTERVAL) {
            self.project_git.flow.fresh_at = Some(Instant::now());
            cx.spawn(async move |view, cx| {
                let result = cx.background_executor().spawn(async move { git_flow::run(&project, &Action::KeepDefaultFresh) }).await;
                let _ = view.update(cx, |root, cx| {
                    match result {
                        Ok(text) if !text.is_empty() => {
                            root.project_git.dirty = true;
                            root.fill.note(text);
                        }
                        Ok(_) => {}
                        Err(error) => hisyocode_core::dlog::err("git_flow.keep_default_fresh", &error),
                    }
                    cx.notify();
                });
            }).detach();
        }
    }

    pub(in crate::root) fn render_flow_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.terminal_remote() {
            return None;
        }
        let branches = self.project_git.branches.as_ref()?;
        let theme = Theme::current();
        let state = self.project_git.flow.state.as_ref();
        let operation = state.and_then(|state| state.operation);
        let upstream = state.filter(|state| state.upstream.is_some());
        let button = |id: &'static str, label: &'static str, action: Action, cx: &mut Context<Self>| {
            toolbar_button(id, label, label, theme).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.run_git_flow(action.clone(), cx).err();
                cx.notify();
            }))
        };
        let conflicts = state.map(|state| state.conflicts.as_slice()).unwrap_or_default();
        Some(div().id("git-flow").flex().flex_col().flex_shrink_0().gap(theme::SP_1)
            .px(theme::SP_3).py(theme::SP_2).border_b_1().border_color(rgb(theme.line))
            .child(div().flex().flex_wrap().items_center().gap(theme::SP_1)
                .child(ui::icon(Icon::GitBranch, theme::SP_3, theme.fg[1]))
                .child(theme::single_line(branches.current.clone().unwrap_or_else(|| "detached HEAD".into()))
                    .text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])).min_w_0().flex_shrink())
                .when_some(upstream, |row, state| row.child(div().flex_shrink_0().font_family(theme::font_mono())
                    .text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                    .child(format!("↑{} ↓{}", state.ahead, state.behind))))
                .when_some(operation, |row, operation| row.child(div().flex_shrink_0()
                    .text_size(theme::TEXT_XS).text_color(rgb(theme.attention()))
                    .child(format!("{}の途中", operation.label()))))
                .child(div().flex_1())
                .when(operation.is_some(), |row| row
                    .when(!conflicts.is_empty(), |row| row.child(
                        toolbar_button("git-ai-resolve", "AI で解決", "AI で解決", theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.ask_ai_to_resolve().err();
                                cx.notify();
                            }))))
                    .child(button("git-continue", "続行", Action::Continue, cx))
                    .child(button("git-abort", "中止", Action::Abort, cx)))
                .when(operation.is_none(), |row| row
                    .when(upstream.is_some(), |row| row.child(button("git-pull", "プル", Action::Pull, cx)))
                    .child(button("git-sync", "同期", Action::Sync, cx))))
            .when(!conflicts.is_empty(), |bar| bar.child(div().flex().flex_col()
                .children(conflicts.iter().enumerate().map(|(index, path)| {
                    let label = hisyocode_core::project::project_files::relative_label(path);
                    let open = path.clone();
                    toolbar_button(("git-conflict", index), &label, "ファイルを開く", theme)
                        .justify_start().w_full().text_color(rgb(theme.danger))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_diff_file(&open).err();
                            cx.notify();
                        }))
                }))))
            .into_any_element())
    }

    pub(in crate::root) fn render_history(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let flow = &self.project_git.flow;
        match &flow.history {
            None => ui::empty_message(Some("読み込み中…".into()), theme).into_any_element(),
            Some(Err(error)) => div().p(theme::SP_3).child(ui::error_banner_shell(theme)
                .id("history-error").tooltip(theme::tooltip(error.clone()))
                .child("履歴を読み込めません")).into_any_element(),
            Some(Ok(commits)) if commits.is_empty() => ui::empty_message(None, theme).into_any_element(),
            Some(Ok(commits)) => div().id("history-list").flex_1().min_h_0().overflow_y_scroll()
                .track_scroll(&flow.history_scroll)
                .children(flow.opened.as_deref().filter(|sha| !commits.iter().any(|commit| commit.sha == *sha))
                    .map(|sha| div().border_b_1().border_color(rgb(theme.line)).child(self.render_commit_detail(sha, cx))))
                .children(commits.iter().enumerate().map(|(index, commit)| self.render_commit(index, commit, cx)))
                .into_any_element(),
        }
    }

    fn render_commit(&self, index: usize, commit: &Commit, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let flow = &self.project_git.flow;
        let open = flow.opened.as_deref() == Some(commit.sha.as_str());
        let sha = commit.sha.clone();
        let age = crate::settings::mcp_settings::relative_age(u64::try_from(commit.time).unwrap_or(0));
        div().id(("commit", index)).border_b_1().border_color(rgb(theme.line))
            .child(ui::button_shell(("commit-row", index), ButtonVariant::Ghost, open, true, theme)
                .h_auto().min_h(theme::CONTROL_SM_H).w_full().px(theme::SP_2).py(theme::SP_1).gap(theme::SP_2).justify_start()
                .child(div().flex_shrink_0().font_family(theme::font_mono()).text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.accent)).child(commit.graph.clone()))
                .children(commit.refs.iter().take(3).map(|name| div().flex_shrink_0().px(theme::SP_1)
                    .rounded(theme::R_XS).bg(rgb(theme.bg[2])).text_size(theme::TEXT_MICRO)
                    .text_color(rgb(theme.fg[1])).child(name.clone())))
                .child(theme::single_line(commit.subject.clone()).flex_1().min_w_0()
                    .text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])))
                .child(div().flex_shrink_0().text_size(theme::TEXT_MICRO).text_color(rgb(theme.fg[1]))
                    .child(format!("{} · {age}", commit.author)))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    let flow = &mut root.project_git.flow;
                    flow.opened = if flow.opened.as_deref() == Some(sha.as_str()) { None } else { Some(sha.clone()) };
                    cx.notify();
                })))
            .when(open, |row| row.child(self.render_commit_detail(&commit.sha, cx)))
            .into_any_element()
    }

    fn render_commit_detail(&self, sha: &str, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let flow = &self.project_git.flow;
        let actions = [("commit-pick", "取り込む", true), ("commit-revert", "取り消す", false)].map(|(id, label, pick)| {
            let sha = sha.to_owned();
            toolbar_button(id, label, label, theme).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                let action = if pick { Action::CherryPick { sha: sha.clone() } } else { Action::Revert { sha: sha.clone() } };
                root.last_error = root.run_git_flow(action, cx).err();
                cx.notify();
            }))
        });
        div().flex().flex_col().bg(rgb(theme.bg[1]))
            .child(div().flex().items_center().gap(theme::SP_1).px(theme::SP_2).py(theme::SP_1)
                .child(div().font_family(theme::font_mono()).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                    .child(sha[..sha.len().min(10)].to_owned()))
                .child(div().flex_1())
                .children(actions))
            .child(match flow.opened_files.as_ref().filter(|(loaded, _)| loaded == sha) {
                None => div().px(theme::SP_2).py(theme::SP_1).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                    .child("読み込み中…").into_any_element(),
                Some((_, Err(error))) => div().px(theme::SP_2).py(theme::SP_1).text_size(theme::TEXT_XS)
                    .text_color(rgb(theme.danger)).child(error.clone()).into_any_element(),
                Some((_, Ok(files))) => div().flex().flex_col().children(files.iter().enumerate().map(|(index, file)| {
                    let name = hisyocode_core::project::project_files::relative_label(&file.path);
                    div().id(("commit-file", index)).border_t_1().border_color(rgb(theme.line))
                        .child(div().flex().items_center().gap_1().px(theme::SP_2).py(theme::SP_1)
                            .child(ui::icon(Icon::FileDiff, theme::SP_3, theme.fg[1]))
                            .child(theme::single_line(name).flex_1().min_w_0().text_size(theme::TEXT_XS)
                                .text_color(rgb(theme.fg[0])))
                            .when(file.added > 0, |header| header.child(div().text_color(rgb(theme.success))
                                .text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).child(format!("+{}", file.added))))
                            .when(file.removed > 0, |header| header.child(div().text_color(rgb(theme.danger))
                                .text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).child(format!("−{}", file.removed)))))
                        .child(self.render_patch(index, file, flow.commit_page(sha, &file.path), Some(sha), cx))
                })).into_any_element(),
            })
            .into_any_element()
    }

    /// プレビューに出す行ごとの作者と AI 行の印。
    pub(in crate::root) fn preview_git_marks(&self, path: &Path) -> (Option<Arc<Vec<BlameLine>>>, Option<Arc<HashSet<u64>>>) {
        let flow = &self.project_git.flow;
        let blame = flow.blame.as_ref().filter(|view| view.path == path && flow.blame_on)
            .and_then(|view| view.lines.as_ref()).and_then(|lines| lines.as_ref().ok()).cloned();
        let relative = self.project_git.branches.as_ref().and_then(|branches| path.strip_prefix(&branches.root).ok());
        (blame, relative.and_then(|relative| flow.ai_marks(relative)))
    }
}

pub(in crate::root) fn key_of(text: &str) -> Option<u64> {
    line_key(text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::git::project_git::{Hunk, Line};

    fn diff(path: &str, added: &[&str]) -> FileDiff {
        FileDiff {
            path: path.into(), deleted: false, untracked: false, added: added.len(), removed: 0, summary: Vec::new(),
            hunks: vec![Hunk {
                header: "@@".into(),
                lines: added.iter().enumerate().map(|(index, text)| Line {
                    old: None, new: Some(index as u32 + 1), mark: '+', text: (*text).into(),
                }).collect(),
            }],
        }
    }

    #[test]
    fn added_lines_are_owned_by_whoever_was_working_when_they_appeared() {
        let mut flow = GitFlow::default();
        let path = Path::new("a.rs");
        flow.set_root(Some("/repo".into()));
        flow.record(path, &diff("a.rs", &["let agent = 1;"]), Author::Agent);
        flow.record(path, &diff("a.rs", &["let agent = 1;", "let mine = 2;"]), Author::Hand);
        flow.record(path, &diff("a.rs", &["let agent = 1;", "let mine = 2;", "let later = 3;"]), Author::Agent);
        assert_eq!(flow.is_ai(path, "  let agent = 1;"), Some(true));
        assert_eq!(flow.is_ai(path, "let mine = 2;"), Some(false));
        assert_eq!(flow.is_ai(path, "let later = 3;"), Some(true));
        assert_eq!(flow.is_ai(path, "}"), None);
        assert!(flow.tracks(path));
        assert!(!flow.tracks(Path::new("b.rs")));
        flow.clear();
        flow.set_root(Some("/other".into()));
        assert!(!flow.tracks(path));
        flow.set_root(Some("/repo".into()));
        assert_eq!(flow.is_ai(path, "let agent = 1;"), Some(true));
    }

    #[test]
    fn lines_added_while_the_folder_was_not_selected_get_no_owner() {
        let mut flow = GitFlow::default();
        let path = Path::new("a.rs");
        let root = Path::new("/repo");
        flow.set_root(Some(root.into()));
        flow.note_away([PathBuf::from("/repo/sub")], Some(Path::new("/other")));
        assert_eq!(flow.author(root, false), Author::Unknown);
        flow.record(path, &diff("a.rs", &["let away = 1;"]), flow.author(root, false));
        assert_eq!(flow.is_ai(path, "let away = 1;"), None);
        flow.settle_away(root);
        assert_eq!(flow.author(root, false), Author::Hand);
        assert!(!flow.tracks(path));
    }

    #[test]
    fn an_agent_running_in_the_selected_folder_is_not_away() {
        let mut flow = GitFlow::default();
        flow.note_away([PathBuf::from("/repo/sub")], Some(Path::new("/repo")));
        assert_eq!(flow.author(Path::new("/repo"), false), Author::Hand);
    }

    #[test]
    fn agent_prev_belongs_to_each_folder() {
        let mut flow = GitFlow::default();
        flow.set_agent_prev(Path::new("/a"), true);
        assert_eq!(flow.author(Path::new("/a"), false), Author::Agent);
        assert_eq!(flow.author(Path::new("/b"), false), Author::Hand);
        flow.clear();
        assert!(!flow.agent_ran(Path::new("/b")));
        assert!(flow.agent_ran(Path::new("/a")));
        flow.set_agent_prev(Path::new("/a"), false);
        assert_eq!(flow.author(Path::new("/a"), false), Author::Hand);
    }
}
