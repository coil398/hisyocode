use std::collections::{BTreeSet, HashMap, HashSet};
use crate::latest::Latest;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::prelude::*;
use gpui::{
    div, img, px, rgb, AnyElement, ClickEvent, Context, Div, FontWeight, InteractiveText, MouseButton,
    MouseDownEvent, ScrollHandle,
};
use hisyocode_core::agent::location::Location;
use hisyocode_core::git::githost::GitHost;
use hisyocode_core::git::github::{self, AutoMergeState, AutoMergeStatus, Comment, Data, IssueFilter, Pull, PullFilter, Query, Repository, Run, SelectedCheckFix, SelectedReviewFix};
use hisyocode_core::git::pr_open::{
    self, Check, CheckState, MergeMethod, PrStack, ReviewAction, StackAction, StackMergeTarget,
    StackRebaseTarget, StackRunReport, StackStepStatus,
};
use hisyocode_core::terminal::ProjectDirectory;

use super::link_menu::{with_link_actions, LinkItem};
use super::right_panel::{panel_scroll, PanelTab};
use super::{input_field, toolbar_button, Focus, InputField, PendingConfirm, RootView, Theme};
use crate::{
    session_list,
    theme::{self, single_line},
    ui::{self, ButtonVariant, Icon},
};

mod fix;
mod forms;
mod markdown;
mod rows;
mod stack_merge;
mod view;

use fix::{FixSelection, SelectedJob, check_key, job_log_range, review_key};
pub(in crate::root) use fix::FixSend;
use markdown::{comment_heading, comments_with_avatars, markdown_body, render_activity};
#[cfg(test)]
use markdown::{html_to_markdown, line_highlights};
#[cfg(test)]
use markdown::visible_markdown;
pub(in crate::root) use markdown::comments;
use rows::{
    branch_chip, cached_item_count, check_counts_badge, check_counts_summary, check_glyph,
    check_style, detail_link_heading, fix_checkbox, host_service, issue_link, issue_row, issue_url,
    list_surface, pull_item, pull_link, pull_number_in_repo, pull_reference, pull_row,
    pull_state_badge, pull_thread_draft, render_pull_side, review_badge, run_row, run_state,
    run_summary, run_url, state_badge, time, user,
};
pub(in crate::root) use rows::{
    actions, body, browser, icon_label_button, message, quiet_pill, relative_time_label,
};
use stack_merge::{AutoMergeTrack, StackCommand, StackRequest};
pub(in crate::root) use stack_merge::AUTO_MERGE_CONFIRM;

const REFRESH_INTERVAL: Duration = Duration::from_secs(60);
const HEADER_REFRESH_INTERVAL: Duration = Duration::from_secs(120);
const REPOSITORY_INTERVAL: Duration = Duration::from_secs(15);
const CACHE_ENTRIES: usize = 64;

const PULL_FILTERS: [(PullFilter, &str); 4] = [
    (PullFilter::Open, "すべて"),
    (PullFilter::ReviewRequested, "レビュー依頼"),
    (PullFilter::Mine, "自分の PR"),
    (PullFilter::Stack, "スタック"),
];

pub(in crate::root) const STACK_REBASE_CONFIRM: &str = "github.stack-rebase";
pub(in crate::root) const STACK_MERGE_CONFIRM: &str = "github.stack-merge";

const JOB_LOG_PAGE_SIZE: usize = 80;

#[derive(Clone, Debug)]
pub(in crate::root) enum Avatar {
    Loading,
    Ready(PathBuf),
    Failed,
}

enum Activity<'a> {
    Created,
    Commit(&'a github::Commit),
    Comment(&'a Comment, bool),
}

fn activity(detail: &github::PullDetail) -> Vec<Activity<'_>> {
    let mut items = Vec::new();
    if !detail.created_at.is_empty() {
        items.push(Activity::Created);
    }
    items.extend(detail.commits.iter().map(Activity::Commit));
    items.extend(detail.comments.iter().map(|comment| Activity::Comment(comment, false)));
    items.extend(detail.reviews.iter().map(|comment| Activity::Comment(comment, true)));
    if let Some(Ok(inline)) = &detail.inline {
        items.extend(inline.iter().map(|comment| Activity::Comment(comment, true)));
    }
    items.sort_by(|left, right| {
        let time = |item: &Activity<'_>| -> Option<String> {
            match item {
                Activity::Created => (!detail.created_at.is_empty()).then(|| detail.created_at.clone()),
                Activity::Commit(commit) => (!commit.committed_date.is_empty()).then(|| commit.committed_date.clone()),
                Activity::Comment(comment, _) => comment.created_at.as_deref().filter(|at| !at.is_empty()).map(str::to_owned),
            }
        };
        time(left).cmp(&time(right))
    });
    items
}

fn avatar_logins(data: &Data) -> Vec<String> {
    let mut logins = HashSet::new();
    match data {
        Data::Pull(detail) => {
            if let Some(author) = &detail.pull.author { logins.insert(author.login.clone()); }
            for comment in detail.comments.iter().chain(&detail.reviews).chain(detail.inline.iter().flat_map(|result| result.iter().flatten())) {
                if let Some(author) = &comment.author { logins.insert(author.login.clone()); }
            }
            for review in &detail.latest_reviews {
                if let Some(author) = &review.author { logins.insert(author.login.clone()); }
            }
            logins.extend(detail.review_requests.iter().map(|request| request.login.clone()));
            logins.extend(detail.commits.iter().flat_map(|commit| commit.authors.iter().map(|author| author.login.clone())));
        }
        Data::Issue(detail) => {
            if let Some(author) = &detail.author { logins.insert(author.login.clone()); }
            logins.extend(detail.comments.iter().filter_map(|comment| comment.author.as_ref().map(|author| author.login.clone())));
        }
        _ => return Vec::new(),
    }
    logins.into_iter().filter(|login| !login.is_empty()).collect()
}

fn avatar_cache_dir() -> PathBuf {
    hisyocode_core::dlog::dir()
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("cache/avatars")
}

fn fetch_avatar(host: &str, login: &str, path: &std::path::Path) -> Result<PathBuf, String> {
    let result = (|| {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .map_err(|error| error.to_string())?;
        let response = client
            .get(format!("https://{host}/{login}.png?size=64"))
            .send()
            .and_then(reqwest::blocking::Response::error_for_status)
            .map_err(|error| error.to_string())?;
        let bytes = response.bytes().map_err(|error| error.to_string())?;
        if bytes.is_empty() {
            return Err("empty response body".into());
        }
        let parent = path.parent().ok_or_else(|| "cache path has no parent".to_owned())?;
        fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let part = path.with_file_name(format!("{login}.png.part"));
        fs::write(&part, &bytes).map_err(|error| error.to_string())?;
        fs::rename(&part, path).map_err(|error| error.to_string())?;
        Ok(path.to_path_buf())
    })();
    if let Err(error) = &result {
        hisyocode_core::dlog::err("github.avatar", &format!("login={login} error={error}"));
    }
    result
}

fn avatar(login: &str, size: gpui::Pixels, state: Option<&Avatar>, theme: Theme) -> AnyElement {
    match state {
        Some(Avatar::Ready(path)) => img(path.clone())
            .size(size)
            .rounded_full()
            .object_fit(gpui::ObjectFit::Cover)
            .into_any_element(),
        _ => div()
            .size(size)
            .rounded_full()
            .bg(rgb(theme.bg[2]))
            .flex()
            .items_center()
            .justify_center()
            .text_size(theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[1]))
            .child(login.chars().next().map_or(' ', |letter| letter.to_ascii_uppercase()).to_string())
            .into_any_element(),
    }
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

type PullKey = (RepoKey, u64);
type CheckKey = (String, Option<String>);

#[derive(Default)]
pub(in crate::root) struct GithubPanel {
    source: Option<ProjectDirectory>,
    fallback: Option<ProjectDirectory>,
    generation: usize,
    discovery: Refresh,
    repository: Latest<Repository>,
    cache: HashMap<RepoKey, HashMap<Query, Cached>>,
    avatars: HashMap<String, Avatar>,
    tab: Option<PanelTab>,
    shown: Option<Query>,
    pub(in crate::root) detail: Option<Query>,
    job_log: Option<SelectedJob>,
    issue_filter: IssueFilter,
    pull_filter: PullFilter,
    pub(in crate::root) search: String,
    submitted_search: String,
    runs_on_branch: bool,
    pub(in crate::root) refresh_now: bool,
    rerun: Option<(Repository, u64)>,
    merge: Option<(Repository, u64, MergeMethod, String)>,
    merge_menu: bool,
    stack_confirm: Option<StackRequest>,
    stack_jobs: Vec<StackRequest>,
    stack_busy: HashMap<RepoKey, StackCommand>,
    stack_methods: HashMap<PullKey, MergeMethod>,
    stack_results: HashMap<PullKey, (PrStack, Result<StackRunReport, String>)>,
    fix_selection: HashMap<PullKey, FixSelection>,
    fix_busy: bool,
    fix_generation: u64,
    branch_fix_owner: Option<u64>,
    auto_merge_method: Option<MergeMethod>,
    auto_merge_confirm: Option<(Repository, u64, MergeMethod, u64)>,
    auto_merge_busy: HashSet<PullKey>,
    auto_merge_tracked: HashMap<PullKey, AutoMergeTrack>,
    reaction_menu: Option<String>,
    pub(in crate::root) editing: Option<&'static str>,
    drafts: HashMap<&'static str, String>,
    compose: Option<Compose>,
    compose_revision: usize,
    compose_selection: u64,
    submit: bool,
    pr_form: bool,
    pr_draft: bool,
    pub(in crate::root) review: super::github_review::ReviewState,
    pub(in crate::root) projects: super::github_projects::ProjectState,
    pub(in crate::root) tracker: super::tracker_panel::TrackerState,
}

/// 詳細画面の入力欄が何を送るか。
#[derive(Clone, Debug, PartialEq, Eq)]
enum Compose {
    IssueComment(u64),
    IssueLabels(u64),
    IssueAssignees(u64),
    PullReviewers(u64),
    PullLabels(u64),
}

impl Compose {
    fn pull_number(&self) -> Option<u64> {
        match self {
            Self::PullReviewers(number) | Self::PullLabels(number) => Some(*number),
            _ => None,
        }
    }

    fn hint(&self) -> &'static str {
        match self {
            Self::IssueComment(_) => "コメントを入力",
            Self::IssueLabels(_) | Self::PullLabels(_) => "ラベル",
            Self::PullReviewers(_) => "レビュアー",
            Self::IssueAssignees(_) => "担当",
        }
    }
}

impl GithubPanel {
    fn track_auto_merge(&mut self, key: PullKey, method_label: String) {
        self.auto_merge_tracked.entry(key).or_insert(AutoMergeTrack { method_label, result: None });
    }

    fn fetch_avatars(&mut self, host: &str, logins: Vec<String>, cx: &mut Context<RootView>) {
        for login in logins {
            let key = format!("{host}/{login}");
            if self.avatars.contains_key(&key) { continue; }
            let path = avatar_cache_dir().join(host).join(format!("{login}.png"));
            if path.is_file() {
                self.avatars.insert(key, Avatar::Ready(path));
                continue;
            }
            self.avatars.insert(key.clone(), Avatar::Loading);
            let host = host.to_owned();
            let request_login = login.clone();
            cx.spawn(async move |view, cx| {
                let result = cx.background_executor().spawn(async move {
                    fetch_avatar(&host, &request_login, &path)
                }).await;
                let _ = view.update(cx, |root, cx| {
                    root.github.avatars.insert(key, result.map_or(Avatar::Failed, Avatar::Ready));
                    cx.notify();
                });
            }).detach();
        }
    }

    fn observe_auto_merge(&mut self, key: PullKey, pull: &Pull, detail: bool) -> Option<String> {
        if detail {
            if let Some(request) = pull.auto_merge.as_ref() {
                self.track_auto_merge(key.clone(), request.method_label().into());
            }
        }
        if let Some(result) = pull.merge_result() {
            let tracked = self.auto_merge_tracked.get_mut(&key)?;
            if tracked.result.replace(result).is_none() {
                return Some(match result {
                    AutoMergeState::Merged => format!("PR #{} を自動マージでマージしました", pull.number),
                    AutoMergeState::Closed => format!("PR #{} は自動マージ前にクローズされました", pull.number),
                    AutoMergeState::Waiting => unreachable!(),
                });
            }
        } else if detail && pull.auto_merge.is_none() {
            self.auto_merge_tracked.remove(&key);
        }
        None
    }

    fn auto_merge_status(&self, key: &PullKey, detail: &github::PullDetail) -> Option<AutoMergeStatus> {
        detail.auto_merge_status().or_else(|| {
            let tracked = self.auto_merge_tracked.get(key)?;
            Some(AutoMergeStatus {
                method_label: tracked.method_label.clone(),
                state: detail.pull.merge_result()?,
                conditions: Vec::new(),
            })
        })
    }

    fn auto_merge_watching(&self, repo: &RepoKey) -> Vec<u64> {
        self.auto_merge_tracked.iter()
            .filter(|((key, _), tracked)| key == repo && tracked.result.is_none())
            .map(|((_, number), _)| *number).collect()
    }

    pub(in crate::root) fn draft(&self, key: &'static str) -> &str {
        self.drafts.get(key).map_or("", String::as_str)
    }

    pub(in crate::root) fn set_draft(&mut self, key: &'static str, text: String) {
        self.drafts.insert(key, text);
    }

    pub(in crate::root) fn drafts_remove(&mut self, key: &'static str) {
        self.drafts.remove(key);
    }

    pub(in crate::root) fn trim_cache(&mut self, limit: usize) -> usize {
        let count = self.cache.values().map(HashMap::len).sum::<usize>();
        let excess = count.saturating_sub(limit);
        if excess == 0 {
            return 0;
        }
        let mut oldest: Vec<_> = self
            .cache
            .iter()
            .flat_map(|(repo, queries)| {
                queries
                    .iter()
                    .filter(|(_, entry)| !entry.refresh.busy)
                    .map(|(query, entry)| (entry.used, repo.clone(), query.clone()))
            })
            .collect();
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

    pub(in crate::root) fn pr_key(&self, number: u64) -> (String, u64) {
        (self.repo().map(|repo| repo.slug.clone()).unwrap_or_default(), number)
    }

    pub(in crate::root) fn repo(&self) -> Option<&Repository> {
        self.repository.data.as_ref()
    }

    fn accept_repository(&mut self, result: Result<Repository, String>) -> bool {
        self.discovery.busy = false;
        let moved = match &result {
            Ok(repo) => self.repo().map(RepoKey::from) != Some(RepoKey::from(repo)),
            Err(error) => error == github::UNSUPPORTED_ORIGIN && self.repository.data.take().is_some(),
        };
        if moved {
            self.clear_compose();
            self.pull_filter = PullFilter::Open;
            self.detail = None;
            self.job_log = None;
            self.shown = None;
            self.fix_generation += 1;
            self.fix_busy = false;
        }
        self.repository.accept(result) || moved
    }

    fn cached(&self, query: &Query) -> Option<&Cached> {
        self.cache.get(&RepoKey::from(self.repo()?))?.get(query)
    }

    pub(in crate::root) fn reference_lists(&self) -> impl Iterator<Item = &Data> {
        self.repo().and_then(|repo| self.cache.get(&RepoKey::from(repo)))
            .into_iter().flat_map(|queries| queries.iter())
            .filter(|(query, _)| matches!(query, Query::Pulls(_) | Query::Issues(..)))
            .filter_map(|(_, cached)| cached.data.as_ref())
    }

    fn clear_compose(&mut self) {
        self.compose = None;
        self.compose_revision += 1;
        self.drafts.remove("compose");
        if self.editing == Some("compose") {
            self.editing = None;
        }
        self.submit = false;
    }

    fn invalidate_pulls(&mut self, repo: &RepoKey, number: Option<u64>) {
        if let Some(cache) = self.cache.get_mut(repo) {
            for (query, cached) in cache {
                if matches!(query, Query::Pulls(_) | Query::BranchPull(_))
                    || matches!(query, Query::Pull(current) if Some(*current) == number)
                {
                    cached.refresh.started = None;
                }
            }
        }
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

    fn pinned_pull<'a>(&'a self, repo: &Repository, pulls: &'a [Pull]) -> Option<&'a Pull> {
        if self.pull_filter == PullFilter::Open {
            if let Some(pr) = self.branch_pr() {
                return Some(pr);
            }
        }
        let branch = repo.branch.as_deref()?;
        pulls.iter().find(|pr| pr.is_branch(branch))
    }

    fn list_query(&self, tab: PanelTab) -> Query {
        match tab {
            PanelTab::Issue => Query::Issues(self.issue_filter, self.submitted_search.clone()),
            PanelTab::Pull => Query::Pulls(self.pull_filter),
            PanelTab::Projects => Query::Projects,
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
                    | (PanelTab::Pull, Query::Pull(_) | Query::PullDiff(_))
                    | (PanelTab::Actions, Query::Run(_))
                    | (PanelTab::Projects, Query::Project(_))
            )
        })
    }
}

impl RootView {
    pub(crate) fn open_pull_link(&mut self, url: &str, cx: &mut Context<Self>) -> bool {
        let Some(number) = self
            .github
            .repo()
            .and_then(|repo| pull_number_in_repo(repo, url))
        else {
            return false;
        };
        self.close_thread_info();
        self.show_panel_tab(PanelTab::Pull);
        self.show_github_detail(Query::Pull(number), cx);
        true
    }

    pub(in crate::root) fn github_project(&self) -> Result<ProjectDirectory, String> {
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

    pub(in crate::root) fn sync_github(&mut self, cx: &mut Context<Self>) {
        self.sync_tracker(cx);
        if self.settings.open || self.usage_page.open || self.fullscreen_terminal() {
            self.github.tab = None;
            self.github.shown = None;
            return;
        }
        let tab = self
            .panel_tab()
            .filter(|tab| matches!(tab, PanelTab::Issue | PanelTab::Pull | PanelTab::Actions | PanelTab::Projects));
        let header = !self.new_thread.open
            && !self.displaying_hermes()
            && !self.displaying_web_plugin()
            && self.list.selected_session().is_some();
        let hash_mention = self.hash_mention_query().is_some();
        let source = self.github_project().ok();
        let fallback = self
            .terminal_project()
            .ok()
            .filter(|workspace| Some(workspace) != source.as_ref());
        if self.github.source != source || self.github.fallback != fallback {
            let branch_fix = self.github.branch_fix_owner;
            self.reset_github_fix_owner();
            self.github.branch_fix_owner = branch_fix;
        }
        let state = &mut self.github;
        if state.source != source || state.fallback != fallback {
            state.source = source.clone();
            state.fallback = fallback.clone();
            state.generation += 1;
            state.discovery = Refresh::default();
            state.repository = Latest::default();
            state.shown = None;
            state.detail = None;
            state.job_log = None;
            state.search.clear();
            state.submitted_search.clear();
            state.issue_filter = IssueFilter::Open;
            state.pull_filter = PullFilter::Open;
            state.runs_on_branch = false;
            state.review.clear();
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
        if self.github.compose.as_ref().and_then(Compose::pull_number).is_some_and(|number| {
            self.github.compose_selection != self.selection_revision
                || tab != Some(PanelTab::Pull) || self.github.detail != Some(Query::Pull(number))
        }) {
            self.clear_github_compose();
        }
        if std::mem::take(&mut self.github.submit) {
            self.submit_compose(cx);
        }
        let Some(source) = source.filter(|_| tab.is_some() || header || hash_mention) else {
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
                    if state.accept_repository(result) {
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
            tab.filter(|tab| !matches!(tab, PanelTab::Actions | PanelTab::Projects) || repo.host == GitHost::GitHub)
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
        if hash_mention {
            for (filter, _) in PULL_FILTERS {
                let pulls = Query::Pulls(filter);
                let stale = self.github.cached(&pulls).map_or(filter == PullFilter::Open, |cache| {
                    cache.refresh.started.is_none()
                });
                if stale {
                    self.fetch_github(&repo, pulls, now, false, cx);
                }
            }
        }
        let watching = self.github.auto_merge_watching(&RepoKey::from(&repo));
        for number in watching {
            self.fetch_github(&repo, Query::Pull(number), now, false, cx);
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
        if self.github.branch_fix_owner == Some(self.selection_revision) && tab == Some(PanelTab::Pull) {
            let branch = repo.branch.as_ref().map(|branch| Query::BranchPull(branch.clone()));
            let cached = branch.as_ref().and_then(|query| self.github.cached(query));
            if let Some(number) = self.github.branch_pr().map(|pr| pr.number) {
                self.github.branch_fix_owner = None;
                self.show_github_detail(Query::Pull(number), cx);
            } else if branch.is_none() || cached.is_some_and(|cache| !cache.refresh.busy) {
                let error = cached.and_then(|cache| cache.error.clone());
                self.github.branch_fix_owner = None;
                self.last_error = Some(error.unwrap_or_else(|| "現在のブランチに開いている PR はありません".into()));
                cx.notify();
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
        if !self
            .github
            .cache
            .get(&key)
            .is_some_and(|queries| queries.contains_key(&query))
        {
            self.github.trim_cache(CACHE_ENTRIES - 1);
            if self.github.cache.values().map(HashMap::len).sum::<usize>() >= CACHE_ENTRIES {
                return;
            }
        }
        let interval =
            if matches!(query, Query::BranchPull(_)) && self.github.tab != Some(PanelTab::Pull) {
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
        let target = repo.clone();
        let request = query.clone();
        let avatar_host = if repo.host == GitHost::GitHub {
            repo.slug.split_once('/').map(|(host, _)| host.to_owned())
        } else {
            None
        };
        cx.spawn(async move |view, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { github::read(&target, &request) })
                .await;
            let _ = view.update(cx, |root, cx| {
                let visible = root
                    .github
                    .repo()
                    .is_some_and(|repo| RepoKey::from(repo) == key)
                    && (root.github.shown.as_ref() == Some(&query)
                        || root.github.detail.as_ref() == Some(&query));
                if let Some(cached) = root.github.cache.get_mut(&key).and_then(|queries| queries.get_mut(&query)) {
                    if cached.refresh.started.is_none() {
                        cached.refresh.busy = false;
                        cx.notify();
                        return;
                    }
                }
                if avatar_host.is_some() {
                    let mut observe = |pull: &Pull, detail| {
                        let pull_key = (key.clone(), pull.number);
                        if !root.github.auto_merge_busy.contains(&pull_key) {
                            if let Some(note) = root.github.observe_auto_merge(pull_key, pull, detail) {
                                root.fill.note(note);
                            }
                        }
                    };
                    match &result {
                        Ok(Data::Pull(detail)) => observe(&detail.pull, true),
                        Ok(Data::Pulls(pulls)) => pulls.iter().for_each(|pull| observe(pull, false)),
                        _ => {}
                    }
                }
                let (changed, avatar_data) = {
                    let Some(cached) = root
                        .github
                        .cache
                        .get_mut(&key)
                        .and_then(|queries| queries.get_mut(&query))
                    else {
                        return;
                    };
                    cached.refresh.busy = false;
                    match result {
                        Ok(data) => {
                            let recovered = cached.error.take().is_some();
                            let changed = recovered || cached.data.as_ref() != Some(&data);
                            let logins = avatar_logins(&data);
                            cached.data = Some(data);
                            (changed, Some(logins))
                        }
                        Err(error) => {
                            let changed = cached.error.as_ref() != Some(&error);
                            cached.error = Some(error);
                            (changed, None)
                        }
                    }
                };
                if let (Some(host), Some(logins)) = (avatar_host.as_deref(), avatar_data) {
                    root.github.fetch_avatars(host, logins, cx);
                }
                if changed {
                    cx.notify();
                } else if visible {
                    root.notify_right_panel(cx);
                }
            });
        })
        .detach();
    }

    pub(in crate::root) fn show_github_detail(&mut self, detail: Query, cx: &mut Context<Self>) {
        self.focus_composer();
        self.github.job_log = None;
        self.github.clear_compose();
        self.github.detail = Some(detail.clone());
        if let Some(repo) = self.github.repo().cloned() {
            self.fetch_github(&repo, detail, cx.background_executor().now(), true, cx);
        }
        cx.notify();
    }

    fn show_job_log(&mut self, id: u64, name: String, failed_run: Option<(u64, String)>, cx: &mut Context<Self>) {
        self.github.job_log = Some(SelectedJob {
            id,
            name,
            failed_run,
            page: 0,
            scroll: ScrollHandle::new(),
        });
        if let Some(repo) = self.github.repo().cloned() {
            self.fetch_github(&repo, Query::JobLog(id), Instant::now(), true, cx);
        }
        cx.notify();
    }

    pub(in crate::root) fn github_search_key(&mut self, key: &str) -> Option<Result<(), String>> {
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
        self.github.job_log = None;
        self.github.refresh_now = true;
    }

    pub(in crate::root) fn focus_github_draft(&mut self, key: &'static str) {
        self.focus = Focus::GithubDraft;
        self.github.editing = Some(key);
    }

    pub(in crate::root) fn github_draft_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if self.focus != Focus::GithubDraft
            || self.github.editing.is_none()
            || self.palette.open
            || self.settings.open
            || self.pending_confirm.is_some()
        {
            return None;
        }
        match key {
            "enter" if matches!(self.github.editing, Some("pr-body" | "review-body" | "review-line")) => self.type_text("\n"),
            "enter" if self.github.editing == Some("compose") => self.github.submit = true,
            "enter" if self.github.editing == Some("tracker-search") => self.github.tracker.submit = true,
            "enter" => {}
            "escape" => self.focus_composer(),
            _ => return None,
        }
        Some(Ok(()))
    }

    /// 背景で実行し、失敗は画面のエラーに出す。
    pub(in crate::root) fn run_github<T: Send + 'static>(
        &mut self,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        apply: impl FnOnce(&mut Self, T) + 'static,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move { work() }).await;
            let _ = view.update(cx, |root, cx| {
                match result {
                    Ok(value) => {
                        root.last_error = None;
                        apply(root, value);
                    }
                    Err(error) => root.last_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

}

#[cfg(test)]
impl RootView {
    pub(crate) fn seed_test_pulls(&mut self, pulls: Vec<Pull>, now: Instant) {
        let key = RepoKey::from(self.github.repo().unwrap());
        self.github.cache.entry(key).or_default().insert(Query::Pulls(PullFilter::Open), Cached {
            data: Some(Data::Pulls(pulls)),
            refresh: Refresh { started: Some(now), busy: false },
            ..Default::default()
        });
    }

    pub(crate) fn seed_test_issue(&mut self, slug: &str, issue: github::Issue, now: Instant) {
        let project = self.github_project().unwrap();
        let repo = Repository {
            project: project.clone(),
            host: GitHost::GitHub,
            slug: slug.to_owned(),
            branch: Some("main".into()),
        };
        self.github.source = Some(project.clone());
        self.github.fallback = self.terminal_project().ok().filter(|w| w != &project);
        // Seed cache ages from the same clock used by sync_github.
        self.github.discovery.started = Some(now);
        self.github.repository.data = Some(repo.clone());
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
mod tests;
