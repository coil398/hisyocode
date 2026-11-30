use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    div, px, rgb, AnyElement, ClickEvent, Context, Div, FontWeight, MouseButton, MouseDownEvent,
    ScrollHandle,
};
use hisyocode_core::agent::location::Location;
use hisyocode_core::githost::GitHost;
use hisyocode_core::github::{self, Comment, Data, IssueFilter, Pull, Query, Repository, Run};
use hisyocode_core::pr_open::CheckState;
use hisyocode_core::terminal::ProjectDirectory;

use super::link_menu::{with_link_actions, LinkItem};
use super::right_panel::{panel_scroll, PanelTab};
use super::{input_field, toolbar_button, Focus, InputField, PendingConfirm, RootView, Theme};
use crate::{session_list, theme::single_line};

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const REPOSITORY_INTERVAL: Duration = Duration::from_secs(3);
const JOB_LOG_PAGE_SIZE: usize = 80;

struct SelectedJob {
    id: u64,
    name: String,
    page: usize,
    scroll: ScrollHandle,
}

fn job_log_range(page: usize, total: usize) -> std::ops::Range<usize> {
    let last = total.saturating_sub(1) / JOB_LOG_PAGE_SIZE;
    let start = page.min(last) * JOB_LOG_PAGE_SIZE;
    start..(start + JOB_LOG_PAGE_SIZE).min(total)
}

#[derive(Default)]
struct Refresh {
    started: Option<Instant>,
    busy: bool,
}

impl Refresh {
    fn begin(&mut self, now: Instant, interval: Duration, force: bool) -> bool {
        if self.busy
            || (!force
                && self
                    .started
                    .is_some_and(|at| now.duration_since(at) < interval))
        {
            return false;
        }
        self.busy = true;
        self.started = Some(now);
        true
    }
}

#[derive(Default)]
struct Cached {
    refresh: Refresh,
    data: Option<Data>,
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct RepoKey {
    slug: String,
    distro: Option<String>,
}

impl From<&Repository> for RepoKey {
    fn from(repo: &Repository) -> Self {
        Self {
            slug: repo.slug.clone(),
            distro: match &repo.project.location {
                Location::Native => None,
                Location::Wsl { distro } => Some(distro.to_ascii_lowercase()),
            },
        }
    }
}

#[derive(Default)]
pub(super) struct GithubPanel {
    source: Option<ProjectDirectory>,
    fallback: Option<ProjectDirectory>,
    generation: usize,
    discovery: Refresh,
    repository: Option<Result<Repository, String>>,
    cache: HashMap<RepoKey, HashMap<Query, Cached>>,
    tab: Option<PanelTab>,
    shown: Option<Query>,
    detail: Option<Query>,
    job_log: Option<SelectedJob>,
    issue_filter: IssueFilter,
    pub(super) search: String,
    submitted_search: String,
    runs_on_branch: bool,
    refresh_now: bool,
    rerun: Option<(Repository, u64)>,
}

impl GithubPanel {
    fn repo(&self) -> Option<&Repository> {
        self.repository.as_ref()?.as_ref().ok()
    }

    fn cached(&self, query: &Query) -> Option<&Cached> {
        self.cache.get(&RepoKey::from(self.repo()?))?.get(query)
    }

    fn branch_pr(&self) -> Option<&Pull> {
        let branch = self.repo()?.branch.as_ref()?;
        let Data::Pulls(pulls) = self
            .cached(&Query::BranchPull(branch.clone()))?
            .data
            .as_ref()?
        else {
            return None;
        };
        pulls.iter().find(|pr| pr.is_branch(branch))
    }

    fn list_query(&self, tab: PanelTab) -> Query {
        match tab {
            PanelTab::Issue => Query::Issues(self.issue_filter, self.submitted_search.clone()),
            PanelTab::Pull => Query::Pulls,
            PanelTab::Actions => Query::Runs(
                self.repo()
                    .and_then(|repo| repo.branch.clone())
                    .filter(|_| self.runs_on_branch),
            ),
            _ => unreachable!("GitHub tab"),
        }
    }

    fn visible_detail(&self, tab: PanelTab) -> Option<&Query> {
        self.detail.as_ref().filter(|detail| {
            matches!(
                (tab, detail),
                (PanelTab::Issue, Query::Issue(_))
                    | (PanelTab::Pull, Query::Pull(_))
                    | (PanelTab::Actions, Query::Run(_))
            )
        })
    }
}

impl RootView {
    pub(super) fn github_project(&self) -> Result<ProjectDirectory, String> {
        if self.displaying_web_plugin() {
            if let Some(project) = &self.plugins.context_github {
                return Ok(project.clone());
            }
        }
        if !self.new_thread.open && !self.terminal_remote() {
            if let Some(cwd) = self
                .list
                .selected_session()
                .and_then(|session| session.cwd.as_deref())
            {
                return Self::local_project(cwd, self.composer_location());
            }
        }
        self.terminal_project()
    }

    pub(super) fn sync_github(&mut self, cx: &mut Context<Self>) {
        let tab = self
            .panel_tab()
            .filter(|tab| matches!(tab, PanelTab::Issue | PanelTab::Pull | PanelTab::Actions));
        let header = !self.new_thread.open
            && !self.displaying_hermes()
            && !self.displaying_web_plugin()
            && self.list.selected_session().is_some();
        let source = self.github_project().ok();
        let fallback = self
            .terminal_project()
            .ok()
            .filter(|workspace| Some(workspace) != source.as_ref());
        let state = &mut self.github;
        if state.source != source || state.fallback != fallback {
            state.source = source.clone();
            state.fallback = fallback.clone();
            state.generation += 1;
            state.discovery = Refresh::default();
            state.repository = None;
            state.shown = None;
            state.detail = None;
            state.job_log = None;
            state.search.clear();
            state.submitted_search.clear();
            state.issue_filter = IssueFilter::Open;
            state.runs_on_branch = false;
        }
        let opening = state.tab != tab && tab.is_some();
        state.tab = tab;
        if tab.is_none() {
            state.shown = None;
        }
        let force = opening || std::mem::take(&mut state.refresh_now);
        let clear_issue_focus = tab != Some(PanelTab::Issue)
            || source.is_none()
            || state.repo().is_none()
            || state.visible_detail(PanelTab::Issue).is_some();
        if clear_issue_focus && self.focus == Focus::IssueSearch {
            self.focus_composer();
        }
        let Some(source) = source.filter(|_| tab.is_some() || header) else {
            return;
        };
        let state = &mut self.github;
        let now = Instant::now();
        if state.discovery.begin(now, REPOSITORY_INTERVAL, force) {
            let generation = state.generation;
            cx.spawn(async move |view, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        match github::repository(&source) {
                            Err(error) if error == github::UNSUPPORTED_ORIGIN => {
                                fallback.as_ref().map_or(Err(error), github::repository)
                            }
                            result => result,
                        }
                    })
                    .await;
                let _ = view.update(cx, |root, cx| {
                    let state = &mut root.github;
                    if state.generation != generation {
                        return;
                    }
                    state.discovery.busy = false;
                    if state.repository != Some(result.clone()) {
                        if state.repo().map(RepoKey::from)
                            != result.as_ref().ok().map(RepoKey::from)
                        {
                            state.detail = None;
                            state.job_log = None;
                            state.shown = None;
                        }
                        state.repository = Some(result);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
        let Some(repo) = state.repo().cloned() else {
            return;
        };
        if let Some(tab) =
            tab.filter(|tab| *tab != PanelTab::Actions || repo.host == GitHost::GitHub)
        {
            let list = state.list_query(tab);
            let changed = state.shown.replace(list.clone()).as_ref() != Some(&list);
            let detail = state.visible_detail(tab).cloned();
            let job_log = state
                .job_log
                .as_ref()
                .filter(|_| matches!(detail, Some(Query::Run(_))))
                .map(|job| Query::JobLog(job.id));
            self.fetch_github(&repo, list, now, force || changed, cx);
            if let Some(detail) = detail {
                self.fetch_github(&repo, detail, now, force, cx);
            }
            if let Some(job_log) = job_log {
                self.fetch_github(&repo, job_log, now, force, cx);
            }
        }
        if header || tab == Some(PanelTab::Pull) {
            if let Some(branch) = repo.branch.clone() {
                self.fetch_github(
                    &repo,
                    Query::BranchPull(branch),
                    now,
                    force && tab == Some(PanelTab::Pull),
                    cx,
                );
            }
        }
    }

    fn fetch_github(
        &mut self,
        repo: &Repository,
        query: Query,
        now: Instant,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        let key = RepoKey::from(repo);
        let cached = self
            .github
            .cache
            .entry(key.clone())
            .or_default()
            .entry(query.clone())
            .or_default();
        if !cached.refresh.begin(now, REFRESH_INTERVAL, force) {
            return;
        }
        cached.error = None;
        let target = repo.clone();
        let request = query.clone();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { github::read(&target, &request) })
                .await;
            let _ = view.update(cx, |root, cx| {
                let cached = root
                    .github
                    .cache
                    .entry(key)
                    .or_default()
                    .entry(query)
                    .or_default();
                cached.refresh.busy = false;
                match result {
                    Ok(data) => cached.data = Some(data),
                    Err(error) => cached.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn show_github_detail(&mut self, detail: Query, cx: &mut Context<Self>) {
        self.focus_composer();
        self.github.job_log = None;
        self.github.detail = Some(detail.clone());
        if let Some(repo) = self.github.repo().cloned() {
            self.fetch_github(&repo, detail, Instant::now(), true, cx);
        }
        cx.notify();
    }

    fn show_job_log(&mut self, id: u64, name: String, cx: &mut Context<Self>) {
        self.github.job_log = Some(SelectedJob {
            id,
            name,
            page: 0,
            scroll: ScrollHandle::new(),
        });
        if let Some(repo) = self.github.repo().cloned() {
            self.fetch_github(&repo, Query::JobLog(id), Instant::now(), true, cx);
        }
        cx.notify();
    }

    pub(super) fn github_search_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if self.focus != Focus::IssueSearch
            || self.panel_tab() != Some(PanelTab::Issue)
            || self.palette.open
            || self.settings.open
            || self.pending_confirm.is_some()
        {
            return None;
        }
        match key {
            "enter" => self.submit_issue_search(),
            "backspace" => {
                self.github.search.pop();
            }
            "escape" => self.focus_composer(),
            _ => return None,
        }
        Some(Ok(()))
    }

    fn submit_issue_search(&mut self) {
        self.github.submitted_search = self.github.search.trim().into();
        self.github.detail = None;
        self.github.job_log = None;
        self.github.refresh_now = true;
    }

    fn github_draft(&mut self, repo: &Repository, draft: String) -> Result<(), String> {
        if self.new_thread.open
            && (!self.composer.draft.is_empty() || !self.composer.attachments.is_empty())
        {
            return Err("新規スレッドに下書きがある".into());
        }
        let location = self
            .live
            .locations
            .iter()
            .position(|location| location == &repo.project.location)
            .or_else(|| {
                cfg!(unix)
                    .then(|| {
                        self.live
                            .locations
                            .iter()
                            .position(|location| *location == Location::Native)
                    })
                    .flatten()
            })
            .ok_or("この作業場所が見つからない")?;
        let workspace = self
            .current_workspace()
            .filter(|workspace| {
                Self::local_project(workspace.folder.as_ref(), workspace.location.clone()).as_ref()
                    == Ok(&repo.project)
            })
            .map(|workspace| workspace.id);
        self.open_new_thread()?;
        let location = self.live.locations[location].clone();
        self.set_fresh_location(None, location);
        self.set_fresh_folder(repo.project.cwd.to_string_lossy().into_owned());
        self.new_thread.workspace = workspace;
        self.composer.set_draft(draft);
        Ok(())
    }

    fn ask_github_rerun(&mut self, repo: Repository, id: u64, name: &str) {
        self.github.rerun = Some((repo, id));
        self.pending_confirm = Some(PendingConfirm {
            command: "github.rerun".into(),
            title: "Actions を再実行".into(),
            detail: format!("「{name}」の失敗ジョブを再実行\n実行 #{id}"),
            thread_keys: Vec::new(),
        });
    }

    pub(super) fn confirm_github_rerun(&mut self) -> Result<(), String> {
        let (repo, id) = self
            .github
            .rerun
            .take()
            .ok_or("再実行する Actions がない")?;
        self.queue_remote(move || {
            github::rerun(&repo, id)?;
            Ok(Box::new(move |root| {
                if let Some(cache) = root.github.cache.get_mut(&RepoKey::from(&repo)) {
                    for (query, cached) in cache {
                        if matches!(query, Query::Runs(_)) || *query == Query::Run(id) {
                            cached.refresh.started = None;
                        }
                    }
                }
                root.fill.note("Actions の再実行を依頼した");
                Ok(())
            }))
        })
    }

    pub(super) fn render_github_pr_status(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pr = self.github.branch_pr()?;
        let repo = self.github.repo()?;
        let number = pr.number;
        let item = pull_item(repo, pr);
        let (symbol, color, _) = check_style(pr.checks_state(), theme);
        let (label, tip, color) = if repo.host == GitHost::GitLab {
            (format!("MR !{number}"), pr.title.clone(), theme.fg[1])
        } else {
            (format!("PR #{number} {symbol}"), pr.checks_summary(), color)
        };
        let chip = toolbar_button("github-thread-pr", &label, &tip, theme)
            .debug_selector(|| "github-thread-pr".into())
            .text_color(rgb(color))
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.thread_info_open = false;
                root.show_panel_tab(PanelTab::Pull);
                root.show_github_detail(Query::Pull(number), cx);
            }));
        Some(with_link_actions(chip, item, true, cx).into_any_element())
    }

    pub(super) fn render_github_tab(
        &self,
        tab: PanelTab,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = &self.github;
        let mut panel = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .text_size(crate::theme::TEXT_XS);
        let detail = state.visible_detail(tab);
        let list = state.list_query(tab);
        let job = state
            .job_log
            .as_ref()
            .filter(|_| matches!(detail, Some(Query::Run(_))));
        let log_query = job.map(|job| Query::JobLog(job.id));
        let key = log_query.as_ref().or(detail).unwrap_or(&list);
        let busy = state.cached(key).is_some_and(|cache| cache.refresh.busy)
            || (state.repository.is_none() && state.discovery.busy);
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap_1()
                .px_2()
                .py_1()
                .flex_shrink_0()
                .border_b_1()
                .border_color(rgb(theme.line))
                .when(detail.is_some(), |bar| {
                    bar.child(
                        toolbar_button(
                            "github-back",
                            if job.is_some() {
                                "← ジョブ"
                            } else {
                                "← 一覧"
                            },
                            if job.is_some() {
                                "ジョブに戻る"
                            } else {
                                "一覧に戻る"
                            },
                            theme,
                        )
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                if root.github.job_log.take().is_none() {
                                    root.github.detail = None;
                                }
                                cx.notify();
                            },
                        )),
                    )
                })
                .when_some(state.repo(), |bar, repo| {
                    let slug = repo
                        .slug
                        .split_once('/')
                        .map_or(repo.slug.as_str(), |(_, slug)| slug);
                    bar.child(
                        single_line(slug.to_owned())
                            .flex_1()
                            .text_color(rgb(theme.fg[1])),
                    )
                })
                .child(
                    toolbar_button(
                        "github-refresh",
                        if busy { "更新中…" } else { "更新" },
                        "更新",
                        theme,
                    )
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.github.refresh_now = true;
                        cx.notify();
                    })),
                ),
        );
        let Some(repo) = state.repo() else {
            let status = match &state.repository {
                Some(Err(error)) => Some(error.as_str()),
                _ if state.discovery.busy => Some("リポジトリを確認中…"),
                _ => None,
            };
            return panel
                .when_some(status, |panel, status| panel.child(message(status, theme)))
                .into_any_element();
        };
        if tab == PanelTab::Actions && repo.host == GitHost::GitLab {
            return panel
                .child(message(github::GITHUB_ACTIONS_ONLY, theme))
                .into_any_element();
        }
        if detail.is_none() {
            match tab {
                PanelTab::Issue => panel = panel.child(self.render_issue_filters(theme, cx)),
                PanelTab::Actions if repo.branch.is_some() => {
                    panel = panel.child(self.render_run_filters(theme, cx))
                }
                _ => {}
            }
        }
        let cached = state.cached(key);
        let scroll_id = if let Some(job) = job {
            panel = panel.child(self.render_job_log_controls(job, cached, theme, cx));
            "github-job-log"
        } else if detail.is_some() {
            "github-detail"
        } else {
            "github-list"
        };
        let mut scroll =
            panel_scroll(scroll_id).when_some(job, |scroll, job| scroll.track_scroll(&job.scroll));
        if let Some(error) = cached.and_then(|cached| cached.error.as_deref()) {
            scroll = scroll.child(message(error, theme).text_color(rgb(theme.danger)));
        }
        if let Some(data) = cached.and_then(|cached| cached.data.as_ref()) {
            scroll = scroll.child(
                self.render_github_data(data, repo, theme, cx)
                    .flex_shrink_0(),
            );
        } else if cached.is_some_and(|cached| cached.refresh.busy && cached.error.is_none()) {
            scroll = scroll.child(message("読み込み中…", theme));
        }
        panel.child(scroll).into_any_element()
    }

    fn render_job_log_controls(
        &self,
        job: &SelectedJob,
        cached: Option<&Cached>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let controls = div().px_2().py_1().flex_shrink_0().child(single_line(job.name.clone()));
        let Some(Data::JobLog(lines)) = cached.and_then(|cache| cache.data.as_ref()) else {
            return controls;
        };
        if lines.is_empty() {
            return controls;
        }
        let range = job_log_range(job.page, lines.len());
        let page = range.start / JOB_LOG_PAGE_SIZE;
        let mut bar = actions().items_center().child(message(
            &format!("全 {} 行 · {}〜{} 行", lines.len(), range.start + 1, range.end),
            theme,
        ));
        for (id, label, destination) in [
            ("github-log-prev", "前へ", page.checked_sub(1)),
            ("github-log-next", "次へ", (range.end < lines.len()).then_some(page + 1)),
        ] {
            if let Some(destination) = destination {
                bar = bar.child(toolbar_button(id, label, label, theme).on_click(
                    cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if let Some(job) = &mut root.github.job_log {
                            job.page = destination;
                            job.scroll.set_offset(gpui::Point::default());
                            cx.notify();
                        }
                    }),
                ));
            }
        }
        controls.child(bar)
    }

    fn render_issue_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let selected = self.github.issue_filter;
        let focused = self.focus == Focus::IssueSearch;
        div()
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .py_2()
            .flex_shrink_0()
            .child(
                div().flex().flex_wrap().gap_1().children(
                    [
                        (IssueFilter::Open, "Open"),
                        (IssueFilter::Closed, "Closed"),
                        (IssueFilter::Assigned, "自分に割り当て"),
                    ]
                    .into_iter()
                    .map(|(filter, label)| {
                        toolbar_button(label, label, label, theme)
                            .when(filter == selected, |b| {
                                b.bg(rgb(theme.bg[2])).text_color(rgb(theme.accent))
                            })
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.github.issue_filter = filter;
                                root.submit_issue_search();
                                cx.notify();
                            }))
                    }),
                ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .px_2()
                            .py_1()
                            .rounded(crate::theme::R_SM)
                            .cursor_text()
                            .bg(rgb(theme.card))
                            .border_1()
                            .border_color(rgb(if focused { theme.ring } else { theme.line_strong }))
                            .child(input_field(
                                &self.text_input,
                                InputField::IssueSearch,
                                &self.github.search,
                                "Issue を検索",
                                cx,
                            ))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|root, _: &MouseDownEvent, window, cx| {
                                    root.focus = Focus::IssueSearch;
                                    root.ensure_focus(cx).focus(window);
                                    cx.notify();
                                }),
                            ),
                    )
                    .child(
                        toolbar_button("github-issue-search", "検索", "Issue を検索", theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.submit_issue_search();
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_run_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        div()
            .flex()
            .flex_wrap()
            .gap_1()
            .px_2()
            .py_2()
            .flex_shrink_0()
            .children([(false, "すべてのブランチ"), (true, "現在のブランチ")].map(
                |(current, label)| {
                    toolbar_button(label, label, label, theme)
                        .when(self.github.runs_on_branch == current, |b| {
                            b.bg(rgb(theme.bg[2])).text_color(rgb(theme.accent))
                        })
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.github.runs_on_branch = current;
                            cx.notify();
                        }))
                },
            ))
    }

    fn render_github_data(
        &self,
        data: &Data,
        repo: &Repository,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        match data {
            Data::Issues(issues) => div()
                .children(issues.iter().map(|issue| {
                    let labels = issue
                        .labels
                        .iter()
                        .map(|label| label.name.as_str())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let meta = format!(
                        "{} · {}",
                        user(issue.author.as_ref()),
                        time(&issue.updated_at)
                    );
                    let item = LinkItem::github(
                        "Issue",
                        issue.number,
                        &issue.title,
                        issue_url(repo, issue.number, &issue.url),
                    );
                    with_link_actions(
                        row(
                            Query::Issue(issue.number),
                            format!("#{} {}", issue.number, issue.title),
                            meta,
                            theme,
                            cx,
                        ),
                        item,
                        false,
                        cx,
                    )
                    .when(!labels.is_empty(), |row| {
                        row.child(
                            session_list::prose_line(&labels, theme, None)
                                .text_color(rgb(theme.accent)),
                        )
                    })
                })),
            Data::Pulls(pulls) => {
                let pinned = self.github.branch_pr().or_else(|| {
                    let branch = repo.branch.as_deref()?;
                    pulls.iter().find(|pr| pr.is_branch(branch))
                });
                div()
                    .children(pinned.into_iter().map(|pr| pull_row(repo, pr, true, theme, cx)))
                    .children(
                        pulls
                            .iter()
                            .filter(|pr| pinned.is_none_or(|current| current.number != pr.number))
                            .map(|pr| pull_row(repo, pr, false, theme, cx))
                            .collect::<Vec<_>>(),
                    )
            }
            Data::Runs(runs) => div()
                .children(runs.iter().map(|run| {
                    let meta = format!(
                        "{} · {} · {}",
                        run.head_branch,
                        run.event,
                        time(&run.created_at)
                    );
                    let item = LinkItem::github_run(&run.workflow_name, run_url(repo, run));
                    with_link_actions(
                        row(
                            Query::Run(run.database_id),
                            run.workflow_name.clone(),
                            meta,
                            theme,
                            cx,
                        ),
                        item,
                        false,
                        cx,
                    )
                    .child(run_summary(run, self, theme))
                })),
            Data::Issue(issue) => {
                let target = repo.clone();
                let draft = format!("# {}\n\n{}", issue.title, issue.body);
                let url = issue_url(repo, issue.number, &issue.url);
                let issue_item = LinkItem::github("Issue", issue.number, &issue.title, url);
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_1()
                    .pt_2()
                    .child(detail_link_heading(
                        ("github-issue-detail", issue.number),
                        format!("github-issue-detail-{}", issue.number),
                        format!("#{} {}", issue.number, issue.title),
                        issue_item.clone(),
                        theme,
                        cx,
                    ))
                    .child(
                        actions().child(browser(issue_item, theme, cx)).child(
                            toolbar_button(
                                "github-issue-thread",
                                "この Issue で新規スレッド",
                                "Issue を下書きに入れる",
                                theme,
                            )
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    root.last_error =
                                        root.github_draft(&target, draft.clone()).err();
                                    cx.notify();
                                },
                            )),
                        ),
                    )
                    .children(body(&issue.body, theme))
                    .child(comments("コメント", &issue.comments, theme))
            }
            Data::Pull(detail) => {
                let pr = &detail.pull;
                let pr_item = pull_item(repo, pr);
                let is_github = repo.host == GitHost::GitHub;
                let reference = pull_reference(repo, pr.number);
                let kind = if is_github { "PR" } else { "MR" };
                let inline = detail
                    .inline
                    .as_ref()
                    .and_then(|comments| comments.as_ref().ok());
                let review_text = detail
                    .reviews
                    .iter()
                    .chain(inline.into_iter().flatten())
                    .filter(|comment| !comment.body.trim().is_empty())
                    .map(|comment| format!("{}\n{}", comment_heading(comment), comment.body))
                    .collect::<Vec<_>>()
                    .join("\n\n");
                let mut draft = format!(
                    "{kind} {reference} {} のレビューを確認して。\n{}\nブランチ: {}\n\n{}",
                    pr.title, pr.url, pr.head_ref_name, detail.body
                );
                if !review_text.is_empty() {
                    draft.push_str("\n\n");
                    draft.push_str(&review_text);
                }
                let target = repo.clone();
                let checkout = repo.clone();
                let branch = pr.head_ref_name.clone();
                let number = pr.number;
                let fork = pr.is_cross_repository;
                let mut meta = pr.head_ref_name.clone();
                if let Some(state) = review_state(pr) {
                    meta.push_str(&format!(" · {state}"));
                }
                if let Some(count) = detail.changed_files {
                    meta.push_str(&format!(" · 変更 {count} ファイル"));
                }
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_1()
                    .pt_2()
                    .child(detail_link_heading(
                        ("github-pr-detail", pr.number),
                        format!("github-pr-detail-{}", pr.number),
                        format!("{reference} {}", pr.title),
                        pr_item.clone(),
                        theme,
                        cx,
                    ))
                    .child(message(&meta, theme))
                    .child(
                        actions()
                            .child(browser(pr_item, theme, cx))
                            .when(is_github, |bar| {
                                bar.child(
                                    toolbar_button(
                                        "github-pr-branch",
                                        "このブランチに切り替え",
                                        "PR のブランチに切り替え",
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        move |root, _: &ClickEvent, _, cx| {
                                            let repo = checkout.clone();
                                            let branch = branch.clone();
                                            root.last_error = root
                                                .queue_branch_switch(
                                                    &checkout.project,
                                                    &checkout.project.cwd,
                                                    move || {
                                                        github::switch_pull(
                                                            &repo, number, &branch, fork,
                                                        )
                                                    },
                                                )
                                                .err();
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .child(
                                toolbar_button(
                                    "github-pr-review",
                                    "レビューをスレッドに",
                                    &format!("{kind} のレビューを下書きに入れる"),
                                    theme,
                                )
                                .on_click(cx.listener(
                                    move |root, _: &ClickEvent, _, cx| {
                                        root.last_error =
                                            root.github_draft(&target, draft.clone()).err();
                                        cx.notify();
                                    },
                                )),
                            ),
                    )
                    .children(body(&detail.body, theme))
                    .when(is_github, |panel| {
                        panel
                            .child(heading("チェック".into()))
                            .children(pr.checks.iter().map(|check| {
                                let (symbol, color, label) = check_style(check.state, theme);
                                div()
                                    .text_color(rgb(color))
                                    .child(format!("{symbol} {} · {label}", check.name))
                            }))
                    })
                    .child(comments("コメント", &detail.comments, theme))
                    .child(comments("レビュー", &detail.reviews, theme))
                    .when_some(detail.inline.as_ref(), |panel, result| match result {
                        Ok(inline) => panel.child(comments("差分へのコメント", inline, theme)),
                        Err(error) => {
                            panel.child(message(error, theme).text_color(rgb(theme.danger)))
                        }
                    })
            }
            Data::Run(detail) => {
                let run = &detail.run;
                let run_item = LinkItem::github_run(&run.workflow_name, run_url(repo, run));
                let target = repo.clone();
                let name = run.workflow_name.clone();
                let id = run.database_id;
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_1()
                    .pt_2()
                    .child(detail_link_heading(
                        ("github-run-detail", id),
                        format!("github-run-detail-{id}"),
                        run.workflow_name.clone(),
                        run_item.clone(),
                        theme,
                        cx,
                    ))
                    .child(message(
                        &format!(
                            "{} · {} · {}",
                            run.head_branch,
                            run.event,
                            time(&run.created_at)
                        ),
                        theme,
                    ))
                    .child(run_summary(run, self, theme))
                    .child(
                        actions()
                            .child(browser(run_item, theme, cx))
                            .when(run.failed(), |a| {
                                a.child(
                                    toolbar_button(
                                        "github-rerun",
                                        "再実行",
                                        "失敗したジョブを再実行",
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        move |root, _: &ClickEvent, _, cx| {
                                            root.ask_github_rerun(target.clone(), id, &name);
                                            cx.notify();
                                        },
                                    )),
                                )
                            }),
                    )
                    .child(heading("ジョブ".into()))
                    .children(detail.jobs.iter().map(|job| {
                        let id = job.database_id;
                        let name = job.name.clone();
                        div()
                            .flex()
                            .flex_col()
                            .p_2()
                            .rounded(crate::theme::R_SM)
                            .bg(rgb(theme.bg[0]))
                            .child(
                                actions()
                                    .items_center()
                                    .child(heading(format!(
                                        "{} · {}",
                                        job.name,
                                        run_state(&job.status, &job.conclusion).0
                                    )))
                                    .child(
                                        toolbar_button(
                                            ("github-job", id),
                                            "ログ",
                                            "ジョブのログを開く",
                                            theme,
                                        )
                                        .on_click(
                                            cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                root.show_job_log(id, name.clone(), cx);
                                            }),
                                        ),
                                    ),
                            )
                            .children(
                                job.steps
                                    .iter()
                                    .filter(|step| {
                                        matches!(step.conclusion.as_str(), "failure" | "timed_out")
                                    })
                                    .map(|step| {
                                        message(
                                            &format!(
                                                "{} · {}",
                                                step.name,
                                                run_state(&step.status, &step.conclusion).0
                                            ),
                                            theme,
                                        )
                                        .text_color(rgb(theme.danger))
                                    }),
                            )
                    }))
            }
            Data::JobLog(lines) => {
                let page = self.github.job_log.as_ref().map_or(0, |job| job.page);
                if lines.is_empty() {
                    message("ログなし", theme)
                } else {
                    let text = lines[job_log_range(page, lines.len())].join("\n");
                    session_list::stacked_text(&text, theme, None)
                        .font_family(crate::theme::font_mono())
                }
            }
        }
    }
}

fn row(
    query: Query,
    title: String,
    meta: String,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<Div> {
    let id = match query {
        Query::Issue(n) => ("github-issue", n),
        Query::Pull(n) => ("github-pr", n),
        Query::Run(n) => ("github-run", n),
        _ => unreachable!("GitHub detail"),
    };
    div()
        .id(id)
        .debug_selector(move || format!("{}-{}", id.0, id.1))
        .flex()
        .flex_col()
        .gap_1()
        .p_2()
        .my_1()
        .rounded(crate::theme::R_SM)
        .bg(rgb(theme.bg[0]))
        .hover(|row| row.bg(rgb(theme.bg[2])))
        .cursor_pointer()
        .child(heading(title))
        .child(session_list::prose_line(&meta, theme, None).text_color(rgb(theme.fg[1])))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.show_github_detail(query.clone(), cx);
        }))
}

fn github_web_url(url: &str, fallback: impl FnOnce() -> String) -> String {
    if url.is_empty() {
        fallback()
    } else {
        url.to_owned()
    }
}

fn issue_url(repo: &Repository, number: u64, url: &str) -> String {
    github_web_url(url, || {
        let path = if repo.host == GitHost::GitLab {
            "-/issues"
        } else {
            "issues"
        };
        format!("https://{}/{path}/{number}", repo.slug)
    })
}

fn pull_reference(repo: &Repository, number: u64) -> String {
    let prefix = if repo.host == GitHost::GitLab {
        '!'
    } else {
        '#'
    };
    format!("{prefix}{number}")
}

fn pull_item(repo: &Repository, pr: &Pull) -> LinkItem {
    if repo.host == GitHost::GitLab {
        let reference = pull_reference(repo, pr.number);
        let mut item = LinkItem::web(format!("MR {reference} {}", pr.title), pr.url.clone());
        item.reference = Some(reference);
        item
    } else {
        let url = github_web_url(&pr.url, || {
            format!("https://{}/pull/{}", repo.slug, pr.number)
        });
        LinkItem::github("PR", pr.number, &pr.title, url)
    }
}

fn run_url(repo: &Repository, run: &Run) -> String {
    github_web_url(&run.url, || {
        format!("https://{}/actions/runs/{}", repo.slug, run.database_id)
    })
}

fn detail_link_heading(
    id: (&'static str, u64),
    selector: String,
    title: String,
    item: LinkItem,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<Div> {
    let tip = item.text.clone();
    with_link_actions(
        div()
            .id(id)
            .debug_selector(move || selector.clone())
            .rounded(crate::theme::R_SM)
            .px_1()
            .py(px(2.))
            .cursor_pointer()
            .hover(|row| row.bg(rgb(theme.bg[2])))
            .tooltip(crate::theme::tooltip(tip))
            .child(heading(title)),
        item,
        false,
        cx,
    )
}

fn pull_row(
    repo: &Repository,
    pr: &Pull,
    pinned: bool,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<Div> {
    let mut meta = format!("{} · {}", pr.head_ref_name, user(pr.author.as_ref()));
    if let Some(state) = review_state(pr) {
        meta.push_str(&format!(" · {state}"));
    }
    let (_, color, _) = check_style(pr.checks_state(), theme);
    let item = pull_item(repo, pr);
    with_link_actions(
        row(
            Query::Pull(pr.number),
            format!("{} {}", pull_reference(repo, pr.number), pr.title),
            meta,
            theme,
            cx,
        ),
        item,
        false,
        cx,
    )
    .when(pinned, |row| row.border_1().border_color(rgb(theme.accent)))
    .child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .when(repo.host == GitHost::GitHub, |row| {
                row.child(div().text_color(rgb(color)).child(pr.checks_summary()))
            })
            .when(pinned, |row| {
                row.child(div().text_color(rgb(theme.accent)).child("現在のブランチ"))
            }),
    )
}

fn check_style(state: CheckState, theme: Theme) -> (&'static str, u32, &'static str) {
    match state {
        CheckState::Passed => ("✓", theme.success, "成功"),
        CheckState::Failed => ("✗", theme.danger, "失敗"),
        CheckState::Pending => ("•", theme.warn, "待機中"),
        CheckState::Skipped => ("•", theme.fg[2], "スキップ"),
    }
}

fn review_state(pr: &Pull) -> Option<&str> {
    match pr.review_decision.as_deref()? {
        "APPROVED" => Some("承認"),
        "CHANGES_REQUESTED" => Some("修正依頼"),
        "REVIEW_REQUIRED" => Some("レビュー待ち"),
        "" => None,
        other => Some(other),
    }
}

fn run_state<'a>(status: &'a str, conclusion: &'a str) -> (&'a str, CheckState) {
    match status {
        "completed" => match conclusion {
            "success" => ("成功", CheckState::Passed),
            "failure" => ("失敗", CheckState::Failed),
            "timed_out" => ("タイムアウト", CheckState::Failed),
            "cancelled" => ("キャンセル", CheckState::Skipped),
            "skipped" => ("スキップ", CheckState::Skipped),
            "neutral" => ("判定なし", CheckState::Skipped),
            "" => ("完了", CheckState::Skipped),
            other => (other, CheckState::Skipped),
        },
        "in_progress" => ("実行中", CheckState::Pending),
        "queued" | "pending" | "waiting" | "requested" => ("待機中", CheckState::Pending),
        other => (other, CheckState::Pending),
    }
}

fn run_summary(run: &Run, root: &RootView, theme: Theme) -> Div {
    let (label, state) = run_state(&run.status, &run.conclusion);
    let (symbol, color, _) = check_style(state, theme);
    if let Some(start) = run.started_at_ms().filter(|_| run.status == "in_progress") {
        return div().flex().items_center().gap_1().text_color(rgb(color))
            .child(format!("{symbol} {label} ·"))
            .child(root.elapsed_label(start, super::live_duration::Format::Minutes));
    }
    let elapsed = run
        .elapsed_seconds(root.sidebar.now_ms)
        .map_or("—".into(), |s| format!("{}分{:02}秒", s / 60, s % 60));
    div()
        .text_color(rgb(color))
        .child(format!("{symbol} {label} · {elapsed}"))
}

fn user(author: Option<&github::User>) -> &str {
    author.map_or("不明", |user| user.login.as_str())
}

fn time(iso: &str) -> String {
    iso.strip_suffix('Z').map_or_else(
        || iso.into(),
        |value| format!("{} UTC", value.replace('T', " ")),
    )
}

fn heading(text: String) -> Div {
    div().font_weight(FontWeight::SEMIBOLD).child(text)
}

fn message(text: &str, theme: Theme) -> Div {
    div()
        .px_1()
        .py_1()
        .text_color(rgb(theme.fg[1]))
        .child(text.to_owned())
}

fn actions() -> Div {
    div().flex().flex_wrap().gap_1()
}

fn browser(item: LinkItem, theme: Theme, cx: &mut Context<RootView>) -> gpui::Stateful<Div> {
    let url = match &item.kind {
        super::link_menu::LinkKind::Web { url } => url.clone(),
        super::link_menu::LinkKind::File { .. } => String::new(),
    };
    let tip = if url.is_empty() {
        "ブラウザで開く".to_owned()
    } else {
        url.clone()
    };
    let button = toolbar_button("github-browser", "ブラウザで開く", &tip, theme).on_click(
        cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.last_error = if let Some(url) = hisyocode_core::thread_details::browser_url(&url) {
                hisyocode_core::sys::open_url(&url).err()
            } else {
                Some("開ける URL がない".into())
            };
            cx.notify();
        }),
    );
    with_link_actions(button, item, false, cx)
}

fn body(text: &str, theme: Theme) -> Option<Div> {
    let visible = visible_markdown(text);
    (!visible.trim().is_empty()).then(|| session_list::stacked_text(&visible, theme, None))
}

fn visible_markdown(text: &str) -> String {
    // GitHub templates can include instructions hidden inside HTML comments.
    let mut visible = String::new();
    let mut in_comment = false;
    let mut in_code = false;
    for mut line in text.split_inclusive('\n') {
        if in_code {
            visible.push_str(line);
            in_code = line.trim_end() != "```";
            continue;
        }
        if !in_comment && line.starts_with("```") {
            visible.push_str(line);
            in_code = true;
            continue;
        }
        loop {
            if in_comment {
                let Some((_, after)) = line.split_once("-->") else {
                    break;
                };
                in_comment = false;
                line = after;
            } else if let Some((before, after)) = line.split_once("<!--") {
                visible.push_str(before);
                in_comment = true;
                line = after;
            } else {
                visible.push_str(line);
                break;
            }
        }
    }
    session_list::markdown_visible_text(&visible)
}

fn comment_heading(comment: &Comment) -> String {
    let mut label = user(comment.author.as_ref()).to_owned();
    if let Some(path) = &comment.path {
        label.push_str(" · ");
        label.push_str(path);
        if let Some(line) = comment.line {
            label.push_str(&format!(":{line}"));
        }
    }
    if let Some(at) = &comment.created_at {
        label.push_str(" · ");
        label.push_str(&time(at));
    }
    label
}

fn comments(label: &str, comments: &[Comment], theme: Theme) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .pt_2()
        .child(heading(label.into()))
        .children(comments.iter().map(|comment| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .p_2()
                .rounded(crate::theme::R_SM)
                .bg(rgb(theme.bg[0]))
                .child(heading(comment_heading(comment)))
                .children(body(&comment.body, theme))
        }))
}

#[cfg(test)]
impl RootView {
    pub(crate) fn seed_test_issue(&mut self, slug: &str, issue: github::Issue) {
        let project = self.github_project().unwrap();
        let repo = Repository {
            project: project.clone(),
            host: GitHost::GitHub,
            slug: slug.to_owned(),
            branch: Some("main".into()),
        };
        let now = Instant::now();
        self.github.source = Some(project.clone());
        self.github.fallback = self.terminal_project().ok().filter(|w| w != &project);
        self.github.discovery.started = Some(now);
        self.github.repository = Some(Ok(repo.clone()));
        self.github.tab = Some(PanelTab::Issue);
        self.github.shown = Some(Query::Issues(IssueFilter::Open, String::new()));
        let key = RepoKey::from(&repo);
        self.github.cache.entry(key).or_default().insert(
            Query::Issues(IssueFilter::Open, String::new()),
            Cached {
                refresh: Refresh {
                    started: Some(now),
                    busy: false,
                },
                data: Some(Data::Issues(vec![issue])),
                error: None,
            },
        );
        self.show_panel_tab(PanelTab::Issue);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn actions_confirmation_can_be_cancelled_with_a_click(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            let repo = Repository {
                project: ProjectDirectory {
                    cwd: std::path::PathBuf::from("/project"),
                    location: Location::Native,
                },
                host: GitHost::GitHub,
                slug: "github.com/coil398/hisyocode".into(),
                branch: Some("main".into()),
            };
            root.new_thread.open = true;
            root.ask_github_rerun(repo, 42, "ci");
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let cancel = cx.debug_bounds("confirm-no").unwrap().center();
        cx.simulate_click(cancel, gpui::Modifiers::default());
        assert!(view.read_with(cx, |root, _| root.pending_confirm.is_none()));
    }

    #[test]
    fn markdown_hides_issue_template_instructions_and_keeps_fenced_code() {
        let text = "<!-- template\ncomment -->\n# Body\n```html\n<!-- code example -->\n```";
        assert_eq!(visible_markdown(text), "Body\n<!-- code example -->");
    }

    #[test]
    fn refresh_runs_immediately_on_open_then_on_sixty_second_boundary() {
        let start = Instant::now();
        let mut clock = start;
        let mut refresh = Refresh::default();
        assert!(refresh.begin(clock, REFRESH_INTERVAL, false));
        assert!(!refresh.begin(clock, REFRESH_INTERVAL, true));
        refresh.busy = false;
        clock += Duration::from_secs(59);
        assert!(!refresh.begin(clock, REFRESH_INTERVAL, false));
        clock += Duration::from_secs(1);
        assert!(refresh.begin(clock, REFRESH_INTERVAL, false));
        refresh.busy = false;
        clock += Duration::from_secs(1);
        assert!(refresh.begin(clock, REFRESH_INTERVAL, true));
    }

    #[test]
    fn job_log_pages_cover_every_line_and_clamp_after_refresh() {
        assert_eq!(job_log_range(0, 0), 0..0);
        assert_eq!(job_log_range(0, 161), 0..80);
        assert_eq!(job_log_range(1, 161), 80..160);
        assert_eq!(job_log_range(2, 161), 160..161);
        assert_eq!(job_log_range(2, 160), 80..160);
        assert_eq!(job_log_range(2, 1), 0..1);
    }

    #[gpui::test]
    fn github_issue_and_pr_rows_support_right_click_menu_and_drag_to_composer(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::sidebar::now_ms;
        use hisyocode_core::session::TurnStatus;

        fn sample_pr() -> Pull {
            Pull {
                number: 18,
                title: "右クリック対応".into(),
                head_ref_name: "main".into(),
                author: Some(github::User { login: "bob".into() }),
                review_decision: None,
                checks: Vec::new(),
                url: "https://github.com/coil398/hisyocode/pull/18".into(),
                is_cross_repository: false,
            }
        }

        let dir = std::env::temp_dir().join("hisyocode-gh-link-test");
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session = crate::root::tests::session("gh-1", "GitHub 連携", TurnStatus::Completed);
            session.cwd = Some(dir.clone());
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            let project = root.github_project().unwrap();
            let repo = Repository {
                project: project.clone(),
                host: GitHost::GitHub,
                slug: "github.com/coil398/hisyocode".into(),
                branch: Some("main".into()),
            };
            root.github.source = Some(project.clone());
            root.github.fallback = root.terminal_project().ok().filter(|w| w != &project);
            // Keep the injected repository and rows available throughout the UI interactions.
            root.github.discovery.busy = true;
            root.github.repository = Some(Ok(repo.clone()));
            root.github.tab = Some(PanelTab::Issue);
            root.github.shown = Some(Query::Issues(IssueFilter::Open, String::new()));
            let key = RepoKey::from(&repo);
            let cache = root.github.cache.entry(key).or_default();
            cache.insert(
                Query::Issues(IssueFilter::Open, String::new()),
                Cached {
                    refresh: Refresh { busy: true, ..Refresh::default() },
                    data: Some(Data::Issues(vec![github::Issue {
                        number: 42,
                        title: "リンクをドラッグする".into(),
                        labels: Vec::new(),
                        author: Some(github::User { login: "alice".into() }),
                        updated_at: "2026-11-29T10:00:00Z".into(),
                        url: "https://github.com/coil398/hisyocode/issues/42".into(),
                    }])),
                    error: None,
                },
            );
            cache.insert(
                Query::Pulls,
                Cached {
                    refresh: Refresh { busy: true, ..Refresh::default() },
                    data: Some(Data::Pulls(vec![sample_pr()])),
                    error: None,
                },
            );
            cache.insert(
                Query::BranchPull("main".into()),
                Cached {
                    refresh: Refresh { busy: true, ..Refresh::default() },
                    data: Some(Data::Pulls(vec![sample_pr()])),
                    error: None,
                },
            );
            root.sidebar.now_ms = now_ms();
            root.show_panel_tab(PanelTab::Issue);
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(760.)));
        draw(cx);

        let right_click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let pos = cx.debug_bounds(selector).expect(selector).center();
            cx.simulate_event(MouseDownEvent {
                position: pos,
                button: MouseButton::Right,
                click_count: 1,
                ..Default::default()
            });
            cx.simulate_event(gpui::MouseUpEvent {
                position: pos,
                button: MouseButton::Right,
                click_count: 1,
                ..Default::default()
            });
            draw(cx);
        };

        right_click(cx, "github-issue-42");
        for selector in [
            "text-context-menu",
            "link-menu-open",
            "link-menu-copy",
            "link-menu-copy-ref",
            "link-menu-insert",
        ] {
            assert!(cx.debug_bounds(selector).is_some(), "missing {selector}");
        }

        let copy_ref = cx.debug_bounds("link-menu-copy-ref").unwrap().center();
        cx.simulate_click(copy_ref, gpui::Modifiers::default());
        draw(cx);
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some("#42")
            );
        });

        right_click(cx, "github-issue-42");
        let copy_url = cx.debug_bounds("link-menu-copy").unwrap().center();
        cx.simulate_click(copy_url, gpui::Modifiers::default());
        draw(cx);
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
                Some("https://github.com/coil398/hisyocode/issues/42")
            );
        });

        right_click(cx, "github-issue-42");
        cx.simulate_keystrokes("escape");
        draw(cx);
        view.read_with(cx, |root, _| assert!(root.context_menu.is_none()));

        right_click(cx, "github-issue-42");
        let insert_btn = cx.debug_bounds("link-menu-insert").unwrap().center();
        cx.simulate_click(insert_btn, gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "https://github.com/coil398/hisyocode/issues/42");
            assert_eq!(root.focus, Focus::Composer);
        });

        let drag_to_composer = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let start = cx.debug_bounds(selector).expect(selector).center();
            let mid = gpui::point(start.x + gpui::px(6.), start.y);
            let end = cx.debug_bounds("composer").unwrap().center();
            cx.simulate_event(MouseDownEvent {
                position: start,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            });
            cx.simulate_event(gpui::MouseMoveEvent {
                position: mid,
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            });
            draw(cx);
            cx.simulate_event(gpui::MouseMoveEvent {
                position: end,
                pressed_button: Some(MouseButton::Left),
                ..Default::default()
            });
            draw(cx);
            cx.simulate_event(gpui::MouseUpEvent {
                position: end,
                button: MouseButton::Left,
                click_count: 1,
                ..Default::default()
            });
            draw(cx);
        };

        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Pull);
            root.github.tab = Some(PanelTab::Pull);
            root.github.shown = Some(Query::Pulls);
            cx.notify();
        });
        draw(cx);
        drag_to_composer(cx, "github-pr-18");
        view.read_with(cx, |root, _| {
            assert_eq!(
                root.composer.draft,
                "https://github.com/coil398/hisyocode/issues/42 https://github.com/coil398/hisyocode/pull/18"
            );
            assert_eq!(root.focus, Focus::Composer);
        });

        let info_chip = cx.debug_bounds("thread-info-chip").unwrap().center();
        cx.simulate_click(info_chip, gpui::Modifiers::default());
        draw(cx);
        drag_to_composer(cx, "github-thread-pr");
        view.read_with(cx, |root, _| {
            assert!(root.thread_info_chip_open);
            assert_eq!(
                root.composer.draft,
                "https://github.com/coil398/hisyocode/issues/42 https://github.com/coil398/hisyocode/pull/18 https://github.com/coil398/hisyocode/pull/18"
            );
            assert_eq!(root.focus, Focus::Composer);
        });
    }
}
