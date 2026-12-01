use std::collections::HashMap;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    div, px, rgb, AnyElement, ClickEvent, Context, Div, FontWeight, MouseButton, MouseDownEvent,
};
use hisyocode_core::agent::location::Location;
use hisyocode_core::github::{self, Comment, Data, IssueFilter, Pull, Query, Repository, Run};
use hisyocode_core::pr_open::CheckState;
use hisyocode_core::terminal::ProjectDirectory;

use super::link_menu::{with_link_actions, LinkItem};
use super::right_panel::{panel_scroll, PanelTab};
use super::{input_field, toolbar_button, Focus, InputField, PendingConfirm, RootView, Theme};
use crate::{session_list, theme::{self, single_line}, ui::{self, ButtonVariant, Icon}};

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const HEADER_REFRESH_INTERVAL: Duration = Duration::from_secs(120);
const REPOSITORY_INTERVAL: Duration = Duration::from_secs(15);
const CACHE_ENTRIES: usize = 64;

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
    used: Option<Instant>,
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
    issue_filter: IssueFilter,
    pub(super) search: String,
    submitted_search: String,
    runs_on_branch: bool,
    refresh_now: bool,
    rerun: Option<(Repository, u64)>,
}

impl GithubPanel {
    pub(super) fn trim_cache(&mut self, limit: usize) -> usize {
        let count = self.cache.values().map(HashMap::len).sum::<usize>();
        let excess = count.saturating_sub(limit);
        if excess == 0 {
            return 0;
        }
        let mut oldest: Vec<_> = self.cache.iter().flat_map(|(repo, queries)| {
            queries.iter().filter(|(_, entry)| !entry.refresh.busy)
                .map(|(query, entry)| (entry.used, repo.clone(), query.clone()))
        }).collect();
        oldest.sort_unstable_by_key(|(used, _, _)| *used);
        let removed = excess.min(oldest.len());
        for (_, repo, query) in oldest.into_iter().take(removed) {
            let queries = self.cache.get_mut(&repo).unwrap();
            queries.remove(&query);
            if queries.is_empty() {
                self.cache.remove(&repo);
            }
        }
        removed
    }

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
        if self.settings.open || self.usage_page.open || self.fullscreen_terminal() {
            self.github.tab = None;
            self.github.shown = None;
            return;
        }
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
        // Use the executor clock so refresh intervals can be controlled in tests.
        let now = cx.background_executor().now();
        if state.discovery.begin(now, REPOSITORY_INTERVAL, force) {
            let generation = state.generation;
            cx.spawn(async move |view, cx| {
                let result = cx
                    .background_executor()
                    .spawn(async move {
                        match github::repository(&source) {
                            Err(error) if error == github::NOT_GITHUB => {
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
        if let Some(tab) = tab {
            let list = state.list_query(tab);
            let changed = state.shown.replace(list.clone()).as_ref() != Some(&list);
            let detail = state.visible_detail(tab).cloned();
            self.fetch_github(&repo, list, now, force || changed, cx);
            if let Some(detail) = detail {
                self.fetch_github(&repo, detail, now, force, cx);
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
        if !self.github.cache.get(&key).is_some_and(|queries| queries.contains_key(&query)) {
            self.github.trim_cache(CACHE_ENTRIES - 1);
            if self.github.cache.values().map(HashMap::len).sum::<usize>() >= CACHE_ENTRIES {
                return;
            }
        }
        let interval = if matches!(query, Query::BranchPull(_)) && self.github.tab != Some(PanelTab::Pull) {
            HEADER_REFRESH_INTERVAL
        } else {
            REFRESH_INTERVAL
        };
        let cached = self
            .github
            .cache
            .entry(key.clone())
            .or_default()
            .entry(query.clone())
            .or_default();
        cached.used = Some(now);
        if !cached.refresh.begin(now, interval, force) {
            return;
        }
        let previous_error = cached.error.take();
        let target = repo.clone();
        let request = query.clone();
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { github::read(&target, &request) })
                .await;
            let _ = view.update(cx, |root, cx| {
                let visible = root.github.repo().is_some_and(|repo| RepoKey::from(repo) == key)
                    && (root.github.shown.as_ref() == Some(&query) || root.github.detail.as_ref() == Some(&query));
                let Some(cached) = root
                    .github
                    .cache
                    .get_mut(&key)
                    .and_then(|queries| queries.get_mut(&query))
                else {
                    return;
                };
                cached.refresh.busy = false;
                let changed = match result {
                    Ok(data) => {
                        let changed = previous_error.is_some() || cached.data.as_ref() != Some(&data);
                        cached.data = Some(data);
                        changed
                    }
                    Err(error) => {
                        cached.error = Some(error);
                        true
                    }
                };
                if changed || visible {
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn show_github_detail(&mut self, detail: Query, cx: &mut Context<Self>) {
        self.focus_composer();
        self.github.detail = Some(detail.clone());
        if let Some(repo) = self.github.repo().cloned() {
            self.fetch_github(&repo, detail, cx.background_executor().now(), true, cx);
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
            "escape" if !self.github.search.is_empty() => self.github.search.clear(),
            "escape" => self.focus_composer(),
            _ => return None,
        }
        Some(Ok(()))
    }

    fn submit_issue_search(&mut self) {
        self.github.submitted_search = self.github.search.trim().into();
        self.github.detail = None;
        self.github.refresh_now = true;
    }

    fn github_draft(&mut self, repo: &Repository, draft: String) -> Result<(), String> {
        if self.new_thread.open
            && (!self.composer.draft.is_empty() || !self.composer.attachments.is_empty())
        {
            return Err("新規スレッドに下書きがあります".into());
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
            .ok_or("この作業場所が見つかりません")?;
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
            .ok_or("再実行する Actions がありません")?;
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
                root.fill.note("Actions の再実行を依頼しました");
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
        let number = pr.number;
        let url = self
            .github
            .repo()
            .map_or_else(|| pr.url.clone(), |repo| pull_url(repo, pr));
        let item = LinkItem::github("PR", number, &pr.title, url);
        let (symbol, color, _) = check_style(pr.checks_state(), theme);
        let chip = toolbar_button(
            "github-thread-pr",
            &format!("PR #{number}"),
            &pr.checks_summary(),
            theme,
        )
        .debug_selector(|| "github-thread-pr".into())
        .text_color(rgb(color))
        .child(check_glyph(symbol, color))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.close_thread_info();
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
        let Some(repo) = state.repo() else {
            let status = match &state.repository {
                Some(Err(error)) if error == github::NOT_GITHUB => Some(github::NOT_GITHUB),
                Some(Err(_)) => Some("リポジトリを確認できません"),
                _ if state.discovery.busy => Some("リポジトリを確認中"),
                _ => None,
            };
            let message = ui::empty_message(status.map(Into::into), theme);
            return match &state.repository {
                Some(Err(error)) if error != github::NOT_GITHUB => {
                    message.id("github-repository-error").tooltip(theme::tooltip(error.clone())).into_any_element()
                }
                _ => message.into_any_element(),
            };
        };
        let mut panel = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .text_size(crate::theme::TEXT_XS);
        let detail = state.visible_detail(tab);
        let list = state.list_query(tab);
        let key = detail.unwrap_or(&list);
        let busy = state.cached(key).is_some_and(|cache| cache.refresh.busy)
            || (state.repository.is_none() && state.discovery.busy);
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::SP_1)
                .px(theme::SP_3)
                .py(theme::SP_1)
                .flex_shrink_0()
                .border_b_1()
                .border_color(rgb(theme.line))
                .when(detail.is_some(), |bar| {
                    bar.child(
                        ui::icon_button("github-back", Icon::ArrowLeft, "一覧に戻る",
                            ButtonVariant::Ghost, false, true, theme).on_click(
                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.github.detail = None;
                                cx.notify();
                            }),
                        ),
                    )
                })
                .child(single_line(repo.slug.rsplit('/').next().unwrap_or(&repo.slug).to_owned())
                    .flex_1().text_color(rgb(theme.fg[1])))
                .child(
                    toolbar_button(
                        "github-refresh",
                        if busy { "更新中" } else { "更新" },
                        "GitHub を更新",
                        theme,
                    )
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.github.refresh_now = true;
                        cx.notify();
                    })),
                ),
        );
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
        let scroll_id = if detail.is_some() {
            "github-detail"
        } else {
            "github-list"
        };
        let mut scroll = panel_scroll(scroll_id);
        if let Some(error) = cached.and_then(|cached| cached.error.as_deref()) {
            scroll = scroll.child(ui::error_banner_shell(theme).id("github-error")
                .tooltip(theme::tooltip(error.to_owned())).child("GitHub を読み込めません。接続を確認してください"));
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

    fn render_issue_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let selected = self.github.issue_filter;
        let focused = self.focus == Focus::IssueSearch;
        let filters = ui::segment_control("github-issue-filters", theme);
        div()
            .flex().flex_col().items_start().gap(theme::SP_2)
            .px(theme::SP_3).py(theme::SP_2).flex_shrink_0()
            .child(filters.row([
                (IssueFilter::Open, "オープン"),
                (IssueFilter::Closed, "クローズ"),
                (IssueFilter::Assigned, "自分に割り当て"),
            ].map(|(filter, label)| {
                filters.item(label, label, selected == filter, true)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.github.issue_filter = filter;
                        root.submit_issue_search();
                        cx.notify();
                    }))
            })).max_w_full())
            .child(
                div().flex().w_full().items_center().gap(theme::SP_2)
                    .child(
                        ui::input_shell("github-issue-search-field", focused, false, theme)
                            .flex().items_center().flex_1().min_w_0().h(theme::CONTROL_H)
                            .px(theme::SP_2).gap(theme::SP_1_5)
                            .child(ui::icon(Icon::Search, theme::SP_2 + theme::SP_1_5, theme.fg[1]))
                            .child(input_field(
                                &self.text_input,
                                InputField::IssueSearch,
                                &self.github.search,
                                "Issue を検索",
                                cx,
                            ).flex_1().min_w_0())
                            .when(!self.github.search.is_empty(), |field| field.child(
                                crate::ui::icon_close_button("github-issue-search-clear", "検索をクリア", theme)
                                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                        root.github.search.clear();
                                        root.github.submitted_search.clear();
                                        root.focus = Focus::IssueSearch;
                                        root.ensure_focus(cx).focus(window);
                                        cx.notify();
                                    })),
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
                        ui::compact_button("github-issue-search", "検索", ButtonVariant::Secondary, false, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.submit_issue_search();
                                cx.notify();
                            })),
                    ),
            )
    }

    fn render_run_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let filters = ui::segment_control("github-run-filters", theme);
        div().px(theme::SP_3).py(theme::SP_2).flex_shrink_0()
            .child(filters.row([(false, "すべてのブランチ"), (true, "現在のブランチ")].map(
                |(current, label)| {
                    filters.item(label, label, self.github.runs_on_branch == current, true)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.github.runs_on_branch = current;
                            cx.notify();
                        }))
                },
            )).max_w_full())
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
                .when(issues.is_empty(), |list| list.child(crate::ui::empty_message(None, theme)))
                .children(issues.iter().map(|issue| {
                    let labels = issue
                        .labels
                        .iter()
                        .map(|label| label.name.as_str())
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let at = (!issue.updated_at.is_empty()).then(|| time(&issue.updated_at));
                    let meta = user(issue.author.as_ref()).into_iter()
                        .chain(at.as_deref()).collect::<Vec<_>>().join(" · ");
                    let item = LinkItem::github(
                        "Issue",
                        issue.number,
                        &issue.title,
                        issue_url(repo, issue),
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
                                .text_color(rgb(theme.fg[1])),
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
                .when(runs.is_empty(), |list| list.child(crate::ui::empty_message(None, theme)))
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
                let url = github_web_url(&issue.url, || {
                    format!("https://{}/issues/{}", repo.slug, issue.number)
                });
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
                let pr_item = LinkItem::github("PR", pr.number, &pr.title, pull_url(repo, pr));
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
                    "PR #{} {} のレビューを確認して。\n{}\nブランチ: {}\n\n{}",
                    pr.number, pr.title, pr.url, pr.head_ref_name, detail.body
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
                meta.push_str(&format!(" · 変更 {} ファイル", detail.changed_files));
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .px_1()
                    .pt_2()
                    .child(detail_link_heading(
                        ("github-pr-detail", pr.number),
                        format!("github-pr-detail-{}", pr.number),
                        format!("#{} {}", pr.number, pr.title),
                        pr_item.clone(),
                        theme,
                        cx,
                    ))
                    .child(message(&meta, theme))
                    .child(
                        actions()
                            .child(browser(pr_item, theme, cx))
                            .child(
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
                            .child(
                                toolbar_button(
                                    "github-pr-review",
                                    "レビューをスレッドに",
                                    "PR のレビューを下書きに入れる",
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
                    .child(heading("チェック".into()))
                    .children(pr.checks.iter().map(|check| {
                        let (symbol, color, label) = check_style(check.state, theme);
                        div().flex().items_center().gap_1()
                            .text_color(rgb(color))
                            .child(check_glyph(symbol, color))
                            .child(format!("{} · {label}", check.name))
                    }))
                    .child(comments("コメント", &detail.comments, theme))
                    .child(comments("レビュー", &detail.reviews, theme))
                    .when_some(detail.inline.as_ref(), |panel, result| match result {
                        Ok(inline) => panel.child(comments("差分へのコメント", inline, theme)),
                        Err(error) => {
                            panel.child(message(error, theme).text_color(rgb(theme.danger)))
                        }
                    })
            }
            Data::Run(detail, log) => {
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
                        div()
                            .flex()
                            .flex_col()
                            .p_2()
                            .rounded(crate::theme::R_SM)
                            .bg(rgb(theme.bg[0]))
                            .child(heading(format!(
                                "{} · {}",
                                job.name,
                                run_state(&job.status, &job.conclusion).0
                            )))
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
                    .when_some(log.as_ref(), |p, log| {
                        p.child(heading("失敗したステップのログ末尾".into()))
                            .when_some(log.as_ref().ok().filter(|log| !log.is_empty()), |p, log| {
                                p.child(session_list::stacked_text(log, theme, None)
                                    .font_family("monospace"))
                            })
                            .when_some(log.as_ref().err(), |p, error| {
                                p.child(message(error, theme).text_color(rgb(theme.danger)))
                            })
                    })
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

fn issue_url(repo: &Repository, issue: &github::Issue) -> String {
    github_web_url(&issue.url, || format!("https://{}/issues/{}", repo.slug, issue.number))
}

fn pull_url(repo: &Repository, pr: &Pull) -> String {
    github_web_url(&pr.url, || format!("https://{}/pull/{}", repo.slug, pr.number))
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
    let meta = Some(pr.head_ref_name.as_str()).filter(|branch| !branch.is_empty()).into_iter()
        .chain(user(pr.author.as_ref())).chain(review_state(pr)).collect::<Vec<_>>().join(" · ");
    let (_, color, _) = check_style(pr.checks_state(), theme);
    let item = LinkItem::github("PR", pr.number, &pr.title, pull_url(repo, pr));
    with_link_actions(
        row(
            Query::Pull(pr.number),
            format!("#{} {}", pr.number, pr.title),
            meta,
            theme,
            cx,
        ),
        item,
        false,
        cx,
    )
    .when(pinned, |row| row.bg(rgb(theme.bg[2])))
    .child(
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().text_color(rgb(color)).child(pr.checks_summary()))
            .when(pinned, |row| {
                row.child(div().text_color(rgb(theme.fg[1])).child("現在のブランチ"))
            }),
    )
}

fn check_style(state: CheckState, theme: Theme) -> (Option<Icon>, u32, &'static str) {
    match state {
        CheckState::Passed => (Some(Icon::Check), theme.success, "成功"),
        CheckState::Failed => (Some(Icon::X), theme.danger, "失敗"),
        CheckState::Pending => (None, theme.warn, "待機中"),
        CheckState::Skipped => (None, theme.fg[2], "スキップ"),
    }
}

fn check_glyph(glyph: Option<Icon>, color: u32) -> Div {
    div().size(px(14.)).flex_shrink_0().flex().items_center().justify_center()
        .child(glyph.map_or_else(|| crate::theme::dot(color), |glyph| {
            div().child(crate::ui::icon(glyph, px(14.), color))
        }))
}

fn review_state(pr: &Pull) -> Option<&str> {
    match pr.review_decision.as_deref()? {
        "APPROVED" => Some("承認"),
        "CHANGES_REQUESTED" => Some("修正依頼"),
        "REVIEW_REQUIRED" => Some("レビュー依頼"),
        _ => None,
    }
}

fn run_state(status: &str, conclusion: &str) -> (&'static str, CheckState) {
    match status {
        "completed" => match conclusion {
            "success" => ("成功", CheckState::Passed),
            "failure" => ("失敗", CheckState::Failed),
            "timed_out" => ("タイムアウト", CheckState::Failed),
            "cancelled" => ("キャンセル", CheckState::Skipped),
            "skipped" => ("スキップ", CheckState::Skipped),
            "neutral" => ("判定なし", CheckState::Skipped),
            "" => ("完了", CheckState::Skipped),
            _ => ("完了", CheckState::Skipped),
        },
        "in_progress" => ("実行中", CheckState::Pending),
        "queued" | "pending" | "waiting" | "requested" => ("待機中", CheckState::Pending),
        _ => ("", CheckState::Pending),
    }
}

fn run_summary(run: &Run, root: &RootView, theme: Theme) -> Div {
    let (label, state) = run_state(&run.status, &run.conclusion);
    let (symbol, color, _) = check_style(state, theme);
    if let Some(start) = run.started_at_ms().filter(|_| run.status == "in_progress") {
        return div().flex().items_center().gap_1().text_color(rgb(color))
            .child(check_glyph(symbol, color))
            .child(div().flex().items_center().child(format!("{label} · "))
                .child(root.elapsed_label(start, super::live_duration::Format::Minutes)));
    }
    let elapsed = run.elapsed_seconds(root.sidebar.now_ms).filter(|&seconds| seconds > 0)
        .map(|seconds| match (seconds / 60, seconds % 60) {
            (0, seconds) => format!("{seconds}秒"),
            (minutes, 0) => format!("{minutes}分"),
            (minutes, seconds) => format!("{minutes}分{seconds}秒"),
        });
    let summary = Some(label).filter(|label| !label.is_empty()).into_iter()
        .chain(elapsed.as_deref()).collect::<Vec<_>>().join(" · ");
    div().flex().items_center().gap(theme::SP_1)
        .text_color(rgb(color))
        .child(check_glyph(symbol, color))
        .when(!summary.is_empty(), |row| row.child(summary))
}

fn user(author: Option<&github::User>) -> Option<&str> {
    author.map(|user| user.login.as_str()).filter(|login| !login.is_empty())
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
                Some("GitHub の URL がありません".into())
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
    let path = comment.path.as_ref().map(|path| {
        comment.line.map_or_else(|| path.clone(), |line| format!("{path}:{line}"))
    });
    let at = comment.created_at.as_deref().filter(|at| !at.is_empty()).map(time);
    user(comment.author.as_ref()).into_iter().chain(path.as_deref()).chain(at.as_deref())
        .collect::<Vec<_>>().join(" · ")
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
                .when_some(Some(comment_heading(comment)).filter(|heading| !heading.is_empty()),
                |row, label| row.child(heading(label)))
                .children(body(&comment.body, theme))
        }))
}

#[cfg(test)]
impl RootView {
    pub(crate) fn seed_test_issue(
        &mut self,
        slug: &str,
        issue: github::Issue,
        now: Instant,
    ) {
        let project = self.github_project().unwrap();
        let repo = Repository {
            project: project.clone(),
            slug: slug.to_owned(),
            branch: Some("main".into()),
        };
        self.github.source = Some(project.clone());
        self.github.fallback = self.terminal_project().ok().filter(|w| w != &project);
        // Seed cache ages from the same clock used by sync_github.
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
                used: None,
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
    fn cache_evicts_oldest_completed_queries_and_preserves_running_requests() {
        let now = Instant::now();
        let mut panel = GithubPanel::default();
        let key = RepoKey { slug: "github.com/test/project".into(), distro: None };
        for i in 0..=CACHE_ENTRIES {
            panel.cache.entry(key.clone()).or_default().insert(Query::Issue(i as u64), Cached {
                refresh: Refresh { busy: i == 0, ..Refresh::default() },
                used: Some(now + Duration::from_secs(i as u64)),
                ..Cached::default()
            });
        }
        assert_eq!(panel.trim_cache(CACHE_ENTRIES), 1);
        let queries = &panel.cache[&key];
        assert_eq!(queries.len(), CACHE_ENTRIES);
        assert!(queries.contains_key(&Query::Issue(0)));
        assert!(!queries.contains_key(&Query::Issue(1)));
        assert!(queries.contains_key(&Query::Issue(CACHE_ENTRIES as u64)));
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
                    used: None,
                },
            );
            cache.insert(
                Query::Pulls,
                Cached {
                    refresh: Refresh { busy: true, ..Refresh::default() },
                    data: Some(Data::Pulls(vec![sample_pr()])),
                    error: None,
                    used: None,
                },
            );
            cache.insert(
                Query::BranchPull("main".into()),
                Cached {
                    refresh: Refresh { busy: true, ..Refresh::default() },
                    data: Some(Data::Pulls(vec![sample_pr()])),
                    error: None,
                    used: None,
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
        if let Some(pill) = cx.debug_bounds("thread-info-pill") {
            cx.simulate_click(pill.center(), gpui::Modifiers::default());
            draw(cx);
            std::thread::sleep(std::time::Duration::from_millis(240));
            draw(cx);
        }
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
