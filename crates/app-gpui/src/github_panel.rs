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
use hisyocode_core::githost::GitHost;
use hisyocode_core::github::{self, AutoMergeState, AutoMergeStatus, Comment, Data, IssueFilter, Pull, PullFilter, Query, Repository, Run, SelectedCheckFix, SelectedReviewFix};
use hisyocode_core::pr_open::{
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

pub(super) const STACK_REBASE_CONFIRM: &str = "github.stack-rebase";
pub(super) const STACK_MERGE_CONFIRM: &str = "github.stack-merge";

const JOB_LOG_PAGE_SIZE: usize = 80;

#[derive(Clone, Debug)]
pub(super) enum Avatar {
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

struct SelectedJob {
    id: u64,
    name: String,
    failed_run: Option<(u64, String)>,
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
struct FixSelection {
    checks: BTreeSet<CheckKey>,
    reviews: BTreeSet<String>,
}

fn check_key(check: &Check) -> CheckKey {
    (check.name.clone(), check.url.clone())
}

fn review_key(comment: &Comment) -> String {
    if let Some(id) = comment.rest_node_id.as_ref().or(comment.gql_id.as_ref()) {
        return format!("id:{id}");
    }
    format!("{:?}", (&comment.author, &comment.created_at, &comment.path, comment.line, &comment.body))
}

fn fix_reviews(detail: &github::PullDetail) -> impl Iterator<Item = &Comment> {
    detail.reviews.iter()
        .chain(detail.inline.as_ref().and_then(|result| result.as_ref().ok()).into_iter().flatten())
        .filter(|comment| !comment.body.trim().is_empty())
}

impl FixSelection {
    fn toggle(&mut self, check: Option<CheckKey>, review: Option<String>) {
        if let Some(key) = check {
            if !self.checks.remove(&key) {
                self.checks.insert(key);
            }
        }
        if let Some(key) = review {
            if !self.reviews.remove(&key) {
                self.reviews.insert(key);
            }
        }
    }

    fn selected(&self, detail: &github::PullDetail) -> (Vec<Check>, Vec<SelectedReviewFix>) {
        let checks = detail.pull.checks.iter().filter(|check| {
            check.state == CheckState::Failed && self.checks.contains(&check_key(check))
        }).cloned().collect();
        let reviews = fix_reviews(detail).filter(|comment| self.reviews.contains(&review_key(comment)))
            .map(|comment| SelectedReviewFix {
                author: user(comment.author.as_ref()).unwrap_or("投稿者不明").into(),
                path: comment.path.clone(),
                line: comment.line,
                body: comment.body.clone(),
            }).collect();
        (checks, reviews)
    }
}

pub(super) struct FixSend {
    pull: Option<(PullKey, FixSelection)>,
    started: Instant,
}

impl FixSend {
    pub(super) fn log_result(&self, result: &str) {
        let (number, checks, reviews) = self.pull.as_ref().map_or((0, 0, 0), |((_, number), selection)| {
            (*number, selection.checks.len(), selection.reviews.len())
        });
        hisyocode_core::dlog::kv("github.fix", &[
            ("pr", &number.to_string()),
            ("checks", &checks.to_string()),
            ("reviews", &reviews.to_string()),
            ("result", result),
            ("ms", &self.started.elapsed().as_millis().to_string()),
        ]);
    }
}

struct AutoMergeTrack {
    method_label: String,
    result: Option<AutoMergeState>,
}

fn auto_merge_result_label(state: AutoMergeState) -> &'static str {
    match state {
        AutoMergeState::Waiting => "待機中",
        AutoMergeState::Merged => "自動マージでマージしました",
        AutoMergeState::Closed => "自動マージ前にクローズされました",
    }
}

pub(super) const AUTO_MERGE_CONFIRM: &str = "github.auto-merge";
const MERGE_METHODS: [(MergeMethod, &str); 3] = [
    (MergeMethod::Merge, "マージ"),
    (MergeMethod::Squash, "スカッシュ"),
    (MergeMethod::Rebase, "リベース"),
];

#[derive(Clone, Copy)]
enum StackCommand {
    Rebase,
    Merge(MergeMethod),
}

impl StackCommand {
    fn command(self) -> &'static str {
        match self {
            Self::Rebase => STACK_REBASE_CONFIRM,
            Self::Merge(_) => STACK_MERGE_CONFIRM,
        }
    }

    fn busy_label(self) -> &'static str {
        match self {
            Self::Rebase => "リベース中…",
            Self::Merge(_) => "マージ中…",
        }
    }
}

struct StackRequest {
    repo: Repository,
    stack: PrStack,
    command: StackCommand,
    revision: u64,
}

impl StackRequest {
    fn run(&self, strip_ai: bool) -> Result<StackRunReport, String> {
        match self.command {
            StackCommand::Rebase => {
                if RepoKey::from(&github::repository(&self.repo.project)?) != RepoKey::from(&self.repo) {
                    return Err("対象のリポジトリが変わりました".into());
                }
                let nodes: Vec<_> = self.stack.nodes.iter().map(|node| StackRebaseTarget {
                    number: node.pr.number,
                    title: node.pr.title.clone(),
                    head: node.pr.head_ref_name.clone(),
                    base: node.pr.base_ref_name.clone(),
                    expected_head_sha: node.pr.head_ref_oid.clone(),
                    parent_base: self.stack.nodes.iter().find(|parent| Some(parent.pr.number) == node.parent_number)
                        .map(|parent| parent.pr.base_ref_name.clone()),
                }).collect();
                pr_open::rebase_stack_in(&self.repo.project, &nodes, Some(&self.repo.slug))
            }
            StackCommand::Merge(method) => {
                let nodes: Vec<_> = self.stack.nodes.iter().map(|node| StackMergeTarget {
                    number: node.pr.number,
                    title: node.pr.title.clone(),
                    head: node.pr.head_ref_name.clone(),
                    base: node.pr.base_ref_name.clone(),
                    expected_head_sha: node.pr.head_ref_oid.clone(),
                }).collect();
                Ok(pr_open::merge_stack_in(&self.repo.project, &nodes, method, strip_ai, Some(&self.repo.slug)))
            }
        }
    }
}

fn same_stack_members(a: &PrStack, b: &PrStack) -> bool {
    a.nodes.iter().map(|node| node.pr.number).eq(b.nodes.iter().map(|node| node.pr.number))
}

fn stack_status_text(status: &StackStepStatus) -> String {
    match status {
        StackStepStatus::Rebased => "リベースしました".into(),
        StackStepStatus::UpToDate => "最新".into(),
        StackStepStatus::Merged => "マージしました".into(),
        StackStepStatus::AlreadyMerged => "すでにマージされています".into(),
        StackStepStatus::Conflict { message, .. } => format!("競合で停止しました。{message}"),
        StackStepStatus::Failed(message) => format!("処理できませんでした。{message}"),
        StackStepStatus::Skipped(message) => format!("スキップしました。{message}"),
    }
}

#[derive(Default)]
pub(super) struct GithubPanel {
    source: Option<ProjectDirectory>,
    fallback: Option<ProjectDirectory>,
    generation: usize,
    discovery: Refresh,
    repository: Latest<Repository>,
    cache: HashMap<RepoKey, HashMap<Query, Cached>>,
    avatars: HashMap<String, Avatar>,
    tab: Option<PanelTab>,
    shown: Option<Query>,
    pub(super) detail: Option<Query>,
    job_log: Option<SelectedJob>,
    issue_filter: IssueFilter,
    pull_filter: PullFilter,
    pub(super) search: String,
    submitted_search: String,
    runs_on_branch: bool,
    pub(super) refresh_now: bool,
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
    pub(super) editing: Option<&'static str>,
    drafts: HashMap<&'static str, String>,
    compose: Option<Compose>,
    compose_revision: usize,
    compose_selection: u64,
    submit: bool,
    pr_form: bool,
    pr_draft: bool,
    pub(super) review: super::github_review::ReviewState,
    pub(super) projects: super::github_projects::ProjectState,
    pub(super) tracker: super::tracker_panel::TrackerState,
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

    pub(super) fn draft(&self, key: &'static str) -> &str {
        self.drafts.get(key).map_or("", String::as_str)
    }

    pub(super) fn set_draft(&mut self, key: &'static str, text: String) {
        self.drafts.insert(key, text);
    }

    pub(super) fn drafts_remove(&mut self, key: &'static str) {
        self.drafts.remove(key);
    }

    pub(super) fn trim_cache(&mut self, limit: usize) -> usize {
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

    pub(super) fn pr_key(&self, number: u64) -> (String, u64) {
        (self.repo().map(|repo| repo.slug.clone()).unwrap_or_default(), number)
    }

    pub(super) fn repo(&self) -> Option<&Repository> {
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

    pub(super) fn reference_lists(&self) -> impl Iterator<Item = &Data> {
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

    pub(super) fn reset_github_fix_owner(&mut self) {
        if self.github.compose.as_ref().and_then(Compose::pull_number).is_some() {
            self.clear_github_compose();
        }
        self.github.fix_generation += 1;
        self.github.fix_busy = false;
        self.github.branch_fix_owner = None;
        self.github.auto_merge_confirm = None;
        self.github.stack_confirm = None;
        if self.pending_confirm.as_ref().is_some_and(|pending|
            matches!(pending.command.as_str(), AUTO_MERGE_CONFIRM | STACK_REBASE_CONFIRM | STACK_MERGE_CONFIRM))
        {
            self.pending_confirm = None;
        }
    }

    pub(super) fn open_branch_ci_fix(&mut self) -> Result<(), String> {
        self.github_project()?;
        self.palette.close();
        self.show_panel_tab(PanelTab::Pull);
        self.github.detail = None;
        self.github.refresh_now = true;
        self.github.branch_fix_owner = Some(self.selection_revision);
        Ok(())
    }

    pub(super) fn complete_github_fix_send(&mut self, batch: FixSend) {
        batch.log_result("sent");
        if let Some((key, submitted)) = batch.pull {
            if let Some(selection) = self.github.fix_selection.get_mut(&key) {
                selection.checks.retain(|check| !submitted.checks.contains(check));
                selection.reviews.retain(|review| !submitted.reviews.contains(review));
            }
        }
        self.fill.note("AI に修正を依頼しました");
    }

    fn start_github_fix(
        &mut self, repo: &Repository, batch: FixSend, send: bool,
        work: impl FnOnce() -> Option<String> + Send + 'static, cx: &mut Context<Self>,
    ) {
        if self.github.fix_busy || self.github.repo() != Some(repo) {
            return;
        }
        if self.displaying_web_plugin() || self.displaying_hermes() || self.showing_external_thread()
            || self.composer_answers_question() || (!self.new_thread.open && self.displayed_key().is_none())
        {
            self.last_error = Some("この会話には依頼文を渡せません".into());
            cx.notify();
            return;
        }
        self.github.fix_generation += 1;
        self.github.fix_busy = true;
        let generation = self.github.fix_generation;
        let repository_generation = self.github.generation;
        let revision = self.selection_revision;
        let thread = self.displayed_key();
        let project = (self.github_project().ok(), self.terminal_project().ok());
        let provider = self.new_thread.open.then(|| (self.new_thread.provider.clone(), self.new_thread.account_profile.clone()));
        let repo = repo.clone();
        cx.spawn(async move |view, cx| {
            let text = cx.background_executor().spawn(async move { work() }).await;
            let _ = view.update(cx, |root, cx| {
                if root.github.fix_generation != generation {
                    batch.log_result("discarded");
                    return;
                }
                root.github.fix_busy = false;
                if root.selection_revision != revision || root.displayed_key() != thread
                    || root.github.generation != repository_generation || root.github.repo() != Some(&repo)
                    || (root.github_project().ok(), root.terminal_project().ok()) != project
                    || root.new_thread.open.then(|| (root.new_thread.provider.clone(), root.new_thread.account_profile.clone())) != provider
                    || root.composer_answers_question()
                {
                    batch.log_result("discarded");
                } else if let Some(text) = text {
                    if send {
                        root.last_error = root.send_diff_prompt(super::DiffPromptBatch::GithubFix(batch), text).err();
                    } else {
                        batch.log_result("inserted");
                        root.insert_diff_prompt(text, "依頼文を入力欄へ入れました");
                        root.last_error = None;
                    }
                }
                cx.notify();
            });
        }).detach();
        cx.notify();
    }

    fn start_pull_fix(&mut self, key: PullKey, send: bool, cx: &mut Context<Self>) {
        let Some(repo) = self.github.repo().cloned().filter(|repo| RepoKey::from(repo) == key.0) else { return };
        let Some(Data::Pull(detail)) = self.github.cached(&Query::Pull(key.1)).and_then(|cache| cache.data.as_ref()) else { return };
        let Some(selection) = self.github.fix_selection.get(&key) else { return };
        let (checks, reviews) = selection.selected(detail);
        if checks.is_empty() && reviews.is_empty() {
            return;
        }
        let title = detail.pull.title.clone();
        let number = key.1;
        let submitted = FixSelection {
            checks: checks.iter().map(check_key).collect(),
            reviews: fix_reviews(detail).map(review_key).filter(|key| selection.reviews.contains(key)).collect(),
        };
        let batch = FixSend { pull: Some((key, submitted)), started: Instant::now() };
        let target = repo.clone();
        self.start_github_fix(&repo, batch, send, move || {
            let checks = checks.into_iter().map(|check| {
                let log_tail = github::failed_check_log(&target, &check);
                SelectedCheckFix { name: check.name, url: check.url, log_tail }
            }).collect::<Vec<_>>();
            github::format_ci_and_review_fix_prompt(number, &title, &checks, &reviews)
        }, cx);
    }

    fn render_job_fix_actions(
        &self, repo: &Repository, run_id: u64, workflow: &str, job_id: u64, job_name: &str,
        theme: Theme, cx: &mut Context<Self>,
    ) -> Div {
        actions().children([(false, "入力欄へ入れる"), (true, "AI に渡して直す")].map(|(send, label)| {
            let (repo, workflow, job_name) = (repo.clone(), workflow.to_owned(), job_name.to_owned());
            ui::compact_button((if send { "github-job-fix-send" } else { "github-job-fix-insert" }, job_id),
                label, ButtonVariant::Secondary, false, !self.github.fix_busy, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    let (target, workflow, job_name) = (repo.clone(), workflow.clone(), job_name.clone());
                    let batch = FixSend { pull: None, started: Instant::now() };
                    root.start_github_fix(&repo, batch, send, move || {
                        let log = github::failed_job_log(&target, job_id);
                        Some(github::format_failed_job_prompt(&workflow, run_id, &job_name, log.as_deref()))
                    }, cx);
                }))
        }))
    }

    fn render_pull_fix_actions(
        &self, key: PullKey, detail: &github::PullDetail, theme: Theme, cx: &mut Context<Self>,
    ) -> Option<Div> {
        let failed = detail.pull.checks.iter().filter(|check| check.state == CheckState::Failed)
            .map(check_key).collect::<BTreeSet<_>>();
        let has_reviews = fix_reviews(detail).next().is_some();
        if failed.is_empty() && !has_reviews {
            return None;
        }
        let (checks, reviews) = self.github.fix_selection.get(&key).map_or((0, 0), |selection| {
            (selection.checks.intersection(&failed).count(),
                fix_reviews(detail).filter(|comment| selection.reviews.contains(&review_key(comment))).count())
        });
        let selected = checks + reviews > 0;
        let ready = selected && !self.github.fix_busy;
        let (all_key, clear_key) = (key.clone(), key.clone());
        let bar = actions()
                .child(ui::compact_button("github-fix-all", "失敗チェックを全選択", ButtonVariant::Ghost,
                    false, !failed.is_empty() && checks < failed.len(), theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.github.fix_selection.entry(all_key.clone()).or_default().checks = failed.clone();
                        cx.notify();
                    })))
                .child(ui::compact_button("github-fix-clear", "選択を外す", ButtonVariant::Ghost, false, selected, theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.github.fix_selection.remove(&clear_key);
                        cx.notify();
                    })))
                .children([(false, "github-fix-insert", "入力欄へ入れる"), (true, "github-fix-send", "AI に渡して直す")].map(|(send, id, label)| {
                    let key = key.clone();
                    ui::compact_button(id, label, ButtonVariant::Secondary, false, ready, theme)
                        .debug_selector(move || id.into())
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| root.start_pull_fix(key.clone(), send, cx)))
                }));
        Some(div().flex().flex_col().gap(theme::SP_2)
            .child(message(&format!("選択: チェック {checks} 件 / 指摘 {reviews} 件"), theme))
            .child(bar))
    }

    pub(super) fn sync_github(&mut self, cx: &mut Context<Self>) {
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

    pub(super) fn show_github_detail(&mut self, detail: Query, cx: &mut Context<Self>) {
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
        self.github.job_log = None;
        self.github.refresh_now = true;
    }

    pub(super) fn focus_github_draft(&mut self, key: &'static str) {
        self.focus = Focus::GithubDraft;
        self.github.editing = Some(key);
    }

    pub(super) fn github_draft_key(&mut self, key: &str) -> Option<Result<(), String>> {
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
    pub(super) fn run_github<T: Send + 'static>(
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

    fn open_pr_form(&mut self, window: &mut gpui::Window, cx: &mut Context<Self>) {
        self.github.pr_form = true;
        if self.github.draft("pr-base").is_empty() {
            if let Some(project) = self.github.repo().map(|repo| repo.project.clone()) {
                self.run_github(
                    move || Ok(hisyocode_core::pr_open::default_base(&project)),
                    |root, base| {
                        if root.github.draft("pr-base").is_empty() {
                            root.github.set_draft("pr-base", base);
                        }
                    },
                    cx,
                );
            }
        }
        self.focus_github_draft("pr-title");
        self.ensure_focus(cx).focus(window);
        cx.notify();
    }

    fn generate_pr_draft(&mut self, cx: &mut Context<Self>) {
        let Some(home) = self.term_base.clone() else { return };
        let Some(project) = self.github.repo().map(|repo| repo.project.clone()) else { return };
        let base = self.github.draft("pr-base").trim().to_owned();
        let session = self.list.selected_session();
        let agent = session
            .map(|session| session.agent.clone())
            .filter(hisyocode_core::titles::supported)
            .unwrap_or(hisyocode_core::session::AgentKind::Claude);
        let native_id = session.map(|session| session.id.0.clone());
        let conversation = session.map(hisyocode_core::generate::conversation_excerpt).unwrap_or_default();
        let location = project.location.clone();
        self.run_github(
            move || {
                let mut context = hisyocode_core::pr_open::draft_context(&project, &base)?;
                context.conversation = conversation;
                let account = native_id
                    .and_then(|id| hisyocode_core::event_replay::load_meta(&home, &id))
                    .and_then(|meta| meta.account_profile);
                let prompt = hisyocode_core::generate::pr_draft_prompt(&context);
                let output = hisyocode_core::titles::TitleCli
                    .complete(&home, &agent, &location, account.as_deref(), &prompt, 90, 16 * 1024)
                    .map_err(|_| "文案を生成できませんでした".to_owned())?;
                hisyocode_core::generate::parse_pr_draft(&output).ok_or_else(|| "文案を生成できませんでした".to_owned())
            },
            |root, (title, body)| {
                root.github.set_draft("pr-title", title);
                root.github.set_draft("pr-body", body);
            },
            cx,
        );
    }

    fn submit_pr_form(&mut self, cx: &mut Context<Self>) {
        let Some(repo) = self.github.repo().cloned() else { return };
        let key = RepoKey::from(&repo);
        let project = repo.project;
        let title = self.github.draft("pr-title").to_owned();
        let body = self.github.draft("pr-body").to_owned();
        let options = hisyocode_core::pr_open::CreateOptions {
            base: Some(self.github.draft("pr-base").to_owned()),
            draft: self.github.pr_draft,
        };
        self.run_github(
            move || hisyocode_core::pr_open::create_in(&project, &title, &body, &options),
            move |root, text| {
                root.github.invalidate_pulls(&key, None);
                for key in ["pr-title", "pr-body"] {
                    root.github.drafts.remove(key);
                }
                root.github.pr_form = false;
                root.github.refresh_now = true;
                root.focus_composer();
                root.fill.note(text.clone());
                root.last_pr = Some(text);
            },
            cx,
        );
    }

    pub(super) fn draft_field(
        &self,
        id: &'static str,
        key: &'static str,
        hint: &'static str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<Div> {
        let focused = self.focus == Focus::GithubDraft && self.github.editing == Some(key);
        let multiline = matches!(key, "pr-body" | "review-body" | "review-line");
        ui::input_shell(id, focused, false, theme)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .when(multiline, |field| field.items_start().min_h(px(96.)).max_h(px(220.)).overflow_y_scroll().py(theme::SP_1_5))
            .when(!multiline, |field| field.h(theme::CONTROL_H))
            .px(theme::SP_2)
            .child(input_field(&self.text_input, InputField::GithubDraft(key), self.github.draft(key), hint, cx).flex_1().min_w_0())
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |root, _: &MouseDownEvent, window, cx| {
                    root.focus_github_draft(key);
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                }),
            )
    }

    fn render_pr_form(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let bar = div().flex().flex_col().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_2).flex_shrink_0().border_b_1().border_color(rgb(theme.line));
        if !self.github.pr_form {
            return bar.child(actions().child(
                ui::compact_button("github-pr-new", "PR を作る", ButtonVariant::Secondary, false, true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| root.open_pr_form(window, cx))),
            ));
        }
        let draft = self.github.pr_draft;
        bar.child(self.draft_field("github-pr-title-field", "pr-title", "件名", theme, cx))
            .child(self.draft_field("github-pr-body-field", "pr-body", "本文", theme, cx))
            .child(self.draft_field("github-pr-base-field", "pr-base", "宛先ブランチ", theme, cx))
            .child(
                actions()
                    .child(
                        ui::compact_button("github-pr-draft", "ドラフト", ButtonVariant::Secondary, draft, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.github.pr_draft = !root.github.pr_draft;
                                cx.notify();
                            })),
                    )
                    .child(
                        ui::compact_button("github-pr-generate", "文案を生成", ButtonVariant::Secondary, false, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| root.generate_pr_draft(cx))),
                    )
                    .child(
                        ui::compact_button("github-pr-submit", "作成", ButtonVariant::Primary, false, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| root.submit_pr_form(cx))),
                    )
                    .child(
                        ui::compact_button("github-pr-cancel", "閉じる", ButtonVariant::Ghost, false, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.github.pr_form = false;
                                root.focus_composer();
                                cx.notify();
                            })),
                    ),
            )
    }

    fn thread_links(&self) -> Vec<hisyocode_core::prlink::PrLink> {
        self.list
            .selected_session()
            .and_then(|session| self.sidebar.store.threads.get(&self.thread_anchor(&hisyocode_core::threads::ThreadKey::of(session))))
            .map(|meta| meta.links.clone())
            .unwrap_or_default()
    }

    fn toggle_thread_link(&mut self, link: hisyocode_core::prlink::PrLink, cx: &mut Context<Self>) {
        let Some(key) = self.list.selected_session().map(hisyocode_core::threads::ThreadKey::of).map(|key| self.thread_anchor(&key)) else { return };
        if self.thread_links().iter().any(|item| item.url == link.url) {
            self.sidebar.unlink_item(key, &link.url);
        } else {
            self.sidebar.link_item(key, link);
            self.apply_closed_pr_action();
        }
        cx.notify();
    }

    pub(super) fn render_thread_links(&self, theme: Theme, cx: &mut Context<Self>) -> Vec<AnyElement> {
        self.thread_links()
            .into_iter()
            .enumerate()
            .map(|(index, link)| {
                use hisyocode_core::prlink::{LinkKind, PrState};
                let issue = link.kind == LinkKind::Issue;
                let label = format!("{} #{}", if issue { "Issue" } else { "PR" }, link.number);
                let state = match link.state {
                    PrState::Open => "オープン",
                    PrState::Merged => "マージ",
                    PrState::Closed => "クローズ",
                };
                let tooltip = match &link.title {
                    Some(title) => format!("{title}（{state}）"),
                    None => state.to_owned(),
                };
                let number = link.number;
                let url = link.url.clone();
                let item = if issue {
                    LinkItem::github("Issue", number, link.title.as_deref().unwrap_or_default(), link.url.clone())
                } else {
                    LinkItem::github("PR", number, link.title.as_deref().unwrap_or_default(), link.url.clone())
                };
                let open = toolbar_button(("github-thread-link", index), &label, &tooltip, theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.close_thread_info();
                        root.show_panel_tab(if issue { PanelTab::Issue } else { PanelTab::Pull });
                        root.show_github_detail(if issue { Query::Issue(number) } else { Query::Pull(number) }, cx);
                    }));
                div()
                    .flex()
                    .items_center()
                    .child(with_link_actions(open, item, true, cx))
                    .child(
                        ui::icon_close_button(("github-thread-unlink", index), "外す", theme).on_click(
                            cx.listener(move |root, _: &ClickEvent, _, cx| {
                                if let Some(key) = root.list.selected_session().map(hisyocode_core::threads::ThreadKey::of) {
                                    root.sidebar.unlink_item(key, &url);
                                    cx.notify();
                                }
                            }),
                        ),
                    )
                    .into_any_element()
            })
            .collect()
    }

    fn clear_github_compose(&mut self) {
        if self.focus == Focus::GithubDraft && self.github.editing == Some("compose") {
            self.focus_composer();
        }
        self.github.clear_compose();
    }

    fn begin_compose(&mut self, compose: Compose, window: &mut gpui::Window, cx: &mut Context<Self>) {
        self.github.clear_compose();
        self.github.compose = Some(compose);
        self.github.compose_selection = self.selection_revision;
        self.focus_github_draft("compose");
        self.ensure_focus(cx).focus(window);
        cx.notify();
    }

    fn finish_github_edit(&mut self, sent: Option<Compose>, note: &str) {
        if sent.is_some() && self.github.compose == sent {
            self.github.clear_compose();
        }
        self.github.refresh_now = true;
        self.focus_composer();
        self.fill.note(note);
    }

    fn submit_compose(&mut self, cx: &mut Context<Self>) {
        let Some(compose) = self.github.compose.clone() else { return };
        let Some(repo) = self.github.repo().cloned() else { return };
        if let Some(number) = compose.pull_number() {
            self.submit_pull_edit(repo, number, compose, cx);
            return;
        }
        let text = self.github.draft("compose").trim().to_owned();
        let sent = Some(compose.clone());
        let (number, edit, note) = match compose {
            Compose::IssueComment(number) => (number, github::IssueEdit::Comment(text), "コメントしました"),
            Compose::IssueLabels(number) => {
                let (add, remove) = github::split_changes(&text);
                (number, github::IssueEdit::Labels { add, remove }, "ラベルを変更しました")
            }
            Compose::IssueAssignees(number) => {
                let (add, remove) = github::split_changes(&text);
                (number, github::IssueEdit::Assignees { add, remove }, "担当を変更しました")
            }
            Compose::PullReviewers(_) | Compose::PullLabels(_) => unreachable!(),
        };
        self.run_github(
            move || github::edit_issue(&repo, number, &edit),
            move |root, ()| root.finish_github_edit(sent, note),
            cx,
        );
    }

    fn submit_pull_edit(&mut self, repo: Repository, number: u64, compose: Compose, cx: &mut Context<Self>) {
        let text = self.github.draft("compose").to_owned();
        let (add, remove) = github::split_changes(&text);
        let (edit, note) = match compose {
            Compose::PullReviewers(_) => (
                github::PullEdit { add_reviewers: add, remove_reviewers: remove, ..Default::default() },
                "レビュアーを更新しました",
            ),
            Compose::PullLabels(_) => (
                github::PullEdit { add_labels: add, remove_labels: remove, ..Default::default() },
                "ラベルを更新しました",
            ),
            _ => unreachable!(),
        };
        let key = RepoKey::from(&repo);
        let revision = self.github_compose_revision();
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move { github::edit_pull(&repo, number, &edit) }).await;
            let _ = view.update(cx, |root, cx| {
                root.finish_pull_edit((key, number), revision, &text, note, result);
                cx.notify();
            });
        }).detach();
    }

    fn github_compose_revision(&self) -> (u64, usize, usize) {
        (self.selection_revision, self.github.generation, self.github.compose_revision)
    }

    fn finish_pull_edit(
        &mut self, (key, number): PullKey, revision: (u64, usize, usize), text: &str, note: &str, result: Result<(), String>,
    ) {
        let active = self.github_compose_revision() == revision
            && self.github.detail == Some(Query::Pull(number))
            && self.panel_tab() == Some(PanelTab::Pull)
            && self.github.repo().is_some_and(|repo| RepoKey::from(repo) == key);
        match result {
            Ok(()) => {
                self.github.invalidate_pulls(&key, Some(number));
                if active {
                    self.last_error = None;
                    if self.github.draft("compose") == text {
                        self.clear_github_compose();
                    }
                    self.fill.note(note);
                }
            }
            Err(error) => self.last_error = Some(error)
        }
    }

    fn set_issue_state(&mut self, number: u64, close: bool, cx: &mut Context<Self>) {
        let Some(repo) = self.github.repo().cloned() else { return };
        let edit = if close { github::IssueEdit::Close } else { github::IssueEdit::Reopen };
        let note = if close { "Issue を閉じました" } else { "Issue を開き直しました" };
        self.run_github(
            move || github::edit_issue(&repo, number, &edit),
            move |root, ()| root.finish_github_edit(None, note),
            cx,
        );
    }

    /// 入力欄と送信ボタン。詳細画面の下に置く。
    fn render_compose(&self, theme: Theme, cx: &mut Context<Self>) -> Option<Div> {
        let compose = self.github.compose.as_ref()?;
        if compose.pull_number().is_some() != matches!(self.github.detail, Some(Query::Pull(_))) {
            return None;
        }
        Some(
            div()
                .flex()
                .items_center()
                .gap(theme::SP_1_5)
                .child(div().flex_1().min_w_0().child(
                    self.draft_field("github-compose-field", "compose", compose.hint(), theme, cx),
                ))
                .child(
                    ui::compact_button(
                        "github-compose-submit",
                        if compose.pull_number().is_some() { "保存" } else { "送信" },
                        ButtonVariant::Secondary,
                        false,
                        true,
                        theme,
                    )
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.submit_compose(cx);
                    })),
                ),
        )
    }

    pub(super) fn github_draft(&mut self, project: &ProjectDirectory, draft: String) -> Result<(), String> {
        if self.new_thread.open
            && (!self.composer.draft.is_empty() || !self.composer.attachments.is_empty())
        {
            return Err("新規スレッドに下書きがあります".into());
        }
        let location = self
            .live
            .locations
            .iter()
            .position(|location| location == &project.location)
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
                    == Ok(project)
            })
            .map(|workspace| workspace.id);
        self.open_new_thread()?;
        let location = self.live.locations[location].clone();
        self.set_fresh_location(None, location);
        self.set_fresh_folder(project.cwd.to_string_lossy().into_owned());
        self.new_thread.workspace = workspace;
        self.composer.set_draft(draft);
        Ok(())
    }

    fn start_pull_thread(&mut self, project: ProjectDirectory, draft: String, cx: &mut Context<Self>) {
        let selection = self.selection_revision;
        self.run_github(
            move || github::main_checkout(&project),
            move |root, project| {
                if root.selection_revision == selection {
                    root.last_error = root.open_pull_draft(&project, draft).err();
                }
            },
            cx,
        );
    }

    fn open_pull_draft(&mut self, project: &ProjectDirectory, draft: String) -> Result<(), String> {
        self.github_draft(project, draft)?;
        self.new_thread.worktree = Some(false);
        self.new_thread.worktree_base = None;
        self.new_thread.worktree_branch = None;
        Ok(())
    }

    pub(super) fn start_worktree_thread(
        &mut self,
        project: ProjectDirectory,
        start: impl FnOnce() -> Result<github::WorktreeStart, String> + Send + 'static,
        draft: String,
        cx: &mut Context<Self>,
    ) {
        self.run_github(
            start,
            move |root, start| match root.github_draft(&project, draft) {
                Ok(()) => {
                    root.new_thread.worktree = Some(true);
                    root.new_thread.worktree_base = Some(start.base);
                    root.new_thread.worktree_branch = Some(start.branch);
                }
                Err(error) => root.last_error = Some(error),
            },
            cx,
        );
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

    fn ask_github_stack(&mut self, repo: Repository, stack: PrStack, command: StackCommand) {
        let mut lines = vec![repo.slug.clone()];
        lines.extend(stack.nodes.iter().enumerate().map(|(index, node)| {
            format!("{}. #{} {}", index + 1, node.pr.number, node.pr.title)
        }));
        let title = match command {
            StackCommand::Rebase => {
                lines.push("--force-with-lease でリモートのブランチを更新します。".into());
                "順にリベース"
            }
            StackCommand::Merge(method) => {
                let label = MERGE_METHODS.iter().find(|(choice, _)| *choice == method).unwrap().1;
                lines.push(format!("マージ方式  {label}"));
                "順にマージ"
            }
        };
        self.github.stack_confirm = Some(StackRequest { repo, stack, command, revision: self.selection_revision });
        self.pending_confirm = Some(PendingConfirm {
            command: command.command().into(),
            title: title.into(),
            detail: lines.join("\n"),
            thread_keys: Vec::new(),
        });
    }

    pub(super) fn confirm_github_stack(&mut self) -> Result<(), String> {
        let request = self.github.stack_confirm.take().ok_or("操作するスタックがありません")?;
        if request.revision != self.selection_revision || self.github.repo() != Some(&request.repo) {
            return Err("対象のリポジトリが変わりました".into());
        }
        let repo = RepoKey::from(&request.repo);
        if self.github.stack_busy.contains_key(&repo) {
            return Err("このリポジトリのスタック操作を実行中です".into());
        }
        self.github.stack_busy.insert(repo, request.command);
        self.github.stack_jobs.push(request);
        Ok(())
    }

    pub(super) fn drive_github_stacks(&mut self, cx: &mut Context<Self>) {
        for request in std::mem::take(&mut self.github.stack_jobs) {
            let strip_ai = self.fill.prefs.strip_ai_coauthors;
            cx.spawn(async move |view, cx| {
                let (request, result) = cx.background_executor().spawn(async move {
                    let started = Instant::now();
                    let _span = hisyocode_core::dlog::slow(request.command.command());
                    let result = request.run(strip_ai);
                    hisyocode_core::dlog::kv(request.command.command(), &[
                        ("repo", &request.repo.slug),
                        ("root_pr", &request.stack.nodes[0].pr.number.to_string()),
                        ("count", &request.stack.nodes.len().to_string()),
                        ("result", match &result {
                            Ok(report) if report.cleanup_error.is_some() => "cleanup_failed",
                            Ok(report) if report.steps.iter().any(|step| matches!(step.status, StackStepStatus::Failed(_) | StackStepStatus::Conflict { .. })) => "stopped",
                            Ok(_) => "ok",
                            Err(_) => "failed",
                        }),
                        ("ms", &started.elapsed().as_millis().to_string()),
                    ]);
                    (request, result)
                }).await;
                let _ = view.update(cx, |root, cx| {
                    root.finish_github_stack(request, result);
                    cx.notify();
                });
            }).detach();
        }
    }

    fn finish_github_stack(&mut self, request: StackRequest, result: Result<StackRunReport, String>) {
        let key = RepoKey::from(&request.repo);
        self.github.stack_busy.remove(&key);
        for node in &request.stack.nodes {
            self.github.invalidate_pulls(&key, Some(node.pr.number));
        }
        if self.github.repo().is_some_and(|repo| RepoKey::from(repo) == key) {
            self.github.refresh_now = true;
        }
        let error = match &result {
            Ok(report) => {
                let error = report.steps.iter().find_map(|step| match &step.status {
                    StackStepStatus::Conflict { .. } | StackStepStatus::Failed(_) => {
                        Some(format!("PR #{}  {}", step.number, stack_status_text(&step.status)))
                    }
                    _ => None,
                }).or_else(|| report.cleanup_error.clone());
                if error.is_none() {
                    self.fill.note(match report.action {
                        StackAction::Rebase => "スタックのリベースが完了しました",
                        StackAction::Merge => "スタックのマージが完了しました",
                    });
                }
                error
            }
            Err(error) => Some(error.clone()),
        };
        self.github.stack_results.insert((key, request.stack.nodes[0].pr.number), (request.stack, result));
        if let Some(error) = error {
            self.fill.announce_error(&error);
            self.last_error = Some(error);
        }
    }

    fn render_pr_stacks(&self, pulls: &[Pull], repo: &Repository, theme: Theme, cx: &mut Context<Self>) -> Div {
        let key = RepoKey::from(repo);
        let stacks = pr_open::build_stacks(pulls);
        let mut list = div().flex().flex_col().gap(theme::SP_3)
            .when_some(self.github.stack_busy.get(&key), |list, command| {
                list.child(message(command.busy_label(), theme).id("github-stack-busy")
                    .debug_selector(|| "github-stack-busy".into()))
            });
        if stacks.is_empty() {
            list = list.child(message("つながった PR はありません", theme));
        }
        for stack in &stacks {
            let result = self.github.stack_results.get(&(key.clone(), stack.nodes[0].pr.number))
                .filter(|(old, _)| same_stack_members(old, stack));
            list = list.child(self.render_pr_stack(stack, repo, result, true, theme, cx));
        }
        let mut history: Vec<_> = self.github.stack_results.iter()
            .filter(|((repo, _), (old, _))| *repo == key && !stacks.iter().any(|stack| same_stack_members(old, stack)))
            .collect();
        history.sort_by_key(|((_, number), _)| *number);
        for (_, result) in history {
            list = list.child(self.render_pr_stack(&result.0, repo, Some(result), false, theme, cx));
        }
        list
    }

    fn render_pr_stack(
        &self, stack: &PrStack, repo: &Repository, result: Option<&(PrStack, Result<StackRunReport, String>)>, actionable: bool,
        theme: Theme, cx: &mut Context<Self>,
    ) -> Div {
        let key = RepoKey::from(repo);
        let number = stack.nodes[0].pr.number;
        let enabled = !self.github.stack_busy.contains_key(&key);
        let report = result.and_then(|(_, result)| result.as_ref().ok());
        let error = result.and_then(|(_, result)| match result {
            Ok(report) => report.cleanup_error.as_ref(),
            Err(error) => Some(error),
        });
        let card_id = if actionable { "github-stack" } else { "github-stack-history" };
        let mut card = div().id((card_id, number)).debug_selector(move || format!("{card_id}-{number}"))
            .flex().flex_col().gap(theme::SP_2)
            .px(theme::SP_3).py(theme::SP_2).rounded(theme::R_MD).border_1()
            .border_color(rgb(theme.line)).bg(rgb(theme.card))
            .child(div().text_size(theme::TEXT_SM).font_weight(FontWeight::SEMIBOLD).child(stack.root_base.clone()))
            .when_some(error, |card, error| {
                card.child(ui::error_banner_shell(theme).child(error.clone()))
            });
        for (index, node) in stack.nodes.iter().enumerate() {
            let status = report.and_then(|report| report.steps.get(index)).map(|step| &step.status);
            let pr = &node.pr;
            let number = pr.number;
            let counts = pr.check_counts();
            let conflict = actionable && (pr.has_conflict()
                || (matches!(status, Some(StackStepStatus::Conflict { .. }))
                    && result.is_some_and(|(old, _)| {
                        let previous = &old.nodes[index].pr;
                        previous.head_ref_oid == pr.head_ref_oid && previous.state == pr.state
                            && previous.base_ref_name == pr.base_ref_name
                            && previous.mergeable == pr.mergeable && previous.merge_state_status == pr.merge_state_status
                    })));
            let selector = format!("github-stack-pr-{number}");
            let title = div().id(("github-stack-pr", number)).debug_selector(move || selector.clone())
                .cursor_pointer().hover(|row| row.text_color(rgb(theme.accent)))
                .child(format!("{}. #{} {}", index + 1, number, pr.title))
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| root.show_github_detail(Query::Pull(number), cx)));
            let title = with_link_actions(title, pull_item(repo, pr), false, cx);
            let branches = div().id(("github-stack-branches", number))
                .child(format!("{} → {}", pr.head_ref_name, pr.base_ref_name))
                .when(!pr.head_ref_oid.is_empty(), |branches| {
                    branches.tooltip(theme::tooltip(format!("HEAD {}", pr.head_ref_oid)))
                });
            let meta = div().flex().flex_wrap().items_center().gap(theme::SP_2)
                .child(branches)
                .when(counts.total() > 0, |row| row.child(check_counts_badge(("github-stack-checks", number), counts, theme)
                    .debug_selector(move || format!("github-stack-checks-{number}"))))
                .children(review_badge(pr, theme))
                .when(pr.is_draft, |row| row.child(quiet_pill("ドラフト", theme)))
                .when(conflict, |row| row.child(div().id(("github-stack-conflict", number))
                    .debug_selector(move || format!("github-stack-conflict-{number}"))
                    .child(state_badge("競合", theme.danger, theme))));
            card = card.child(div().flex().flex_col().gap(theme::SP_1).pl(theme::SP_3 * node.depth.min(6) as f32)
                .text_size(theme::TEXT_SM).child(title)
                .child(meta.text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])))
                .when_some(status, |row, status| row.child(div().id(("github-stack-result", number))
                    .debug_selector(move || format!("github-stack-result-{number}"))
                    .text_size(theme::TEXT_XS).whitespace_normal()
                    .text_color(rgb(if matches!(status, StackStepStatus::Conflict { .. } | StackStepStatus::Failed(_)) {
                        theme.danger
                    } else { theme.fg[1] }))
                    .child(stack_status_text(status))
                    .when_some(match status {
                        StackStepStatus::Conflict { files, .. } => Some(files),
                        _ => None,
                    }, |result, files| result.children(files.iter().enumerate().map(|(index, file)| {
                        div().id(("github-stack-conflict-file", index)).child(file.clone())
                            .debug_selector(move || format!("github-stack-conflict-file-{number}-{index}"))
                    }))))));
        }
        if actionable {
            let selection_key = (key, number);
            let method = self.github.stack_methods.get(&selection_key).copied().unwrap_or(MergeMethod::Merge);
            let choices = ui::segment_control(("github-stack-methods", number), theme);
            card = card.child(choices.row(MERGE_METHODS.map(|(choice, label)| {
                let key = selection_key.clone();
                choices.item(label, label, method == choice, enabled)
                    .debug_selector(move || format!("github-stack-method-{number}-{choice:?}"))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.github.stack_methods.insert(key.clone(), choice);
                        cx.notify();
                    }))
            })));
            let operations = [
                ("github-stack-rebase", "順にリベース", StackCommand::Rebase),
                ("github-stack-merge", "順にマージ", StackCommand::Merge(method)),
            ];
            card = card.child(actions().children(operations.map(|(id, label, command)| {
                let repo = repo.clone();
                let stack = stack.clone();
                ui::compact_button((id, number), label, ButtonVariant::Secondary, false, enabled, theme)
                    .debug_selector(move || format!("{id}-{number}"))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if !root.github.stack_busy.contains_key(&RepoKey::from(&repo)) {
                            root.ask_github_stack(repo.clone(), stack.clone(), command);
                            cx.notify();
                        }
                    }))
            })));
        }
        div().child(card)
    }

    fn ask_github_merge(
        &mut self,
        repo: Repository,
        number: u64,
        method: MergeMethod,
        title: &str,
        base: &str,
        head: String,
    ) {
        let method_name = match method {
            MergeMethod::Merge => "マージ",
            MergeMethod::Squash => "スカッシュしてマージ",
            MergeMethod::Rebase => "リベースしてマージ",
        };
        let short_head: String = head.chars().take(7).collect();
        self.github.merge = Some((repo, number, method, head));
        self.pending_confirm = Some(PendingConfirm {
            command: "github.merge".into(),
            title: "PR をマージ".into(),
            detail: format!("PR #{number}「{title}」を {base} へ{method_name}\nHEAD {short_head}"),
            thread_keys: Vec::new(),
        });
    }

    pub(super) fn confirm_github_merge(&mut self) -> Result<(), String> {
        let (repo, number, method, head) = self
            .github
            .merge
            .take()
            .ok_or("マージする PR がありません")?;
        let cwd = repo.project.cwd.clone();
        let strip_ai = self.fill.prefs.strip_ai_coauthors;
        self.queue_remote(move || {
            hisyocode_core::pr_open::merge_number(&cwd, number, method, &head, strip_ai)?;
            Ok(Box::new(move |root| {
                root.github.invalidate_pulls(&RepoKey::from(&repo), Some(number));
                root.fill.note("マージしました");
                Ok(())
            }))
        })
    }

    fn ask_auto_merge(&mut self, repo: Repository, number: u64, title: &str, method: MergeMethod, label: &str) {
        self.github.auto_merge_confirm = Some((repo, number, method, self.selection_revision));
        self.pending_confirm = Some(PendingConfirm {
            command: AUTO_MERGE_CONFIRM.into(),
            title: "自動マージを設定".into(),
            detail: format!("PR #{number}「{title}」 · {label}\n条件がそろうとマージします。"),
            thread_keys: Vec::new(),
        });
    }

    pub(super) fn confirm_github_auto_merge(&mut self) -> Result<(), String> {
        let (repo, number, method, revision) = self.github.auto_merge_confirm.take()
            .ok_or("自動マージを設定する PR がありません")?;
        if self.selection_revision != revision || self.github.repo() != Some(&repo) {
            return Err("自動マージを設定する PR が変わりました".into());
        }
        self.change_auto_merge(repo, number, Some(method))
    }

    fn change_auto_merge(&mut self, repo: Repository, number: u64, method: Option<MergeMethod>) -> Result<(), String> {
        let key = (RepoKey::from(&repo), number);
        if self.github.auto_merge_busy.contains(&key) {
            return Ok(());
        }
        let job_key = key.clone();
        self.queue_remote(move || {
            let started = Instant::now();
            let result = github::change_auto_merge(&repo, number, method);
            hisyocode_core::dlog::kv("github.auto_merge", &[
                ("pr", &number.to_string()),
                ("action", if method.is_some() { "enable" } else { "disable" }),
                ("result", if result.is_ok() { "ok" } else { "failed" }),
                ("ms", &started.elapsed().as_millis().to_string()),
            ]);
            Ok(Box::new(move |root| {
                root.github.auto_merge_busy.remove(&job_key);
                result?;
                if let Some(method) = method {
                    let label = MERGE_METHODS.iter().find(|(value, _)| *value == method).unwrap().1;
                    root.github.track_auto_merge(job_key.clone(), label.into());
                    root.fill.note("自動マージを設定しました");
                } else {
                    root.github.auto_merge_tracked.remove(&job_key);
                    root.fill.note("自動マージを解除しました");
                }
                root.github.invalidate_pulls(&job_key.0, Some(number));
                root.github.refresh_now = true;
                Ok(())
            }))
        })?;
        self.github.auto_merge_busy.insert(key);
        Ok(())
    }

    fn render_auto_merge(
        &self, repo: &Repository, detail: &github::PullDetail, theme: Theme, cx: &mut Context<Self>,
    ) -> Option<Div> {
        let pull = &detail.pull;
        let number = pull.number;
        if repo.host != GitHost::GitHub {
            return None;
        }
        let key = (RepoKey::from(repo), number);
        let enable = !self.github.auto_merge_busy.contains(&key);
        let section = div().flex().flex_col().gap(theme::SP_2).child(ui::section_heading("自動マージ", theme));
        if let Some(status) = self.github.auto_merge_status(&key, detail) {
            let label = match status.state {
                AutoMergeState::Waiting => "待機中",
                AutoMergeState::Merged => "マージ完了",
                AutoMergeState::Closed => "クローズ",
            };
            let repo = repo.clone();
            return Some(section.child(message(&format!("{} · {label}", status.method_label), theme))
                .children(status.conditions.iter().map(|condition| {
                    div().flex().items_center().gap(theme::SP_2)
                        .child(theme::dot(theme.fg[2])).child(message(condition, theme))
                }))
                .when(status.state != AutoMergeState::Waiting, |section| {
                    section.child(message(auto_merge_result_label(status.state), theme))
                })
                .when(status.state == AutoMergeState::Waiting && pull.state == "OPEN", |section| {
                    section.child(actions().child(ui::compact_button("github-auto-merge-disable", "自動マージを解除",
                        ButtonVariant::Secondary, false, enable, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.change_auto_merge(repo.clone(), number, None).err();
                            cx.notify();
                        }))))
                }));
        }
        if pull.state != "OPEN" {
            return None;
        }
        let method = self.github.auto_merge_method.unwrap_or(MergeMethod::Merge);
        let label = MERGE_METHODS.iter().find(|(value, _)| *value == method).unwrap().1;
        let selector = ui::segment_control("github-auto-merge-method", theme);
        let repo = repo.clone();
        let title = pull.title.clone();
        let choices = selector.row(MERGE_METHODS.map(|(choice, label)| {
            selector.item(label, label, method == choice, enable)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.github.auto_merge_method = Some(choice);
                    cx.notify();
                }))
        }));
        let setup = ui::compact_button("github-auto-merge-enable", "自動マージを設定",
            ButtonVariant::Secondary, false, enable, theme)
            .debug_selector(|| "github-auto-merge-enable".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.ask_auto_merge(repo.clone(), number, &title, method, label);
                cx.notify();
            }));
        Some(section.child(actions().child(choices).child(setup)))
    }

    pub(super) fn render_github_pr_status(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let pr = self.github.branch_pr()?;
        if self.thread_links().iter().any(|link| link.url == pr.url) {
            return None;
        }
        let repo = self.github.repo()?;
        let number = pr.number;
        let item = pull_item(repo, pr);
        let (symbol, color, _) = check_style(pr.checks_state(), theme);
        let summary = check_counts_summary(pr.check_counts());
        let mut tooltip = if summary.is_empty() {
            format!("PR #{number}")
        } else {
            summary
        };
        if pr.auto_merge_waiting() {
            tooltip.push_str(" · 自動マージ設定中");
        }
        let title = if pr.auto_merge_waiting() {
            format!("PR #{number} · 自動マージ設定中")
        } else {
            format!("PR #{number}")
        };
        let chip = toolbar_button(
            "github-thread-pr",
            &title,
            &tooltip,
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
            if let Some(reason) = self.folder_unavailable() {
                return ui::empty_message(Some(reason.into()), theme).into_any_element();
            }
            let status = match &state.repository.error {
                Some(error) if error == github::UNSUPPORTED_ORIGIN => Some(github::UNSUPPORTED_ORIGIN),
                Some(_) => Some("リポジトリを確認できませんでした"),
                _ if state.discovery.busy => Some("リポジトリを確認中"),
                _ => None,
            };
            let message = ui::empty_message(status.map(Into::into), theme);
            return match &state.repository.error {
                Some(error) if error != github::UNSUPPORTED_ORIGIN => message
                    .id("github-repository-error")
                    .tooltip(theme::tooltip(error.clone()))
                    .into_any_element(),
                _ => message.into_any_element(),
            };
        };
        let mut panel = div()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .text_size(crate::theme::TEXT_SM);
        let detail = state.visible_detail(tab);
        let list = state.list_query(tab);
        let job = state
            .job_log
            .as_ref()
            .filter(|_| matches!(detail, Some(Query::Run(_))));
        let pull_tab = match detail {
            Some(Query::Pull(number)) => Some((*number, true)),
            Some(Query::PullDiff(number)) => Some((*number, false)),
            _ => None,
        };
        let log_query = job.map(|job| Query::JobLog(job.id));
        let key = log_query.as_ref().or(detail).unwrap_or(&list);
        let busy = state.cached(key).is_some_and(|cache| cache.refresh.busy)
            || (state.repository.unread() && state.discovery.busy);
        panel = panel.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::SP_1)
                .px(theme::SP_3)
                .py(theme::SP_1_5)
                .flex_shrink_0()
                .border_b_1()
                .border_color(rgb(theme.line))
                .when(detail.is_some(), |bar| {
                    bar.child(
                        ui::icon_button(
                            "github-back",
                            Icon::ArrowLeft,
                            "一覧に戻る",
                            ButtonVariant::Ghost,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                root.clear_github_compose();
                                if root.github.job_log.take().is_none() {
                                    root.github.detail = None;
                                }
                                cx.notify();
                            },
                        )),
                    )
                })
                .when_some(pull_tab, |bar, (number, selected_overview)| {
                    let files_label = match state.cached(&Query::Pull(number)).and_then(|cache| cache.data.as_ref()) {
                        Some(Data::Pull(detail)) => format!("変更内容 +{} −{}", detail.pull.additions, detail.pull.deletions),
                        _ => "変更内容".to_owned(),
                    };
                    let tabs = ui::segment_control("github-pr-tabs", theme);
                    bar.child(tabs.row([
                        tabs.item("github-pr-tab-overview", "概要", selected_overview, true).debug_selector(|| "github-pr-tab-overview".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.show_github_detail(Query::Pull(number), cx);
                            })),
                        tabs.item("github-pr-tab-files", files_label, !selected_overview, true).debug_selector(|| "github-pr-tab-files".into())
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.show_pull_diff(number, None, cx);
                            })),
                    ]))
                })
                .child(
                    single_line(
                        repo.slug
                            .rsplit('/')
                            .next()
                            .unwrap_or(&repo.slug)
                            .to_owned(),
                    )
                    .flex_1()
                    .text_size(theme::TEXT_SM)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.fg[0]))
                    .id("github-repo-slug")
                    .tooltip(theme::tooltip(repo.slug.clone())),
                )
                .when(detail.is_none(), |bar| {
                    let count = cached_item_count(state.cached(&list));
                    bar.when(count > 0, |bar| {
                        bar.child(
                            div()
                                .text_size(theme::TEXT_MICRO)
                                .font_family(theme::font_mono())
                                .text_color(rgb(theme.fg[2]))
                                .child(format!("{count} 件")),
                        )
                    })
                })
                .when(pull_tab.is_some_and(|(number, _)| {
                    repo.host == GitHost::GitHub
                        && state.cached(&Query::Pull(number)).and_then(|cached| cached.data.as_ref()).is_some_and(|data| {
                            matches!(data, Data::Pull(detail) if detail.pull.state.eq_ignore_ascii_case("OPEN") || detail.pull.state.is_empty())
                        })
                }), |bar| {
                    let (number, _) = pull_tab.expect("pull tab was checked");
                    let Some(Cached { data: Some(Data::Pull(pull)), .. }) = state.cached(&Query::Pull(number)) else {
                        return bar;
                    };
                    let cwd = repo.project.cwd.clone();
                    let approve = icon_label_button(
                        "github-pr-approve",
                        "承認",
                        Icon::Check,
                        ButtonVariant::Secondary,
                        None,
                        theme,
                    )
                    .debug_selector(|| "github-pr-approve".into())
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        let cwd = cwd.clone();
                        root.run_github(
                            move || hisyocode_core::pr_open::review_number(&cwd, number, ReviewAction::Approve, ""),
                            |root, _| {
                                root.fill.note("承認しました");
                                root.github.refresh_now = true;
                            },
                            cx,
                        );
                    }));
                    let merge_open = state.merge_menu;
                    let merge_repo = repo.clone();
                    let head_ref_oid = pull.pull.head_ref_oid.clone();
                    let title = pull.pull.title.clone();
                    let base = pull.pull.base_ref_name.clone();
                    let menu = icon_label_button(
                        "github-pr-merge",
                        "マージ",
                        Icon::GitMerge,
                        ButtonVariant::Primary,
                        None,
                        theme,
                    )
                        .child(ui::icon(Icon::ChevronDown, px(14.), theme.fg[1]))
                        .debug_selector(|| "github-pr-merge".into())
                        .relative()
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.github.merge_menu = !root.github.merge_menu;
                            cx.notify();
                        }));
                    let methods = [
                        (MergeMethod::Merge, "マージ"),
                        (MergeMethod::Squash, "スカッシュしてマージ"),
                        (MergeMethod::Rebase, "リベースしてマージ"),
                    ];
                    let menu = menu.when(merge_open, |menu| menu.child(ui::trigger_popover(
                        gpui::Corner::TopRight,
                        ui::popover_surface(theme).id("github-pr-merge-menu")
                            .w(theme::MENU_W_MIN).p(theme::SP_1).flex().flex_col()
                            .children(methods.into_iter().map(|(method, label)| {
                                let repo = merge_repo.clone();
                                let head = head_ref_oid.clone();
                                let title = title.clone();
                                let base = base.clone();
                                ui::menu_row(gpui::SharedString::from(format!("github-pr-merge-method-{label}")), None, label, false, true, theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        cx.stop_propagation();
                                        root.github.merge_menu = false;
                                        if head.is_empty() {
                                            root.last_error = Some("PR の HEAD を確認できません".into());
                                        } else {
                                            root.ask_github_merge(repo.clone(), number, method, &title, &base, head.clone());
                                        }
                                        cx.notify();
                                    }))
                            })),
                        None,
                    )));
                    bar.child(approve).child(menu)
                })
                .child(
                    icon_label_button(
                        "github-refresh",
                        if busy { "更新中" } else { "更新" },
                        Icon::RefreshCw,
                        ButtonVariant::Ghost,
                        None,
                        theme,
                    )
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.github.refresh_now = true;
                        cx.notify();
                    })),
                ),
        );
        if let Some(error) = &state.repository.error {
            panel = panel.child(div().p(theme::SP_3).flex_shrink_0().child(ui::error_banner_shell(theme)
                .id("github-repository-error").debug_selector(|| "github-repository-error".into())
                .tooltip(theme::tooltip(error.clone()))
                .child("リポジトリを確認できませんでした")));
        }
        if tab == PanelTab::Actions && repo.host != GitHost::GitHub {
            return panel.child(message(github::GITHUB_ACTIONS_ONLY, theme)).into_any_element();
        }
        if tab == PanelTab::Projects && repo.host != GitHost::GitHub {
            return panel.child(message("Projects は GitHub でしか使えません", theme)).into_any_element();
        }
        if detail.is_none() {
            match tab {
                PanelTab::Issue => panel = panel.child(self.render_issue_filters(theme, cx)),
                PanelTab::Pull if repo.host == GitHost::GitHub => {
                    panel = panel.child(self.render_pull_filters(theme, cx));
                    if repo.branch.is_some() && state.pull_filter != PullFilter::Stack {
                        panel = panel.child(self.render_pr_form(theme, cx));
                    }
                }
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
        let mut scroll = panel_scroll(scroll_id).pt(theme::SP_3).pb(theme::SP_4)
            .when_some(job, |scroll, job| scroll.track_scroll(&job.scroll));
        let login = cached
            .and_then(|cached| cached.error.as_deref())
            .filter(|error| *error == github::NEED_LOGIN)
            .and_then(|_| host_service(repo));
        if let Some(service) = login {
            scroll = scroll.child(self.render_service_connect(&service, theme, cx));
        } else if let Some(error) = cached.and_then(|cached| cached.error.as_deref()) {
            scroll = scroll.child(
                ui::error_banner_shell(theme)
                    .id("github-error")
                    .tooltip(theme::tooltip(error.to_owned()))
                    .child(div().flex_1().min_w_0().child(format!("{} を読み込めません。接続を確認してください",
                        hisyocode_core::githost::host_label(&repo.host)))),
            );
        }
        if let Some(data) = cached.and_then(|cached| cached.data.as_ref()) {
            let data = self.render_github_data(key, data, repo, theme, cx).flex_shrink_0();
            scroll = scroll.child(if detail.is_some() && job.is_none() {
                div().w_full().flex().justify_center().child(data).into_any_element()
            } else {
                data.into_any_element()
            });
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
        let controls = if let (Some(repo), Some((id, workflow))) = (self.github.repo(), job.failed_run.as_ref()) {
            controls.child(self.render_job_fix_actions(repo, *id, workflow, job.id, &job.name, theme, cx))
        } else {
            controls
        };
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
                bar = bar.child(ui::compact_button(id, label, ButtonVariant::Ghost, false, true, theme).on_click(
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

    fn render_pull_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let filters = ui::segment_control("github-pull-filters", theme);
        div().px(theme::SP_3).py(theme::SP_2).flex_shrink_0().child(filters.row(
            PULL_FILTERS.map(|(filter, label)| {
                filters.item(label, label, self.github.pull_filter == filter, true)
                    .debug_selector(move || format!("github-pull-filter-{filter:?}"))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.github.pull_filter = filter;
                        cx.notify();
                    }))
            }),
        ).max_w_full())
    }

    fn render_issue_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let selected = self.github.issue_filter;
        let focused = self.focus == Focus::IssueSearch;
        let filters = ui::segment_control("github-issue-filters", theme);
        div()
            .flex()
            .flex_wrap()
            .items_center()
            .justify_between()
            .gap(theme::SP_2)
            .px(theme::SP_3)
            .py(theme::SP_2)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                filters
                    .row(
                        [
                            (IssueFilter::Open, "オープン"),
                            (IssueFilter::Closed, "クローズ"),
                            (IssueFilter::Assigned, "自分に割り当て"),
                        ]
                        .map(|(filter, label)| {
                            filters
                                .item(label, label, selected == filter, true)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.github.issue_filter = filter;
                                    root.submit_issue_search();
                                    cx.notify();
                                }))
                        }),
                    )
                    .max_w_full(),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_1_5)
                    .flex_1()
                    .min_w(px(200.))
                    .max_w(px(420.))
                    .child(
                        ui::input_shell("github-issue-search-field", focused, false, theme)
                            .flex()
                            .items_center()
                            .flex_1()
                            .min_w_0()
                            .h(theme::CONTROL_H)
                            .px(theme::SP_2)
                            .gap(theme::SP_1_5)
                            .child(ui::icon(
                                Icon::Search,
                                theme::SP_2 + theme::SP_1_5,
                                theme.fg[1],
                            ))
                            .child(
                                input_field(
                                    &self.text_input,
                                    InputField::IssueSearch,
                                    &self.github.search,
                                    "Issue を検索",
                                    cx,
                                )
                                .flex_1()
                                .min_w_0(),
                            )
                            .when(!self.github.search.is_empty(), |field| {
                                field.child(
                                    crate::ui::icon_close_button(
                                        "github-issue-search-clear",
                                        "検索をクリア",
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, window, cx| {
                                            root.github.search.clear();
                                            root.github.submitted_search.clear();
                                            root.focus = Focus::IssueSearch;
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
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
                        ui::compact_button(
                            "github-issue-search",
                            "検索",
                            ButtonVariant::Secondary,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                root.submit_issue_search();
                                cx.notify();
                            },
                        )),
                    ),
            )
    }

    fn render_run_filters(&self, theme: Theme, cx: &mut Context<Self>) -> Div {
        let filters = ui::segment_control("github-run-filters", theme);
        div()
            .px(theme::SP_3)
            .py(theme::SP_2)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                filters
                    .row([(false, "すべてのブランチ"), (true, "現在のブランチ")].map(
                        |(current, label)| {
                            filters
                                .item(label, label, self.github.runs_on_branch == current, true)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.github.runs_on_branch = current;
                                    cx.notify();
                                }))
                        },
                    ))
                    .max_w_full(),
            )
    }

    fn render_github_data(
        &self,
        query: &Query,
        data: &Data,
        repo: &Repository,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Div {
        let thread_links = self.thread_links();
        let can_link = self.list.selected_session().is_some();
        match data {
            Data::Issues(issues) => list_surface(
                issues
                    .iter()
                    .enumerate()
                    .map(|(index, issue)| {
                        issue_row(repo, issue, index, self.sidebar.now_ms, theme, cx)
                    })
                    .collect(),
                theme,
            ),
            Data::Pulls(pulls) if *query == Query::Pulls(PullFilter::Stack) => {
                self.render_pr_stacks(pulls, repo, theme, cx)
            }
            Data::Pulls(pulls) => {
                let pinned = self.github.pinned_pull(repo, pulls);
                let mut rows = Vec::new();
                if let Some(pr) = pinned {
                    rows.push(pull_row(repo, pr, true, 0, self.sidebar.now_ms, theme, cx));
                }
                for (index, pr) in pulls
                    .iter()
                    .filter(|pr| pinned.is_none_or(|current| current.number != pr.number))
                    .enumerate()
                {
                    rows.push(pull_row(
                        repo,
                        pr,
                        false,
                        index + usize::from(pinned.is_some()),
                        self.sidebar.now_ms,
                        theme,
                        cx,
                    ));
                }
                list_surface(rows, theme)
            }
            Data::Runs(runs) => list_surface(
                runs.iter()
                    .enumerate()
                    .map(|(index, run)| {
                        run_row(repo, run, self, index, self.sidebar.now_ms, theme, cx)
                    })
                    .collect(),
                theme,
            ),
            Data::Issue(issue) => {
                let target = repo.clone();
                let draft = format!("# {}\n\n{}", issue.title, issue.body);
                let worktree_repo = target.clone();
                let worktree_draft = draft.clone();
                let url = issue_url(repo, issue.number, &issue.url);
                let issue_item = LinkItem::github("Issue", issue.number, &issue.title, url);
                let number = issue.number;
                let closed = issue.state.eq_ignore_ascii_case("CLOSED");
                let is_github = repo.host == GitHost::GitHub;
                let state_label = if closed {
                    "クローズ"
                } else {
                    "オープン"
                };
                let updated = relative_time_label(&issue.updated_at, self.sidebar.now_ms);
                let description = body(&issue.body, theme, "github-issue-body");
                div()
                    .w_full()
                    .max_w(theme::CHAT_W)
                    .flex()
                    .flex_col()
                    .gap(theme::SP_4)
                    .pt(theme::SP_1)
                    .pb(theme::SP_4)
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(theme::SP_2)
                            .child(state_badge(
                                state_label,
                                if state_label == "クローズ" {
                                    theme.done
                                } else {
                                    theme.success
                                },
                                theme,
                            ))
                            .child(
                                div()
                                    .font_family(theme::font_mono())
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[2]))
                                    .child(format!("#{}", issue.number)),
                            )
                            .when_some(issue.author.as_ref(), |row, author| {
                                row.child(
                                    div()
                                        .flex().items_center().gap(theme::SP_1_5)
                                        .child(avatar(&author.login, px(20.), self.github.avatars.get(&format!("{}/{}", repo.slug.split_once('/').map_or("", |(host, _)| host), author.login)), theme))
                                        .text_size(theme::TEXT_XS)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(author.login.clone()),
                                )
                            })
                            .when_some(updated.clone(), |row, (label, tip)| {
                                row.child(
                                    div()
                                        .id(("github-issue-detail-time", issue.number))
                                        .text_size(theme::TEXT_MICRO)
                                        .font_family(theme::font_mono())
                                        .text_color(rgb(theme.fg[2]))
                                        .tooltip(theme::tooltip(tip))
                                        .child(label),
                                )
                            }),
                    )
                    .child(detail_link_heading(
                        ("github-issue-detail", issue.number),
                        format!("github-issue-detail-{}", issue.number),
                        issue.title.clone(),
                        issue_item.clone(),
                        theme,
                        cx,
                    ))
                    .when(!issue.labels.is_empty(), |panel| {
                        panel.child(
                            div().flex().flex_wrap().gap(theme::SP_2).children(
                                issue
                                    .labels
                                    .iter()
                                    .map(|label| quiet_pill(&label.name, theme)),
                            ),
                        )
                    })
                    .when(!issue.assignees.is_empty(), |panel| {
                        panel.child(
                            div().flex().flex_wrap().items_center().gap(theme::SP_2)
                                .child(div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("担当"))
                                .children(issue.assignees.iter().map(|user| quiet_pill(&user.login, theme))),
                        )
                    })
                    .child(
                        actions()
                            .when(is_github, |bar| {
                                bar.child(
                                    ui::compact_button("github-issue-comment", "コメント", ButtonVariant::Secondary, false, true, theme)
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.begin_compose(Compose::IssueComment(number), window, cx);
                                        })),
                                )
                                .child(
                                    ui::compact_button("github-issue-labels", "ラベル", ButtonVariant::Secondary, false, true, theme)
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.begin_compose(Compose::IssueLabels(number), window, cx);
                                        })),
                                )
                                .child(
                                    ui::compact_button("github-issue-assign", "担当", ButtonVariant::Secondary, false, true, theme)
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.begin_compose(Compose::IssueAssignees(number), window, cx);
                                        })),
                                )
                                .child(
                                    ui::compact_button(
                                        "github-issue-state",
                                        if closed { "開き直す" } else { "閉じる" },
                                        ButtonVariant::Secondary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.set_issue_state(number, !closed, cx);
                                    })),
                                )
                            })
                            .child(
                                icon_label_button(
                                    "github-issue-thread",
                                    "この Issue で新規スレッド",
                                    Icon::MessageSquare,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    move |root, _: &ClickEvent, _, cx| {
                                        root.last_error =
                                            root.github_draft(&target.project, draft.clone()).err();
                                        cx.notify();
                                    },
                                )),
                            )
                            .child({
                                let worktree = worktree_repo.clone();
                                let draft = worktree_draft.clone();
                                icon_label_button(
                                    "github-issue-worktree",
                                    "worktree で新規スレッド",
                                    Icon::GitBranch,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let (project, repo) = (worktree.project.clone(), worktree.clone());
                                    root.start_worktree_thread(project, move || github::worktree_start(&repo, &github::WorktreeSource::Issue { number }), draft.clone(), cx);
                                }))
                            })
                            .child({
                                let link = issue_link(issue, issue_url(repo, issue.number, &issue.url));
                                let linked = thread_links.iter().any(|item| item.url == link.url);
                                ui::compact_button(
                                    "github-issue-link",
                                    if linked { "スレッドから外す" } else { "スレッドにつなぐ" },
                                    ButtonVariant::Secondary,
                                    false,
                                    can_link,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.toggle_thread_link(link.clone(), cx);
                                }))
                            })
                            .child(browser(issue_item, theme, cx)),
                    )
                    .children(self.render_compose(theme, cx))
                    .when_some(description, |panel, content| {
                        panel.child(content).child(div().h(px(1.)).bg(rgb(theme.line)))
                    })
                    .child(comments_with_avatars(
                        "コメント",
                        &issue.comments.iter().collect::<Vec<_>>(),
                        self.sidebar.now_ms,
                        theme,
                        is_github.then_some(&mut *cx),
                        repo.slug.split_once('/').map_or("", |(host, _)| host),
                        &self.github.avatars,
                    ))
            }
            Data::Pull(detail) => {
                let pr = &detail.pull;
                let pr_item = pull_item(repo, pr);
                let fix_key = (RepoKey::from(repo), pr.number);
                let is_github = repo.host == GitHost::GitHub;
                let reference = pull_reference(repo, pr.number);
                let kind = if repo.host == GitHost::GitLab { "MR" } else { "PR" };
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
                let worktree_repo = target.clone();
                let worktree_draft = draft.clone();
                let checkout = repo.clone();
                let branch = pr.head_ref_name.clone();
                let number = pr.number;
                let fork = pr.is_cross_repository;
                let updated = relative_time_label(&pr.updated_at, self.sidebar.now_ms);
                let description = body(&detail.body, theme, "github-pr-body");
                let mut all_comments = detail
                    .comments
                    .iter()
                    .chain(detail.reviews.iter())
                    .chain(inline.into_iter().flatten())
                    .collect::<Vec<_>>();
                all_comments.sort_by_key(|comment| comment.created_at.as_deref());
                div()
                    .w_full().max_w(theme::CHAT_W + px(260.)).flex().flex_row().flex_wrap().items_start().gap(theme::SP_6).pt(theme::SP_1).pb(theme::SP_4)
                    .child(div().flex_1().flex_basis(px(420.)).min_w_0().flex().flex_col().gap(theme::SP_4)
                    .child(div().flex().flex_wrap().items_center().gap(theme::SP_2)
                    .child(pull_state_badge(pr, theme))
                        .when_some(review_badge(pr, theme), |row, badge| row.child(badge))
                        .child(div().font_family(theme::font_mono()).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child(format!("#{}", pr.number))))
                    .child(detail_link_heading(
                        ("github-pr-detail", pr.number),
                        format!("github-pr-detail-{}", pr.number),
                        pr.title.clone(),
                        pr_item.clone(),
                        theme,
                        cx,
                    ))
                    .child(div().flex().flex_wrap().items_center().gap(theme::SP_1_5).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                        .when_some(pr.author.as_ref(), |row, author| row.child(div().flex().items_center().gap(theme::SP_1_5)
                            .child(avatar(&author.login, px(20.), self.github.avatars.get(&format!("{}/{}", repo.slug.split_once('/').map_or("", |(host, _)| host), author.login)), theme))
                            .child(div().font_weight(FontWeight::MEDIUM).text_color(rgb(theme.fg[0])).child(author.login.clone()))))
                        .when_some(updated, |row, (label, tip)| row.child(div().id(("github-pr-detail-time", pr.number)).font_family(theme::font_mono()).text_color(rgb(theme.fg[2])).tooltip(theme::tooltip(tip)).child(label)))
                        .when(!pr.head_ref_name.is_empty() || !pr.base_ref_name.is_empty(), |row| row.child(div().text_color(rgb(theme.fg[2])).child("·")))
                        .when(!pr.head_ref_name.is_empty(), |row| row.child(div().font_family(theme::font_mono()).child(pr.head_ref_name.clone())))
                        .when(!pr.head_ref_name.is_empty() && !pr.base_ref_name.is_empty(), |row| row.child(ui::icon(Icon::ArrowRight, px(14.), theme.fg[2])))
                        .when(!pr.base_ref_name.is_empty(), |row| row.child(div().font_family(theme::font_mono()).child(pr.base_ref_name.clone())))
                        .when(pr.changed_files > 0, |row| row.child(div().text_color(rgb(theme.fg[2])).child("·")).child(div().child(format!("変更 {} ファイル", pr.changed_files))))
                        .when(pr.additions > 0 || pr.deletions > 0, |row| row.child(div().text_color(rgb(theme.fg[2])).child("·")).child(div().flex().items_center().gap(theme::SP_2).font_family(theme::font_mono())
                            .child(div().text_color(rgb(theme.success)).child(format!("+{}", pr.additions)))
                            .child(div().text_color(rgb(theme.danger)).child(format!("−{}", pr.deletions))))))
                    .child(
                        actions()
                            .when(is_github, |bar| bar.child(
                                icon_label_button(
                                    "github-pr-branch",
                                    "このブランチに切り替え",
                                    Icon::GitBranch,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let repo = checkout.clone();
                                    let branch = branch.clone();
                                    root.last_error = root.queue_branch_switch(
                                        &checkout.project, &checkout.project.cwd,
                                        move || github::switch_pull(&repo, number, &branch, fork),
                                    ).err();
                                    cx.notify();
                                })),
                            ))
                            .child(
                                icon_label_button(
                                    "github-pr-review",
                                    "レビューをスレッドに",
                                    Icon::MessageSquare,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(
                                    move |root, _: &ClickEvent, _, cx| {
                                        root.last_error =
                                            root.github_draft(&target.project, draft.clone()).err();
                                        cx.notify();
                                    },
                                )),
                            )
                            .child({
                                let (title, body) = (pr.title.clone(), detail.body.clone());
                                let guiding = self.github.review.guiding();
                                ui::compact_button(
                                    "github-pr-guide",
                                    if guiding { "作成中" } else { "読む順番" },
                                    ButtonVariant::Secondary,
                                    false,
                                    !guiding,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.generate_guide(number, title.clone(), body.clone(), cx);
                                }))
                            })
                            .child({
                                let project = repo.project.clone();
                                let draft = pull_thread_draft(repo, detail);
                                icon_label_button(
                                    "github-pr-thread",
                                    "この PR で新規スレッド",
                                    Icon::MessageSquare,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .debug_selector(|| "github-pr-thread".into())
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.start_pull_thread(project.clone(), draft.clone(), cx);
                                }))
                            })
                            .when(!(worktree_repo.host == GitHost::Bitbucket && fork), |row| row.child({
                                let worktree = worktree_repo.clone();
                                let draft = worktree_draft.clone();
                                let branch = pr.head_ref_name.clone();
                                icon_label_button(
                                    "github-pr-worktree",
                                    "worktree で新規スレッド",
                                    Icon::GitBranch,
                                    ButtonVariant::Secondary,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    let source = github::WorktreeSource::Pull { number, branch: branch.clone(), fork };
                                    let (project, repo) = (worktree.project.clone(), worktree.clone());
                                    root.start_worktree_thread(project, move || github::worktree_start(&repo, &source), draft.clone(), cx);
                                }))
                            }))
                            .when(is_github, |bar| {
                                bar.children([
                                    ("github-pr-reviewers", "レビュアー", Compose::PullReviewers(number)),
                                    ("github-pr-labels", "ラベル", Compose::PullLabels(number)),
                                ].map(|(id, label, compose)| {
                                    ui::compact_button(id, label, ButtonVariant::Secondary, false, true, theme)
                                        .debug_selector(move || id.into())
                                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                            root.begin_compose(compose.clone(), window, cx);
                                        }))
                                }))
                            })
                            .child({
                                let link = pull_link(pr);
                                let linked = thread_links.iter().any(|item| item.url == link.url);
                                ui::compact_button(
                                    "github-pr-link",
                                    if linked { "スレッドから外す" } else { "スレッドにつなぐ" },
                                    ButtonVariant::Secondary,
                                    false,
                                    can_link,
                                    theme,
                                )
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.toggle_thread_link(link.clone(), cx);
                                }))
                            })
                            .child(browser(pr_item, theme, cx)),
                    )
                    .children(self.render_compose(theme, cx))
                    .children(self.render_pull_fix_actions(fix_key.clone(), detail, theme, cx))
                    .children(self.render_auto_merge(repo, detail, theme, cx))
                    .children(self.render_guide(number, theme, cx))
                    .when_some(description, |panel, content| {
                        panel.child(content).child(div().h(px(1.)).bg(rgb(theme.line)))
                    })
                    .child(render_activity(detail, repo, &self.github.avatars, self.sidebar.now_ms, theme, self.github.reaction_menu.as_deref(), self.github.fix_selection.get(&fix_key), cx))
                    .when_some(detail.inline.as_ref(), |panel, result| match result {
                        Ok(_) => panel,
                        Err(error) => {
                            panel.child(message(error, theme).text_color(rgb(theme.danger)))
                        }
                    }))
                    .child(render_pull_side(detail, repo.slug.split_once('/').map_or("", |(host, _)| host), &self.github.avatars, fix_key.clone(), self.github.fix_selection.get(&fix_key), theme, cx))
            }
            Data::PullDiff(files) => {
                let number = match self.github.detail {
                    Some(Query::PullDiff(number)) => number,
                    _ => 0,
                };
                self.render_pull_diff(number, files, repo, theme, cx)
            }
            Data::Projects(_) | Data::Project(_) => self.render_projects(data, repo, theme, cx),
            Data::Run(detail, log) => {
                let run = &detail.run;
                let run_item = LinkItem::github_run(&run.workflow_name, run_url(repo, run));
                let target = repo.clone();
                let name = run.workflow_name.clone();
                let id = run.database_id;
                let updated = relative_time_label(&run.created_at, self.sidebar.now_ms);
                div()
                    .w_full()
                    .max_w(theme::CHAT_W)
                    .flex()
                    .flex_col()
                    .gap(theme::SP_4)
                    .pt(theme::SP_1)
                    .pb(theme::SP_4)
                    .child(detail_link_heading(
                        ("github-run-detail", id),
                        format!("github-run-detail-{id}"),
                        run.workflow_name.clone(),
                        run_item.clone(),
                        theme,
                        cx,
                    ))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap(theme::SP_2)
                            .when(!run.head_branch.is_empty(), |row| {
                                row.child(branch_chip(&run.head_branch, theme))
                            })
                            .child(
                                div()
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[1]))
                                    .child(run.event.clone()),
                            )
                            .when_some(updated, |row, (label, tip)| {
                                row.child(
                                    div()
                                        .id(("github-run-detail-time", id))
                                        .text_size(theme::TEXT_MICRO)
                                        .font_family(theme::font_mono())
                                        .text_color(rgb(theme.fg[2]))
                                        .tooltip(theme::tooltip(tip))
                                        .child(label),
                                )
                            }),
                    )
                    .child(run_summary(run, self, theme))
                    .child(
                        actions()
                            .when(run.failed(), |a| {
                                a.child(
                                    icon_label_button(
                                        "github-rerun",
                                        "再実行",
                                        Icon::RefreshCw,
                                        ButtonVariant::Secondary,
                                        None,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        move |root, _: &ClickEvent, _, cx| {
                                            root.ask_github_rerun(target.clone(), id, &name);
                                            cx.notify();
                                        },
                                    )),
                                )
                            })
                            .child(browser(run_item, theme, cx)),
                    )
                    .when(!detail.jobs.is_empty(), |panel| {
                        panel.child(ui::section_heading("ジョブ", theme))
                    })
                    .children(detail.jobs.iter().map(|job| {
                        let id = job.database_id;
                        let name = job.name.clone();
                        let (label, state) = run_state(&job.status, &job.conclusion);
                        let (glyph, color, _) = check_style(state, theme);
                        let failed_run = (state == CheckState::Failed).then(|| (run.database_id, run.workflow_name.clone()));
                        let log_run = failed_run.clone();
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::SP_2)
                            .p(theme::SP_3)
                            .rounded(theme::R_MD)
                            .border_1()
                            .border_color(rgb(theme.line))
                            .bg(rgb(theme.card))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(theme::SP_2)
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(theme::SP_2)
                                            .min_w_0()
                                            .child(check_glyph(glyph, color))
                                            .child(
                                                div()
                                                    .text_size(theme::TEXT_SM)
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(rgb(theme.fg[0]))
                                                    .min_w_0()
                                                    .child(job.name.clone()),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(theme::TEXT_MICRO)
                                            .text_color(rgb(color))
                                            .flex_shrink_0()
                                            .child(label),
                                    )
                                    .child(ui::compact_button(
                                        ("github-job", id), "ログ", ButtonVariant::Ghost, false, true, theme,
                                    ).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.show_job_log(id, name.clone(), log_run.clone(), cx);
                                    }))),
                            )
                            .when_some(failed_run, |row, (run_id, workflow)| {
                                row.child(self.render_job_fix_actions(repo, run_id, &workflow, id, &job.name, theme, cx))
                            })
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
                        p.when_some(log.as_ref().ok().filter(|log| !log.is_empty()), |p, log| {
                            p.child(
                                div().child(ui::section_heading(
                                    "失敗したステップのログ末尾",
                                    theme,
                                )),
                            )
                            .child(
                                div()
                                    .rounded(theme::R_MD)
                                    .border_1()
                                    .border_color(rgb(theme.line))
                                    .bg(rgb(theme.log))
                                    .p(theme::SP_3)
                                    .font_family(theme::font_mono())
                                    .text_size(theme::TEXT_XS)
                                    .whitespace_normal()
                                    .child(log.clone()),
                            )
                        })
                        .when_some(log.as_ref().err(), |p, error| {
                            p.child(message(error, theme).text_color(rgb(theme.danger)))
                        })
                    })
            }
            Data::JobLog(lines) => {
                let page = self.github.job_log.as_ref().map_or(0, |job| job.page);
                if lines.is_empty() {
                    message("", theme)
                } else {
                    let text = lines[job_log_range(page, lines.len())].join("\n");
                    session_list::stacked_text(&text, theme, None)
                        .font_family(crate::theme::font_mono())
                }
            }
        }
    }
}

fn link_state(state: &str) -> hisyocode_core::prlink::PrState {
    use hisyocode_core::prlink::PrState;
    match state.to_ascii_lowercase().as_str() {
        "merged" => PrState::Merged,
        "closed" => PrState::Closed,
        _ => PrState::Open,
    }
}

fn pull_thread_draft(repo: &Repository, detail: &github::PullDetail) -> String {
    let pr = &detail.pull;
    let reference = pull_reference(repo, pr.number);
    let kind = if repo.host == GitHost::GitLab { "MR" } else { "PR" };
    let mut body = detail.body.trim().chars();
    let mut excerpt: String = body.by_ref().take(1200).collect();
    if body.next().is_some() {
        excerpt.push('…');
    }
    format!("{kind} {reference} {}\n{}\nブランチ: {}\n\n{excerpt}", pr.title, pr.url, pr.head_ref_name)
}

fn pull_link(pr: &Pull) -> hisyocode_core::prlink::PrLink {
    hisyocode_core::prlink::PrLink {
        kind: hisyocode_core::prlink::LinkKind::Pr,
        number: pr.number,
        url: pr.url.clone(),
        title: Some(pr.title.clone()),
        state: link_state(&pr.state),
    }
}

fn issue_link(issue: &github::IssueDetail, url: String) -> hisyocode_core::prlink::PrLink {
    hisyocode_core::prlink::PrLink {
        kind: hisyocode_core::prlink::LinkKind::Issue,
        number: issue.number,
        url,
        title: Some(issue.title.clone()),
        state: link_state(&issue.state),
    }
}

fn host_service(repo: &Repository) -> Option<hisyocode_core::service_auth::Service> {
    use hisyocode_core::service_auth::Service;
    match repo.host {
        GitHost::Bitbucket => Some(Service::Bitbucket),
        GitHost::Gitea | GitHost::Forgejo => repo.slug.split('/').next().map(|host| Service::Gitea(host.to_owned())),
        _ => None,
    }
}

fn pull_number_in_repo(repo: &Repository, url: &str) -> Option<u64> {
    let url = if url
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
    {
        &url[7..]
    } else if url
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        &url[8..]
    } else {
        url
    };
    let repo_prefix = format!("{}/", repo.slug);
    let path = url
        .get(..repo_prefix.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(&repo_prefix))
        .map(|_| &url[repo_prefix.len()..])?;
    let path = match repo.host {
        GitHost::GitHub => path.strip_prefix("pull/")?,
        GitHost::GitLab => path.strip_prefix("-/merge_requests/")?,
        _ => return None,
    };
    let digits_len = path.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0
        || !path
            .get(digits_len..)
            .is_some_and(|rest| rest.is_empty() || matches!(rest.as_bytes()[0], b'/' | b'?' | b'#'))
    {
        return None;
    }
    let number = path.get(..digits_len)?.parse::<u64>().ok()?;
    (number > 0).then_some(number)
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

fn list_surface(rows: Vec<AnyElement>, theme: Theme) -> Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .when(!rows.is_empty(), |list| {
            list.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .rounded(theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .bg(rgb(theme.card))
                    .overflow_hidden()
                    .children(rows),
            )
        })
}

fn cached_item_count(cached: Option<&Cached>) -> usize {
    match cached.and_then(|entry| entry.data.as_ref()) {
        Some(Data::Issues(items)) => items.len(),
        Some(Data::Pulls(items)) => items.len(),
        Some(Data::Runs(items)) => items.len(),
        Some(Data::Projects(items)) => items.len(),
        _ => 0,
    }
}

fn issue_row(
    repo: &Repository,
    issue: &github::Issue,
    index: usize,
    now_ms: u64,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let number = issue.number;
    let selector = format!("github-issue-{}", issue.number);
    let closed = issue.state.eq_ignore_ascii_case("CLOSED");
    let at = relative_time_label(&issue.updated_at, now_ms);
    let mut meta = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(theme::SP_2)
        .gap_y(theme::SP_1)
        .child(
            div()
                .font_family(theme::font_mono())
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[2]))
                .child(format!("#{}", issue.number)),
        );
    if let Some(author) = user(issue.author.as_ref()) {
        meta = meta.child(
            div()
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[1]))
                .child(author.to_owned()),
        );
    }
    for label in &issue.labels {
        meta = meta.child(quiet_pill(&label.name, theme));
    }
    let item = LinkItem::github("Issue", issue.number, &issue.title, issue_url(repo, issue.number, &issue.url));
    let row = div()
        .id(("github-issue", issue.number))
        .debug_selector(move || selector.clone())
        .flex()
        .items_start()
        .gap(theme::SP_2_5)
        .px(theme::SP_3)
        .py(theme::SP_2_5)
        .when(index > 0, |row| {
            row.border_t_1().border_color(rgb(theme.line))
        })
        .cursor_pointer()
        .hover(|row| row.bg(rgb(theme.bg[2])))
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .mt(theme::SP_HALF)
                .flex()
                .items_center()
                .justify_center()
                .child(if closed {
                    ui::icon(Icon::Check, px(14.), theme.done).into_any_element()
                } else {
                    theme::dot(theme.success).into_any_element()
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme::SP_1_5)
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .justify_between()
                        .gap(theme::SP_3)
                        .child(
                            div()
                                .text_size(theme::TEXT_SM)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.fg[0]))
                                .whitespace_normal()
                                .line_height(gpui::relative(1.4))
                                .flex_1()
                                .min_w_0()
                                .child(issue.title.clone()),
                        )
                        .when_some(at.clone(), |line, (label, tip)| {
                            line.child(
                                div()
                                    .id(("github-issue-time", issue.number))
                                    .text_size(theme::TEXT_MICRO)
                                    .font_family(theme::font_mono())
                                    .text_color(rgb(theme.fg[2]))
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .tooltip(theme::tooltip(tip))
                                    .child(label),
                            )
                        }),
                )
                .child(meta),
        )
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.show_github_detail(Query::Issue(number), cx)
        }));
    with_link_actions(row, item, false, cx).into_any_element()
}

fn run_row(
    repo: &Repository,
    run: &Run,
    root: &RootView,
    index: usize,
    now_ms: u64,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let selector = format!("github-run-{}", run.database_id);
    let at = relative_time_label(&run.created_at, now_ms);
    let item = LinkItem::github_run(&run.workflow_name, run_url(repo, run));
    let (_, state) = run_state(&run.status, &run.conclusion);
    let id = run.database_id;
    let (glyph, color, _) = check_style(state, theme);
    let mut meta = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(theme::SP_2)
        .gap_y(theme::SP_1);
    if !run.head_branch.is_empty() {
        meta = meta.child(branch_chip(&run.head_branch, theme));
    }
    if !run.event.is_empty() {
        meta = meta.child(
            div()
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[1]))
                .child(run.event.clone()),
        );
    }
    let row = div()
        .id(("github-run", run.database_id))
        .debug_selector(move || selector.clone())
        .flex()
        .items_start()
        .gap(theme::SP_2_5)
        .px(theme::SP_3)
        .py(theme::SP_2_5)
        .when(index > 0, |row| {
            row.border_t_1().border_color(rgb(theme.line))
        })
        .cursor_pointer()
        .hover(|row| row.bg(rgb(theme.bg[2])))
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .mt(theme::SP_HALF)
                .flex()
                .items_center()
                .justify_center()
                .child(check_glyph(glyph, color)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme::SP_1_5)
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .justify_between()
                        .gap(theme::SP_3)
                        .child(
                            div()
                                .text_size(theme::TEXT_SM)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.fg[0]))
                                .whitespace_normal()
                                .line_height(gpui::relative(1.4))
                                .flex_1()
                                .min_w_0()
                                .child(run.workflow_name.clone()),
                        )
                        .when_some(at.clone(), |line, (label, tip)| {
                            line.child(
                                div()
                                    .id(("github-run-time", run.database_id))
                                    .text_size(theme::TEXT_MICRO)
                                    .font_family(theme::font_mono())
                                    .text_color(rgb(theme.fg[2]))
                                    .whitespace_nowrap()
                                    .tooltip(theme::tooltip(tip))
                                    .child(label),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_x(theme::SP_2)
                        .gap_y(theme::SP_1)
                        .child(meta)
                        .child(run_summary(run, root, theme)),
                ),
        )
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.show_github_detail(Query::Run(id), cx)
        }));
    with_link_actions(row, item, false, cx).into_any_element()
}

fn branch_chip(branch: &str, theme: Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(theme::SP_1)
        .px(theme::SP_1_5)
        .py(theme::SP_HALF)
        .rounded(theme::R_XS)
        .bg(rgb(theme.log))
        .border_1()
        .border_color(rgb(theme.line))
        .font_family(theme::font_mono())
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .child(ui::icon(Icon::GitBranch, px(14.), theme.fg[2]))
        .child(branch.to_owned())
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
            .py(theme::SP_HALF)
            .cursor_pointer()
            .hover(|row| row.bg(rgb(theme.bg[2])))
            .tooltip(crate::theme::tooltip(tip))
            .child(
                div()
                    .text_size(theme::TEXT_XL)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme.fg[0]))
                    .whitespace_normal()
                    .line_height(gpui::relative(1.35))
                    .child(title),
            ),
        item,
        false,
        cx,
    )
}

fn pull_row(
    repo: &Repository,
    pr: &Pull,
    pinned: bool,
    index: usize,
    now_ms: u64,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let counts = pr.check_counts();
    let number = pr.number;
    let at = relative_time_label(&pr.updated_at, now_ms);
    let item = pull_item(repo, pr);
    let selector = format!("github-pr-{}", pr.number);
    let mut title = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(theme::SP_2)
        .gap_y(theme::SP_1)
        .flex_1()
        .min_w_0()
        .child(
            div()
                .text_size(theme::TEXT_SM)
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.fg[0]))
                .whitespace_normal()
                .line_height(gpui::relative(1.4))
                .child(pr.title.clone()),
        );
    if pr.is_draft {
        title = title.child(quiet_pill("ドラフト", theme));
    }
    if pinned {
        title = title.child(quiet_pill("現在のブランチ", theme));
    }
    if pr.auto_merge_waiting() {
        title = title.child(quiet_pill("自動マージ設定中", theme));
    }
    let mut meta = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(theme::SP_2)
        .gap_y(theme::SP_1)
        .child(
            div()
                .font_family(theme::font_mono())
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[2]))
                .child(format!("#{}", pr.number)),
        );
    if !pr.head_ref_name.is_empty() {
        meta = meta.child(branch_chip(&pr.head_ref_name, theme));
    }
    if let Some(author) = user(pr.author.as_ref()) {
        meta = meta.child(
            div()
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[1]))
                .child(author.to_owned()),
        );
    }
    if pr.additions > 0 || pr.deletions > 0 {
        meta = meta.child(
            div()
                .flex()
                .items_center()
                .gap(theme::SP_1)
                .font_family(theme::font_mono())
                .text_size(theme::TEXT_MICRO)
                .child(
                    div()
                        .text_color(rgb(theme.success))
                        .child(format!("+{}", pr.additions)),
                )
                .child(
                    div()
                        .text_color(rgb(theme.danger))
                        .child(format!("−{}", pr.deletions)),
                ),
        );
    }
    if let Some(badge) = review_badge(pr, theme) {
        meta = meta.child(badge);
    }
    let row = div()
        .id(("github-pr", pr.number))
        .debug_selector(move || selector.clone())
        .flex()
        .items_start()
        .gap(theme::SP_2_5)
        .px(theme::SP_3)
        .py(theme::SP_2_5)
        .when(index > 0, |row| {
            row.border_t_1().border_color(rgb(theme.line))
        })
        .cursor_pointer()
        .hover(|row| row.bg(rgb(theme.bg[2])))
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .mt(theme::SP_HALF)
                .flex()
                .items_center()
                .justify_center()
                .child(theme::dot(if pr.is_draft {
                    theme.idle
                } else {
                    theme.success
                })),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme::SP_1_5)
                .child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(theme::SP_3)
                        .child(title)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(theme::SP_2)
                                .flex_shrink_0()
                                .when(counts.total() > 0, |right| {
                                    right.child(check_counts_badge(
                                        ("github-pr-checks", pr.number),
                                        counts,
                                        theme,
                                    ))
                                })
                                .when_some(at.clone(), |right, (label, tip)| {
                                    right.child(
                                        div()
                                            .id(("github-pr-time", pr.number))
                                            .text_size(theme::TEXT_MICRO)
                                            .font_family(theme::font_mono())
                                            .text_color(rgb(theme.fg[2]))
                                            .whitespace_nowrap()
                                            .tooltip(theme::tooltip(tip))
                                            .child(label),
                                    )
                                }),
                        ),
                )
                .child(meta),
        )
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.show_github_detail(Query::Pull(number), cx)
        }));
    with_link_actions(row, item, false, cx).into_any_element()
}

fn fix_checkbox(
    id: &'static str, index: usize, selected: bool, pull: PullKey,
    check: Option<CheckKey>, review: Option<String>, theme: Theme, cx: &mut Context<RootView>,
) -> gpui::Stateful<Div> {
    let selector = format!("{id}-{index}");
    ui::compact_button((id, index), if selected { "☑" } else { "☐" },
        ButtonVariant::Ghost, selected, true, theme)
        .debug_selector(move || selector.clone())
        .tooltip(theme::tooltip(if selected { "選択を外す" } else { "修正する項目に選ぶ" }))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            root.github.fix_selection.entry(pull.clone()).or_default().toggle(check.clone(), review.clone());
            cx.notify();
        }))
}

fn render_pull_side(
    detail: &github::PullDetail, host: &str, avatars: &HashMap<String, Avatar>,
    fix_key: PullKey, selection: Option<&FixSelection>, theme: Theme, cx: &mut Context<RootView>,
) -> Div {
    let pr = &detail.pull;
    let mut reviewed = Vec::new();
    let mut latest_logins = Vec::new();
    for review in &detail.latest_reviews {
        if let Some(author) = review.author.as_ref() {
            if !latest_logins.contains(&author.login) {
                latest_logins.push(author.login.clone());
            }
            let (label, color) = match review.state.as_str() {
                "APPROVED" => ("承認", theme.success),
                "CHANGES_REQUESTED" => ("変更を依頼", theme.danger),
                "COMMENTED" => ("コメント", theme.fg[2]),
                "DISMISSED" => ("取り下げ", theme.fg[2]),
                _ => ("", theme.fg[2]),
            };
            reviewed.push(div().flex().items_center().justify_between().gap(theme::SP_2)
                .child(div().flex().items_center().gap(theme::SP_2).min_w_0().child(avatar(&author.login, px(18.), avatars.get(&format!("{host}/{}", author.login)), theme))
                    .child(div().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])).child(author.login.clone())))
                .child(div().text_size(theme::TEXT_MICRO).text_color(rgb(color)).flex_shrink_0().child(label)));
        }
    }
    for request in &detail.review_requests {
        if !latest_logins.contains(&request.login) {
            reviewed.push(div().flex().items_center().justify_between().gap(theme::SP_2)
                .child(div().flex().items_center().gap(theme::SP_2).min_w_0().child(avatar(&request.login, px(18.), avatars.get(&format!("{host}/{}", request.login)), theme))
                    .child(div().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])).child(request.login.clone())))
                .child(div().text_size(theme::TEXT_MICRO).text_color(rgb(theme.warn)).flex_shrink_0().child("依頼中")));
        }
    }
    let checks = if pr.checks.is_empty() {
        div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("なし").into_any_element()
    } else {
        div().rounded(theme::R_MD).border_1().border_color(rgb(theme.line)).bg(rgb(theme.card)).overflow_hidden()
            .children(sorted_checks(&pr.checks).into_iter().enumerate().map(|(index, check)| {
                let (symbol, color, label) = check_style(check.state, theme);
                let row = div().flex().items_center().justify_between().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_2)
                    .when(index > 0, |row| row.border_t_1().border_color(rgb(theme.line)))
                    .child(div().flex().items_center().gap(theme::SP_2).min_w_0().child(check_glyph(symbol, color))
                        .child(div().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])).child(check.name.clone())))
                    .child(div().text_size(theme::TEXT_MICRO).text_color(rgb(color)).flex_shrink_0().child(label))
                    .when(check.state == CheckState::Failed, |row| {
                        let key = check_key(check);
                        let selected = selection.is_some_and(|selection| selection.checks.contains(&key));
                        row.child(fix_checkbox("github-check-select", index, selected, fix_key.clone(), Some(key), None, theme, cx))
                    });
                let url = check.url.clone();
                row.id(("github-check", index)).when(url.is_some(), |row| row.cursor_pointer().hover(|row| row.bg(rgb(theme.bg[2]))))
                    .on_click(move |_, _, _| { if let Some(url) = url.as_deref().and_then(hisyocode_core::thread_details::browser_url) { let _ = hisyocode_core::sys::open_url(&url); } })
            })).into_any_element()
    };
    let section_title = |title: &'static str| {
        div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child(title)
    };
    let section = |title: &'static str, content: AnyElement| {
        div().flex().flex_col().gap(theme::SP_2).child(section_title(title)).child(content)
    };
    div().w(px(220.)).flex_shrink_0().flex().flex_col().gap(theme::SP_3)
        .child(section("レビュー担当", if reviewed.is_empty() {
            div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("なし").into_any_element()
        } else {
            div().flex().flex_col().gap(theme::SP_2).children(reviewed).into_any_element()
        }))
        .child(div().flex().flex_col().gap(theme::SP_2).border_t_1().border_color(rgb(theme.line)).pt(theme::SP_3)
            .child(div().flex().items_center().justify_between().child(section_title("チェック"))
                .child(check_counts_badge(("github-pr-side-checks", pr.number), pr.check_counts(), theme)))
            .child(checks))
        .child(div().flex().flex_col().gap(theme::SP_2).border_t_1().border_color(rgb(theme.line)).pt(theme::SP_3)
            .child(section_title("ラベル"))
            .child(if detail.labels.is_empty() {
                div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("なし").into_any_element()
            } else {
                div().flex().flex_wrap().gap(theme::SP_1).children(detail.labels.iter().map(|label| quiet_pill(&label.name, theme))).into_any_element()
            }))
}

fn check_counts_badge(
    id: impl Into<gpui::ElementId>,
    counts: github::CheckCounts,
    theme: Theme,
) -> gpui::Stateful<Div> {
    let text = check_counts_summary(counts);
    let (bg, border) = if counts.failed > 0 {
        (Theme::mix(theme.danger, theme.card, 10), theme.danger)
    } else if counts.pending > 0 {
        (Theme::mix(theme.warn, theme.card, 10), theme.warn)
    } else {
        (rgb(theme.log), theme.line)
    };
    let mut badge = div()
        .id(id)
        .rounded(theme::R_SM)
        .border_1()
        .border_color(rgb(border))
        .bg(bg)
        .px(theme::SP_1_5)
        .py(theme::SP_HALF)
        .flex()
        .items_center()
        .gap(theme::SP_1_5)
        .font_family(theme::font_mono())
        .text_size(theme::TEXT_MICRO)
        .when(!text.is_empty(), |badge| {
            badge.tooltip(theme::tooltip(text))
        });
    for (count, icon, color) in [
        (counts.passed, Some(Icon::Check), theme.success),
        (counts.failed, Some(Icon::X), theme.danger),
        (counts.pending, None, theme.warn),
        (
            if counts.passed + counts.failed + counts.pending == 0 {
                counts.skipped
            } else {
                0
            },
            None,
            theme.fg[2],
        ),
    ] {
        if count > 0 {
            badge = badge.child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_1)
                    .text_color(rgb(color))
                    .when_some(icon, |part, icon| {
                        part.child(ui::icon(icon, px(14.), color))
                    })
                    .when(icon.is_none(), |part| part.child(theme::dot(color)))
                    .child(count.to_string()),
            );
        }
    }
    badge
}

fn check_counts_summary(counts: github::CheckCounts) -> String {
    [
        (counts.passed, "成功"),
        (counts.failed, "失敗"),
        (counts.pending, "待機中"),
        (counts.skipped, "スキップ"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, label)| format!("{label} {count}"))
    .collect::<Vec<_>>()
    .join(" · ")
}

fn pull_state_badge(pr: &Pull, theme: Theme) -> Div {
    let (label, color) = if pr.state == "MERGED" {
        ("マージ", theme.done)
    } else if pr.state == "CLOSED" {
        ("クローズ", theme.danger)
    } else if pr.is_draft {
        ("ドラフト", theme.idle)
    } else {
        ("オープン", theme.success)
    };
    state_badge(label, color, theme)
}

fn check_style(state: CheckState, theme: Theme) -> (Option<Icon>, u32, &'static str) {
    match state {
        CheckState::Passed => (Some(Icon::Check), theme.success, "成功"),
        CheckState::Failed => (Some(Icon::X), theme.danger, "失敗"),
        CheckState::Pending => (None, theme.warn, "待機中"),
        CheckState::Skipped => (None, theme.fg[2], "スキップ"),
    }
}

fn sorted_checks(
    checks: &[hisyocode_core::pr_open::Check],
) -> Vec<&hisyocode_core::pr_open::Check> {
    let mut checks = checks.iter().collect::<Vec<_>>();
    checks.sort_by_key(|check| match check.state {
        CheckState::Failed => 0,
        CheckState::Pending => 1,
        CheckState::Passed => 2,
        CheckState::Skipped => 3,
    });
    checks
}

fn state_badge(label: &str, color: u32, theme: Theme) -> Div {
    div()
        .px(theme::SP_1_5)
        .py(theme::SP_HALF)
        .rounded(theme::R_FULL)
        .bg(Theme::mix(color, theme.card, 12))
        .border_1()
        .border_color(rgb(color))
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[0]))
        .child(label.to_owned())
}

pub(super) fn quiet_pill(label: &str, theme: Theme) -> Div {
    div()
        .px(theme::SP_1_5)
        .py(theme::SP_HALF)
        .rounded(theme::R_FULL)
        .bg(rgb(theme.bg[2]))
        .border_1()
        .border_color(rgb(theme.line))
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .whitespace_nowrap()
        .child(label.to_owned())
}

pub(super) fn icon_label_button(
    id: &'static str,
    label: &str,
    icon: Icon,
    variant: ButtonVariant,
    tooltip: Option<&str>,
    theme: Theme,
) -> gpui::Stateful<Div> {
    ui::button_shell(id, variant, false, true, theme)
        .h(theme::CONTROL_SM_H)
        .px(theme::SP_2)
        .flex()
        .items_center()
        .gap(theme::SP_1_5)
        .child(ui::icon(icon, px(14.), theme.fg[1]))
        .child(single_line(label.to_owned()).text_size(theme::TEXT_XS))
        .when_some(tooltip, |button, tip| {
            button.tooltip(theme::tooltip(tip.to_owned()))
        })
}

fn check_glyph(glyph: Option<Icon>, color: u32) -> Div {
    div()
        .size(px(14.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .child(glyph.map_or_else(
            || crate::theme::dot(color),
            |glyph| div().child(crate::ui::icon(glyph, px(14.), color)),
        ))
}

fn review_state(pr: &Pull) -> Option<&str> {
    match pr.review_decision.as_deref()? {
        "APPROVED" => Some("承認"),
        "CHANGES_REQUESTED" => Some("修正依頼"),
        "REVIEW_REQUIRED" => Some("レビュー依頼"),
        _ => None,
    }
}

fn review_badge(pr: &Pull, theme: Theme) -> Option<Div> {
    let label = review_state(pr)?;
    let (icon, color) = match pr.review_decision.as_deref()? {
        "APPROVED" => (Some(Icon::Check), theme.success),
        "CHANGES_REQUESTED" => (Some(Icon::CircleAlert), theme.danger),
        "REVIEW_REQUIRED" => (None, theme.warn),
        _ => return None,
    };
    Some(
        div()
            .flex()
            .items_center()
            .gap(theme::SP_1)
            .px(theme::SP_1_5)
            .py(theme::SP_HALF)
            .rounded(theme::R_FULL)
            .bg(Theme::mix(color, theme.card, 12))
            .border_1()
            .border_color(rgb(color))
            .text_size(theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[0]))
            .when_some(icon, |badge, icon| {
                badge.child(ui::icon(icon, px(14.), color))
            })
            .when(icon.is_none(), |badge| badge.child(theme::dot(color)))
            .child(label.to_owned()),
    )
}

fn run_state(status: &str, conclusion: &str) -> (&'static str, CheckState) {
    match status {
        "completed" => match conclusion {
            "success" => ("成功", CheckState::Passed),
            "failure" => ("失敗", CheckState::Failed),
            "timed_out" => ("タイムアウト", CheckState::Failed),
            "cancelled" => ("キャンセル", CheckState::Skipped),
            "skipped" => ("スキップ", CheckState::Skipped),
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
        return div()
            .flex()
            .items_center()
            .gap_1()
            .text_color(rgb(color))
            .child(check_glyph(symbol, color))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(format!("{label} · "))
                    .child(root.elapsed_label(start, super::live_duration::Format::Minutes)),
            );
    }
    let elapsed = run
        .elapsed_seconds(root.sidebar.now_ms)
        .filter(|&seconds| seconds > 0)
        .map(|seconds| match (seconds / 60, seconds % 60) {
            (0, seconds) => format!("{seconds}秒"),
            (minutes, 0) => format!("{minutes}分"),
            (minutes, seconds) => format!("{minutes}分{seconds}秒"),
        });
    let summary = Some(label)
        .filter(|label| !label.is_empty())
        .into_iter()
        .chain(elapsed.as_deref())
        .collect::<Vec<_>>()
        .join(" · ");
    div()
        .flex()
        .items_center()
        .gap(theme::SP_1)
        .text_color(rgb(color))
        .child(check_glyph(symbol, color))
        .when(!summary.is_empty(), |row| row.child(summary))
}

fn user(author: Option<&github::User>) -> Option<&str> {
    author
        .map(|user| user.login.as_str())
        .filter(|login| !login.is_empty())
}

fn time(iso: &str) -> String {
    iso.strip_suffix('Z').map_or_else(
        || iso.into(),
        |value| format!("{} UTC", value.replace('T', " ")),
    )
}

pub(super) fn relative_time_label(iso: &str, now_ms: u64) -> Option<(String, String)> {
    if iso.trim().is_empty() {
        return None;
    }
    let tooltip = time(iso);
    let label = github::timestamp_ms(iso).map_or_else(
        || tooltip.clone(),
        |ms| {
            hisyocode_core::session::relative_time(
                ms,
                if now_ms == 0 {
                    crate::sidebar::now_ms()
                } else {
                    now_ms
                },
            )
        },
    );
    Some((label, tooltip))
}

pub(super) fn message(text: &str, theme: Theme) -> Div {
    div()
        .px_1()
        .py_1()
        .text_color(rgb(theme.fg[1]))
        .child(text.to_owned())
}

pub(super) fn actions() -> Div {
    div().flex().flex_wrap().gap_1()
}

pub(super) fn browser(item: LinkItem, theme: Theme, cx: &mut Context<RootView>) -> gpui::Stateful<Div> {
    let url = match &item.kind {
        super::link_menu::LinkKind::Web { url } => url.clone(),
        super::link_menu::LinkKind::File { .. } => String::new(),
    };
    let button = icon_label_button(
        "github-browser",
        "ブラウザで開く",
        Icon::ExternalLink,
        ButtonVariant::Ghost,
        (!url.is_empty()).then_some(url.as_str()),
        theme,
    )
    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
        root.last_error = if let Some(url) = hisyocode_core::thread_details::browser_url(&url) {
            hisyocode_core::sys::open_url(&url).err()
        } else {
            Some("GitHub の URL がありません".into())
        };
        cx.notify();
    }));
    with_link_actions(button, item, false, cx)
}

pub(super) fn body(text: &str, theme: Theme, id_prefix: &str) -> Option<Div> {
    markdown_body(text, theme, id_prefix).map(|content| {
        div().w_full().min_w_0().child(content)
    })
}

fn markdown_body(text: &str, theme: Theme, id_prefix: &str) -> Option<Div> {
    let visible = html_to_markdown(&strip_html_comments(text));
    if session_list::markdown_visible_text(&visible)
        .trim()
        .is_empty()
    {
        return None;
    }
    let doc = crate::transcript_markdown::parse(&visible);
    Some(
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme::SP_2)
            .children(render_markdown_blocks(&doc.blocks, theme, id_prefix)),
    )
}

#[cfg(test)]
fn visible_markdown(text: &str) -> String {
    session_list::markdown_visible_text(&html_to_markdown(&strip_html_comments(text)))
}

fn html_to_markdown(source: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let mut html_blocks = Vec::new();
    let mut inline_html = Vec::new();
    let mut block_start = None;
    let mut block_depth = 0usize;

    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        match event {
            Event::Start(Tag::HtmlBlock) => {
                if block_depth == 0 {
                    block_start = Some(range.start);
                }
                block_depth += 1;
            }
            Event::End(TagEnd::HtmlBlock) => {
                block_depth = block_depth.saturating_sub(1);
                if block_depth == 0 {
                    if let Some(start) = block_start.take() {
                        html_blocks.push(start..range.end);
                    }
                }
            }
            Event::InlineHtml(_) if block_depth == 0 => inline_html.push(range),
            _ => {}
        }
    }

    if html_blocks.is_empty() && inline_html.is_empty() {
        return source.to_owned();
    }

    let mut merged_blocks: Vec<std::ops::Range<usize>> = Vec::new();
    for range in html_blocks {
        if let Some(previous) = merged_blocks.last_mut() {
            if source[previous.end..range.start].trim().is_empty() {
                previous.end = range.end;
                continue;
            }
        }
        merged_blocks.push(range);
    }

    let mut replacements = Vec::new();
    for range in &merged_blocks {
        let html = &source[range.clone()];
        if let Ok(markdown) = htmd::convert(html) {
            replacements.push((range.clone(), format!("\n\n{}\n\n", markdown.trim())));
        }
    }
    for range in inline_html {
        if merged_blocks
            .iter()
            .any(|block| block.start <= range.start && range.end <= block.end)
        {
            continue;
        }
        replacements.push((range.clone(), inline_html_to_markdown(&source[range])));
    }
    replacements.sort_by_key(|(range, _)| range.start);

    let mut output = String::with_capacity(source.len());
    let mut cursor = 0;
    for (range, replacement) in replacements {
        if range.start < cursor {
            continue;
        }
        output.push_str(&source[cursor..range.start]);
        output.push_str(&replacement);
        cursor = range.end;
    }
    output.push_str(&source[cursor..]);
    output
}

fn inline_html_to_markdown(html: &str) -> String {
    let mut output = String::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        let Some(close_rel) = rest[open..].find('>') else {
            break;
        };
        let close = open + close_rel + 1;
        let tag = &rest[open..close];
        match html_tag_name(tag).as_deref() {
            Some("br") => output.push_str("  \n"),
            Some("img") => {
                if let Ok(markdown) = htmd::convert(tag) {
                    output.push_str(markdown.trim());
                }
            }
            _ => {}
        }
        rest = &rest[close..];
    }
    output
}

fn html_tag_name(tag: &str) -> Option<String> {
    let mut inner = tag.strip_prefix('<')?.strip_suffix('>')?.trim_start();
    if let Some(closing) = inner.strip_prefix('/') {
        inner = closing.trim_start();
    }
    let name: String = inner
        .chars()
        .take_while(|character| character.is_ascii_alphanumeric())
        .collect();
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

fn strip_html_comments(text: &str) -> String {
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
    visible
}

fn line_highlights(
    line: &crate::transcript_markdown::Line,
    theme: Theme,
) -> Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> {
    let boundary = |mut offset: usize| {
        offset = offset.min(line.text.len());
        while !line.text.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    };
    let mut boundaries = vec![0, line.text.len()];
    for (range, _) in &line.styles {
        boundaries.extend([boundary(range.start), boundary(range.end)]);
    }
    for (range, _) in &line.links {
        boundaries.extend([boundary(range.start), boundary(range.end)]);
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
        .windows(2)
        .filter_map(|pair| {
            let (start, end) = (pair[0], pair[1]);
            if start == end {
                return None;
            }
            let mut highlight = gpui::HighlightStyle::default();
            for (range, style) in &line.styles {
                if boundary(range.start) <= start && boundary(range.end) >= end {
                    if style.bold {
                        highlight.font_weight = Some(FontWeight::BOLD);
                    }
                    if style.italic {
                        highlight.font_style = Some(gpui::FontStyle::Italic);
                    }
                    if style.strike {
                        highlight.strikethrough = Some(gpui::StrikethroughStyle::default());
                    }
                    if style.code {
                        highlight.background_color = Some(rgb(theme.log).into());
                    }
                }
            }
            if line.links.iter().any(|(range, target)| {
                matches!(target, crate::transcript_link::Target::Web(url)
                    if hisyocode_core::thread_details::browser_url(url).is_some())
                    && boundary(range.start) <= start
                    && boundary(range.end) >= end
            }) {
                highlight.color = Some(rgb(theme.accent).into());
                highlight.underline = Some(gpui::UnderlineStyle { thickness: px(1.), ..Default::default() });
            }
            let styled = highlight.font_weight.is_some()
                || highlight.font_style.is_some()
                || highlight.strikethrough.is_some()
                || highlight.background_color.is_some()
                || highlight.color.is_some()
                || highlight.underline.is_some();
            styled.then_some((start..end, highlight))
        })
        .collect()
}

fn render_markdown_line(
    id: String,
    line: &crate::transcript_markdown::Line,
    theme: Theme,
) -> AnyElement {
    let clickable = line
        .links
        .iter()
        .filter_map(|(range, target)| match target {
            crate::transcript_link::Target::Web(url) => {
                hisyocode_core::thread_details::browser_url(url).map(|url| (range.clone(), url))
            }
            crate::transcript_link::Target::File { .. } => None,
        })
        .collect::<Vec<_>>();
    let text = gpui::StyledText::new(if line.text.is_empty() {
        " ".into()
    } else {
        line.text.clone()
    })
    .with_highlights(line_highlights(line, theme));
    if clickable.is_empty() {
        text.into_any_element()
    } else {
        let ranges = clickable.iter().map(|(range, _)| range.clone()).collect();
        let urls = clickable
            .into_iter()
            .map(|(_, url)| url)
            .collect::<Vec<_>>();
        InteractiveText::new(gpui::SharedString::from(id), text)
            .on_click(ranges, move |clicked, _, _| {
                if let Some(url) = urls.get(clicked) {
                    let _ = hisyocode_core::sys::open_url(url);
                }
            })
            .into_any_element()
    }
}

fn render_markdown_blocks(
    blocks: &[crate::transcript_markdown::Block],
    theme: Theme,
    prefix: &str,
) -> Vec<AnyElement> {
    use crate::transcript_markdown::Block;
    blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let id = format!("{prefix}-{index}");
            match block {
                Block::Text { heading, lines } => {
                    let (size, weight, color, margin) = match heading {
                        1 => (
                            theme::TEXT_XL,
                            FontWeight::SEMIBOLD,
                            theme.fg[0],
                            theme::SP_4,
                        ),
                        2 => (
                            theme::TEXT_LG,
                            FontWeight::SEMIBOLD,
                            theme.fg[0],
                            theme::SP_4,
                        ),
                        3.. => (
                            theme::TEXT_BASE,
                            FontWeight::SEMIBOLD,
                            theme.fg[0],
                            theme::SP_3,
                        ),
                        _ => (theme::TEXT_SM, FontWeight::NORMAL, theme.fg[0], theme::SP_1),
                    };
                    div()
                        .id(gpui::SharedString::from(id.clone()))
                        .flex()
                        .flex_col()
                        .gap(theme::SP_1)
                        .mt(margin)
                        .text_size(size)
                        .font_weight(weight)
                        .text_color(rgb(color))
                        .children(lines.iter().enumerate().map(|(line_index, line)| {
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .line_height(gpui::relative(1.65))
                                .child(render_markdown_line(
                                    format!("{id}-line-{line_index}"),
                                    line,
                                    theme,
                                ))
                        }))
                        .into_any_element()
                }
                Block::Quote(quote) => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .rounded(theme::R_SM)
                    .bg(rgb(theme.log))
                    .px(theme::SP_3)
                    .py(theme::SP_2)
                    .text_color(rgb(theme.fg[1]))
                    .flex()
                    .flex_col()
                    .gap(theme::SP_1)
                    .children(render_markdown_blocks(
                        quote,
                        theme,
                        &format!("{prefix}-quote-{index}"),
                    ))
                    .into_any_element(),
                Block::List(items) => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .flex()
                    .flex_col()
                    .gap(theme::SP_1)
                    .children(items.iter().enumerate().map(|(item_index, item)| {
                        let marker: AnyElement = match item.checked {
                            Some(true) => {
                                ui::icon(Icon::Check, px(14.), theme.success).into_any_element()
                            }
                            Some(false) => div()
                                .size(px(12.))
                                .rounded(theme::R_XS)
                                .border_1()
                                .border_color(rgb(theme.line))
                                .into_any_element(),
                            None if item
                                .marker
                                .chars()
                                .all(|ch| ch.is_ascii_digit() || ch == '.') =>
                            {
                                div()
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[2]))
                                    .child(item.marker.clone())
                                    .into_any_element()
                            }
                            None => theme::dot(theme.fg[2]).into_any_element(),
                        };
                        div()
                            .id(gpui::SharedString::from(format!("{id}-item-{item_index}")))
                            .flex()
                            .items_start()
                            .gap(theme::SP_2)
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .mt(theme::SP_1)
                                    .h(gpui::Rems(theme::TEXT_SM.0 * 1.65))
                                    .flex()
                                    .items_center()
                                    .child(marker),
                            )
                            .child(div().flex_1().min_w_0().flex().flex_col().children(
                                render_markdown_blocks(
                                    &item.blocks,
                                    theme,
                                    &format!("{id}-item-{item_index}"),
                                ),
                            ))
                    }))
                    .into_any_element(),
                Block::Code {
                    language, lines, ..
                } => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .rounded(theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .bg(rgb(theme.log))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .when_some(
                        language.as_ref().filter(|language| !language.is_empty()),
                        |code, language| {
                            code.child(
                                div()
                                    .h(theme::CODE_HEADER_H)
                                    .px(theme::SP_3)
                                    .border_b_1()
                                    .border_color(rgb(theme.line))
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[2]))
                                    .flex()
                                    .items_center()
                                    .child(language.clone()),
                            )
                        },
                    )
                    .child(
                        ui::HorizontalScroll::new(gpui::SharedString::from(format!("{id}-scroll")), theme).content(
                            div()
                                .flex()
                                .flex_col()
                                .whitespace_nowrap()
                                .font_family(theme::font_mono())
                                .text_size(theme::TEXT_XS)
                                .px(theme::SP_3)
                                .py(theme::SP_2)
                                .children(lines.iter().map(|line| {
                                    div().child(if line.text.is_empty() {
                                        " ".into()
                                    } else {
                                        line.text.clone()
                                    })
                                })),
                        ),
                    )
                    .into_any_element(),
                Block::Table {
                    align,
                    rows,
                    widths,
                    numeric,
                } => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .w_full()
                    .min_w_0()
                    .debug_selector(|| "github-markdown-table-scroll".into())
                    .child(
                        ui::HorizontalScroll::new(gpui::SharedString::from(format!("{id}-scroll")), theme).content(
                            div().flex().child(div()
                                .debug_selector(|| "github-markdown-table-grid".into())
                                .flex()
                                .flex_col()
                                .flex_shrink_0()
                                .rounded(theme::R_MD)
                                .overflow_hidden()
                                .border_1()
                                .border_color(rgb(theme.line))
                                .children(
                            rows.iter().enumerate().map(|(row_index, row)| {
                                div()
                                    .flex()
                                    .when(row_index == 0, |header| {
                                        header
                                            .bg(rgb(theme.bg[2]))
                                            .font_weight(FontWeight::SEMIBOLD)
                                    })
                                    .when(row_index > 0, |body| {
                                        body.border_t_1().border_color(rgb(theme.line))
                                    })
                                    .children(row.iter().enumerate().map(|(column, cell)| {
                                        let width = widths.get(column).copied().unwrap_or(80.);
                                        let selector = format!("{id}-cell-{row_index}-{column}");
                                        div()
                                            .debug_selector(move || selector.clone())
                                            .w(px(width))
                                            .flex_shrink_0()
                                            .px(theme::SP_3)
                                            .py(theme::SP_1)
                                            .flex()
                                            .items_center()
                                            .when(column + 1 < row.len(), |cell| {
                                                cell.border_r_1().border_color(rgb(theme.line))
                                            })
                                            .when(
                                                numeric.get(column).copied().unwrap_or(false)
                                                    || align.get(column)
                                                        == Some(&pulldown_cmark::Alignment::Right),
                                                |cell| cell.justify_end(),
                                            )
                                            .when(
                                                !numeric.get(column).copied().unwrap_or(false)
                                                    && align.get(column)
                                                        == Some(&pulldown_cmark::Alignment::Center),
                                                |cell| cell.justify_center(),
                                            )
                                            .when(
                                                numeric.get(column).copied().unwrap_or(false)
                                                    && row_index > 0,
                                                |cell| cell.font_family(theme::font_mono()),
                                            )
                                            .child(div().min_w_0().child(render_markdown_line(
                                                format!("{id}-cell-{row_index}-{column}"),
                                                cell,
                                                theme,
                                            )))
                                    }))
                            }),
                        )),
                        ),
                    )
                    .into_any_element(),
                Block::Rule => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .my(theme::SP_2)
                    .h(px(1.))
                    .bg(rgb(theme.line))
                    .into_any_element(),
                Block::Math { text, .. } => {
                    session_list::display_math(text, theme).into_any_element()
                }
                Block::Images(images) => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .flex()
                    .flex_wrap()
                    .gap(theme::SP_2)
                    .children(images.iter().map(|image| {
                        div()
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .child(image.label.clone())
                    }))
                    .into_any_element(),
            }
        })
        .collect()
}

fn comment_heading(comment: &Comment) -> String {
    let path = comment.path.as_ref().map(|path| {
        comment
            .line
            .map_or_else(|| path.clone(), |line| format!("{path}:{line}"))
    });
    let at = comment
        .created_at
        .as_deref()
        .filter(|at| !at.is_empty())
        .map(time);
    user(comment.author.as_ref())
        .into_iter()
        .chain(path.as_deref())
        .chain(at.as_deref())
        .collect::<Vec<_>>()
        .join(" · ")
}

pub(super) fn comments(
    section: &str,
    comments: &[&Comment],
    now_ms: u64,
    theme: Theme,
    react: Option<&mut Context<RootView>>,
) -> Div {
    comments_with_avatars(section, comments, now_ms, theme, react, "", &HashMap::new())
}

fn comments_with_avatars(
    section: &str,
    comments: &[&Comment],
    now_ms: u64,
    theme: Theme,
    mut react: Option<&mut Context<RootView>>,
    host: &str,
    avatars: &HashMap<String, Avatar>,
) -> Div {
    if comments.is_empty() {
        return crate::ui::empty_message(None, theme);
    }
    div()
        .flex()
        .flex_col()
        .gap(theme::SP_2)
        .pt(theme::SP_2)
        .child(activity_heading(section, comments.len(), theme))
        .children(comments.iter().enumerate().map(|(index, comment)| {
            comment_card(section, index, comment, host, avatars, now_ms, theme, None, react.as_deref_mut())
        }))
}

fn render_activity(
    detail: &github::PullDetail,
    repo: &Repository,
    avatars: &HashMap<String, Avatar>,
    now_ms: u64,
    theme: Theme,
    reaction_menu: Option<&str>,
    selection: Option<&FixSelection>,
    cx: &mut Context<RootView>,
) -> Div {
    let items = activity(detail);
    let fix_key = (RepoKey::from(repo), detail.pull.number);
    let host = repo.slug.split_once('/').map_or("", |(host, _)| host);
    let kind = if repo.host == GitHost::GitLab { "MR" } else { "PR" };
    let mut comment_index = 0;
    div().flex().flex_col().gap(theme::SP_2).pt(theme::SP_2)
        .child(activity_heading("アクティビティ", items.len(), theme))
        .children(items.iter().enumerate().map(|(index, item)| match item {
            Activity::Created => {
                let author = detail.pull.author.as_ref();
                let time = relative_time_label(&detail.created_at, now_ms);
                let mut row = div().id("github-activity-created").debug_selector(|| "github-activity-created".into())
                    .flex().items_center().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_1_5)
                    .rounded(theme::R_MD).border_1().border_color(rgb(theme.line));
                if let Some(author) = author {
                    row = row.child(avatar(&author.login, px(16.), avatars.get(&format!("{host}/{}", author.login)), theme))
                        .child(div().text_size(theme::TEXT_XS).font_weight(FontWeight::MEDIUM).text_color(rgb(theme.fg[0])).child(author.login.clone()));
                }
                row = row.child(div().flex_1().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])).child(format!("がこの {kind} を作成しました")));
                row.when_some(time, |row, (label, tip)| row.child(div().id("github-activity-created-time")
                    .text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).text_color(rgb(theme.fg[2]))
                    .whitespace_nowrap().tooltip(theme::tooltip(tip)).child(label)))
            }
            Activity::Commit(commit) => {
                let time = relative_time_label(&commit.committed_date, now_ms);
                let author = commit.authors.first();
                let short_oid: String = commit.oid.chars().take(7).collect();
                let mut row = div().id(("github-activity-commit", index))
                    .flex().items_center().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_1_5)
                    .rounded(theme::R_MD).border_1().border_color(rgb(theme.line))
                    .child(theme::dot(theme.fg[2]));
                if let Some(author) = author {
                    row = row.child(avatar(&author.login, px(16.), avatars.get(&format!("{host}/{}", author.login)), theme));
                }
                row = row.child(div().flex_1().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])).overflow_hidden().text_ellipsis().child(commit.message_headline.clone()));
                row = row.child(div().flex().items_center().gap(theme::SP_2).flex_shrink_0()
                    .child(div().font_family(theme::font_mono()).text_size(theme::TEXT_MICRO).text_color(rgb(theme.fg[2])).child(short_oid)));
                row.when_some(time, |row, (label, tip)| row.child(div().id(("github-activity-commit-time", index)).text_size(theme::TEXT_MICRO)
                    .font_family(theme::font_mono()).text_color(rgb(theme.fg[2])).whitespace_nowrap()
                    .tooltip(theme::tooltip(tip)).child(label)))
            }
            Activity::Comment(comment, is_review) => {
                let current = comment_index;
                comment_index += 1;
                comment_card("アクティビティ", current, comment, host, avatars, now_ms, theme,
                    reaction_menu, (repo.host == GitHost::GitHub).then_some(&mut *cx))
                    .when(*is_review && !comment.body.trim().is_empty(), |card| {
                        let key = review_key(comment);
                        let selected = selection.is_some_and(|selection| selection.reviews.contains(&key));
                        card.child(div().flex().px(theme::SP_3).pb(theme::SP_2)
                            .child(fix_checkbox("github-review-select", current, selected, fix_key.clone(), None, Some(key), theme, cx)))
                    })
            }
        }))
}

fn activity_heading(title: &str, count: usize, theme: Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(theme::SP_2)
        .child(div().text_size(theme::TEXT_LG).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.fg[0])).child(title.to_owned()))
        .child(div().text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).text_color(rgb(theme.fg[2])).child(format!("{count} 件")))
}

fn comment_card(
    section: &str,
    index: usize,
    comment: &Comment,
    host: &str,
    avatars: &HashMap<String, Avatar>,
    now_ms: u64,
    theme: Theme,
    reaction_menu: Option<&str>,
    mut react: Option<&mut Context<RootView>>,
) -> gpui::Stateful<Div> {
    let author = user(comment.author.as_ref());
    let author_avatar = comment.author.as_ref().map(|author| avatar(&author.login, px(20.), avatars.get(&format!("{host}/{}", author.login)), theme));
    let at = comment.created_at.as_deref().and_then(|at| relative_time_label(at, now_ms));
    let path = comment.path.as_ref().map(|path| comment.line.map_or_else(|| path.clone(), |line| format!("{path}:{line}")));
    let has_header = author.is_some() || path.is_some() || at.is_some();
    let mut left = div().flex().flex_wrap().items_center().gap(theme::SP_2).min_w_0();
    if let Some(icon) = author_avatar { left = left.child(icon); }
    if let Some(author) = author {
        left = left.child(div().text_size(theme::TEXT_XS).font_weight(FontWeight::MEDIUM).text_color(rgb(theme.fg[0])).child(author.to_owned()));
    }
    if let Some(path) = path {
        left = left.child(div().rounded(theme::R_XS).bg(rgb(theme.log)).border_1().border_color(rgb(theme.line)).px(theme::SP_1).text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).text_color(rgb(theme.fg[1])).whitespace_nowrap().child(path));
    }
    let header = div()
        .flex().items_center().justify_between().gap(theme::SP_2).px(theme::SP_3).pt(theme::SP_2_5)
        .child(left)
        .when_some(at, |header, (time_label, tip)| header.child(
            div().id(gpui::SharedString::from(format!("github-comment-time-{section}-{index}")))
                .text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).text_color(rgb(theme.fg[2]))
                .whitespace_nowrap().tooltip(theme::tooltip(tip)).child(time_label)
        ));
    div()
        .id(gpui::SharedString::from(format!("github-comment-{section}-{index}")))
        .flex().flex_col().rounded(theme::R_MD).border_1().border_color(rgb(theme.line)).bg(rgb(theme.card)).overflow_hidden()
        .when(has_header, |card| card.child(header))
        .when(!comment.body.trim().is_empty(), |card| card.child(
            div().px(theme::SP_3).pb(theme::SP_3).pt(theme::SP_1_5).children(markdown_body(
                &comment.body, theme, &format!("github-comment-body-{section}-{index}"),
            ))
        ))
        .when(comment.reaction_groups.iter().any(|group| group.users.total_count > 0) || (comment.reaction_id().is_some() && react.is_some()), |card| {
            let subject = comment.reaction_id().map(str::to_owned);
            let key = format!("{section}-{index}");
            let menu_open = reaction_menu == Some(key.as_str());
            let mut row = div().flex().items_center().gap(theme::SP_1).px(theme::SP_3).pb(theme::SP_2);
            for group in comment.reaction_groups.iter().filter(|group| group.users.total_count > 0) {
                let content = group.content.as_str();
                let reaction = github::Reaction::from_api(content);
                let emoji = reaction.map_or_else(|| match content {
                    "LAUGH" => "😄",
                    "ROCKET" => "🚀",
                    "THUMBS_DOWN" => "👎",
                    "CONFUSED" => "😕",
                    _ => "",
                }, github::Reaction::emoji);
                let id = format!("github-react-{section}-{index}-{content}");
                let pill = div().id(gpui::SharedString::from(id.clone()))
                    .flex().items_center().gap(theme::SP_1).rounded(theme::R_FULL)
                    .border_1().border_color(rgb(theme.line)).px(theme::SP_1_5)
                    .text_size(theme::TEXT_MICRO).text_color(rgb(theme.fg[1]))
                    .debug_selector(move || id.clone())
                    .child(emoji.to_owned()).child(group.users.total_count.to_string());
                row = if let (Some(reaction), Some(subject), Some(cx)) = (reaction, subject.as_ref(), react.as_deref_mut()) {
                    let subject = subject.clone();
                    row.child(pill.cursor_pointer().hover(|pill| pill.bg(rgb(theme.bg[2])))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.react_to(subject.clone(), reaction, cx);
                        })))
                } else {
                    row.child(pill)
                };
            }
            if let (Some(subject), Some(cx)) = (subject, react.as_deref_mut()) {
                let menu_button = ui::icon_button(
                    gpui::SharedString::from(format!("github-react-add-{section}-{index}")),
                    Icon::SmilePlus,
                    "リアクション",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                ).debug_selector(|| format!("github-react-add-{section}-{index}"))
                    .relative()
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        let menu_key = key.clone();
                        root.github.reaction_menu = (root.github.reaction_menu.as_deref() != Some(menu_key.as_str())).then_some(menu_key);
                        cx.notify();
                    }));
                let menu_button = menu_button.when(menu_open, |button| button.child(ui::trigger_popover(
                    gpui::Corner::TopRight,
                    ui::popover_surface(theme).id(gpui::SharedString::from(format!("github-react-menu-{section}-{index}")))
                        .p(theme::SP_1).flex().items_center().gap(theme::SP_1)
                        .children(github::Reaction::ALL.into_iter().enumerate().map(|(n, reaction)| {
                            let subject = subject.clone();
                            let id = format!("github-react-menu-{section}-{index}-{n}");
                            let emoji = reaction.emoji();
                            div().id(gpui::SharedString::from(id.clone())).debug_selector(move || id.clone())
                                .cursor_pointer().rounded(theme::R_SM).px(theme::SP_1_5).py(theme::SP_1)
                                .text_size(theme::TEXT_SM).hover(|item| item.bg(rgb(theme.bg[2])))
                                .child(emoji.to_owned())
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    root.github.reaction_menu = None;
                                    root.react_to(subject.clone(), reaction, cx);
                                }))
                        })),
                    None,
                )));
                row = row.child(menu_button);
            }
            card.child(row)
        })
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
mod tests {
    use super::*;

    fn ci_fix_detail() -> github::PullDetail {
        let mut detail: github::PullDetail = serde_json::from_str(r#"{
          "number":42,"title":"CI を直す","headRefName":"main","isCrossRepository":false,
          "url":"https://github.com/example/project/pull/42","body":"","state":"OPEN",
          "statusCheckRollup":[
            {"name":"成功チェック","status":"COMPLETED","conclusion":"SUCCESS"},
            {"name":"ビルド失敗","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://example.org/ci"},
            {"name":"選ばない失敗","status":"COMPLETED","conclusion":"FAILURE"}
          ],
          "comments":[{"body":"普通のコメント"}],
          "reviews":[{"id":"review-1","author":{"login":"reviewer"},"body":"全体の指摘"},{"body":" "}]
        }"#).unwrap();
        detail.inline = Some(Ok(vec![Comment {
            rest_node_id: Some("inline-1".into()),
            author: Some(github::User { login: "reviewer".into() }),
            path: Some("src/lib.rs".into()), line: Some(12), body: "行の指摘".into(),
            ..Default::default()
        }]));
        detail
    }

    fn seed_ci_fix_panel(root: &mut RootView, detail: github::PullDetail) -> Repository {
        let project = root.github_project().unwrap();
        let repo = Repository {
            project: project.clone(),
            host: GitHost::GitHub,
            slug: "github.com/example/project".into(),
            branch: Some("main".into()),
        };
        root.github.source = Some(project.clone());
        root.github.fallback = root.terminal_project().ok().filter(|workspace| workspace != &project);
        root.github.repository.data = Some(repo.clone());
        root.github.discovery.busy = true;
        let number = detail.pull.number;
        let cache = root.github.cache.entry(RepoKey::from(&repo)).or_default();
        for (query, data) in [(Query::Pull(number), Some(Data::Pull(detail))), (Query::Pulls(PullFilter::Open), None), (Query::BranchPull("main".into()), None)] {
            cache.insert(query, Cached { data, refresh: Refresh { busy: true, ..Default::default() }, ..Default::default() });
        }
        root.show_panel_tab(PanelTab::Pull);
        root.github.detail = Some(Query::Pull(number));
        repo
    }

    fn pull_panel_test_root(cwd: &std::path::Path) -> RootView {
        let mut session = super::super::tests::session("pull-thread", "PR", hisyocode_core::session::TurnStatus::Completed);
        session.cwd = Some(cwd.to_owned());
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root
    }

    #[gpui::test]
    fn a_failed_read_keeps_the_open_pull_and_its_draft(cx: &mut gpui::TestAppContext) {
        let cwd = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = pull_panel_test_root(cwd.path());
            seed_ci_fix_panel(&mut root, ci_fix_detail());
            root.github.compose = Some(Compose::PullLabels(42));
            root.github.set_draft("compose", "書きかけ".into());
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
        view.update(cx, |root, _| {
            let repo = root.github.repo().unwrap().clone();
            assert!(root.github.accept_repository(Err("失敗".into())));
            assert!(!root.github.accept_repository(Err("失敗".into())));
            assert_eq!(root.github.repo(), Some(&repo));
            assert_eq!(root.github.detail, Some(Query::Pull(42)));
            assert_eq!(root.github.compose, Some(Compose::PullLabels(42)));
            assert_eq!(root.github.draft("compose"), "書きかけ");
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("github-repository-error").is_some());
        view.update(cx, |root, cx| {
            // 読み直しを始めただけでは、前の失敗の表示を消さない。
            let (repo, query) = (root.github.repo().unwrap().clone(), Query::Pull(42));
            let cached = root.github.cache.get_mut(&RepoKey::from(&repo)).unwrap().get_mut(&query).unwrap();
            cached.refresh = Refresh::default();
            cached.error = Some("失敗".into());
            root.fetch_github(&repo, query.clone(), cx.background_executor().now(), true, cx);
            let cached = root.github.cached(&query).unwrap();
            assert!(cached.refresh.busy);
            assert_eq!(cached.error.as_deref(), Some("失敗"));

            assert!(root.github.accept_repository(Ok(repo.clone())));
            assert_eq!(root.github.draft("compose"), "書きかけ");
            root.github.accept_repository(Ok(Repository { slug: "github.com/example/other".into(), ..repo }));
            assert!(root.github.detail.is_none() && root.github.compose.is_none());
        });
    }

    #[gpui::test]
    fn github_pull_filter_switches_lists_without_leaking_the_branch_pr(cx: &mut gpui::TestAppContext) {
        let cwd = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = pull_panel_test_root(cwd.path());
            let repo = seed_ci_fix_panel(&mut root, ci_fix_detail());
            root.github.detail = None;
            let cache = root.github.cache.get_mut(&RepoKey::from(&repo)).unwrap();
            let cached_pull = |number: u64, branch: &str| {
                let mut pr = ci_fix_detail().pull;
                pr.number = number;
                pr.head_ref_name = branch.into();
                Cached {
                    refresh: Refresh { busy: true, ..Default::default() },
                    data: Some(Data::Pulls(vec![pr])),
                    ..Default::default()
                }
            };
            cache.insert(Query::BranchPull("main".into()), cached_pull(42, "main"));
            for (index, (filter, _)) in PULL_FILTERS.into_iter().enumerate() {
                cache.insert(Query::Pulls(filter), cached_pull(50 + index as u64, "topic"));
            }
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        draw(cx);
        for (filter, selector, row) in [
            (PullFilter::Open, "github-pull-filter-Open", "github-pr-50"),
            (PullFilter::ReviewRequested, "github-pull-filter-ReviewRequested", "github-pr-51"),
            (PullFilter::Mine, "github-pull-filter-Mine", "github-pr-52"),
            (PullFilter::Open, "github-pull-filter-Open", "github-pr-50"),
        ] {
            let button = cx.debug_bounds(selector).expect(selector).center();
            cx.simulate_click(button, gpui::Modifiers::default());
            draw(cx);
            view.read_with(cx, |root, _| {
                let query = root.github.list_query(PanelTab::Pull);
                assert_eq!(query, Query::Pulls(filter));
                assert_eq!(root.github.shown.as_ref(), Some(&query));
                let Some(Data::Pulls(pulls)) = root.github.cached(&query).unwrap().data.as_ref() else {
                    panic!("missing pull list");
                };
                let pinned = root.github.pinned_pull(root.github.repo().unwrap(), pulls);
                assert_eq!(pinned.map(|pr| pr.number), (filter == PullFilter::Open).then_some(42));
            });
            assert!(cx.debug_bounds(row).is_some(), "{row}");
        }
    }

    #[gpui::test]
    fn github_stack_filter_renders_dependency_order_and_conflict(cx: &mut gpui::TestAppContext) {
        let cwd = tempfile::tempdir().unwrap();
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut root = pull_panel_test_root(cwd.path());
            seed_stack_panel(&mut root);
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let filter = cx.debug_bounds("github-pull-filter-Stack").unwrap().center();
        cx.simulate_click(filter, gpui::Modifiers::default());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let parent = cx.debug_bounds("github-stack-pr-10").unwrap().origin;
        let child = cx.debug_bounds("github-stack-pr-11").unwrap().origin;
        let grandchild = cx.debug_bounds("github-stack-pr-12").unwrap().origin;
        assert!(parent.y < child.y && child.y < grandchild.y);
        assert!(parent.x < child.x && child.x < grandchild.x);
        assert!(cx.debug_bounds("github-stack-checks-11").is_some());
        assert!(cx.debug_bounds("github-stack-conflict-11").is_some());
        assert!(cx.debug_bounds("github-stack-conflict-10").is_none());
    }

    #[gpui::test]
    fn github_stack_confirms_order_and_keeps_conflict_results_after_switch(cx: &mut gpui::TestAppContext) {
        let cwd = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = |id: &str| {
                let mut session = super::super::tests::session(id, "PR", hisyocode_core::session::TurnStatus::Completed);
                session.cwd = Some(cwd.path().to_owned());
                session
            };
            let mut root = RootView::with_sessions(vec![session("first"), session("second")]);
            root.list.select(0);
            seed_stack_panel(&mut root);
            root.github.pull_filter = PullFilter::Stack;
            root.github.shown = Some(Query::Pulls(PullFilter::Stack));
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let click = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let point = cx.debug_bounds(selector).unwrap_or_else(|| panic!("missing {selector}")).center();
            cx.simulate_click(point, gpui::Modifiers::default());
        };
        let assert_confirm = |root: &mut RootView, command, detail: &str| {
            let pending = root.pending_confirm.as_ref().unwrap();
            assert_eq!(pending.command, command);
            assert!(pending.detail.contains("github.com/example/project"));
            assert!(pending.detail.contains("1. #10 Parent\n2. #11 Child\n3. #12 Grandchild"));
            assert!(pending.detail.contains(detail));
            root.handle_key("enter").unwrap();
            assert!(root.pending_confirm.is_some());
            assert!(root.github.stack_jobs.is_empty());
        };

        draw(cx);
        click(cx, "github-stack-rebase-10");
        view.update(cx, |root, _| {
            assert_confirm(root, STACK_REBASE_CONFIRM, "--force-with-lease");
            let current = root.displayed_key().unwrap();
            let other = root.list.sessions.iter().map(super::super::ThreadKey::of).find(|key| *key != current).unwrap();
            root.select_key(&other);
            assert!(root.pending_confirm.is_none());
            assert!(root.github.stack_confirm.is_none());
        });
        draw(cx);

        click(cx, "github-stack-method-10-Squash");
        draw(cx);
        click(cx, "github-stack-merge-10");
        view.update(cx, |root, _| assert_confirm(root, STACK_MERGE_CONFIRM, "スカッシュ"));
        draw(cx);
        click(cx, "confirm-no");
        draw(cx);
        click(cx, "github-stack-rebase-10");
        draw(cx);
        click(cx, "confirm-yes");
        draw(cx);
        assert!(cx.debug_bounds("github-stack-busy").is_some());
        view.update(cx, |root, cx| {
            let request = root.github.stack_jobs.pop().unwrap();
            let key = RepoKey::from(&request.repo);
            assert!(root.github.stack_busy.contains_key(&key));
            root.github.stack_confirm = Some(StackRequest {
                repo: request.repo.clone(), stack: request.stack.clone(),
                command: request.command, revision: request.revision,
            });
            assert_eq!(root.confirm_github_stack(), Err("このリポジトリのスタック操作を実行中です".into()));
            assert!(root.github.stack_jobs.is_empty());
            let current = root.displayed_key().unwrap();
            let other = root.list.sessions.iter().map(super::super::ThreadKey::of).find(|key| *key != current).unwrap();
            root.select_key(&other);
            assert!(root.github.stack_busy.contains_key(&key));
            let steps = request.stack.nodes.iter().zip([
                StackStepStatus::Rebased,
                StackStepStatus::Conflict { files: vec!["src/conflict.rs".into()], message: "ベースブランチと競合しています".into() },
                StackStepStatus::Skipped("前の PR で競合したため中止しました".into()),
            ]).map(|(node, status)| pr_open::StackStepOutcome {
                number: node.pr.number, title: node.pr.title.clone(), status,
            }).collect();
            root.finish_github_stack(request, Ok(StackRunReport { action: StackAction::Rebase, steps, cleanup_error: None }));
            assert!(!root.github.stack_busy.contains_key(&key));
            assert!(root.last_error.as_ref().unwrap().contains("PR #11  競合で停止しました"));
            assert!(root.github.cache[&key][&Query::Pulls(PullFilter::Stack)].refresh.started.is_none());
            assert!(root.github.cache[&key][&Query::Pull(11)].refresh.started.is_none());
            cx.notify();
        });
        draw(cx);
        for selector in ["github-stack-result-10", "github-stack-result-11", "github-stack-result-12", "github-stack-conflict-file-11-0"] {
            assert!(cx.debug_bounds(selector).is_some(), "{selector}");
        }

        // Completed or retargeted PRs can disappear from a refreshed open list.
        view.update(cx, |root, cx| {
            let key = RepoKey::from(root.github.repo().unwrap());
            root.github.cache.get_mut(&key).unwrap().get_mut(&Query::Pulls(PullFilter::Stack)).unwrap()
                .data = Some(Data::Pulls(Vec::new()));
            cx.notify();
        });
        draw(cx);
        // GPUI retains old debug bounds, so look for the newly rendered history card.
        assert!(cx.debug_bounds("github-stack-history-10").is_some());
        assert!(cx.debug_bounds("github-stack-result-11").is_some());
    }

    fn seed_stack_panel(root: &mut RootView) {
        let repo = seed_ci_fix_panel(root, ci_fix_detail());
        root.github.detail = None;
        let pull = |number, title: &str, head: &str, base: &str| {
            let mut pr = ci_fix_detail().pull;
            pr.number = number;
            pr.title = title.into();
            pr.head_ref_name = head.into();
            pr.base_ref_name = base.into();
            pr.head_ref_oid = format!("sha-{number}");
            pr
        };
        let mut child = pull(11, "Child", "child", "parent");
        child.merge_state_status = "DIRTY".into();
        child.is_draft = true;
        let cache = root.github.cache.get_mut(&RepoKey::from(&repo)).unwrap();
        cache.insert(Query::Pulls(PullFilter::Stack), Cached {
            refresh: Refresh { started: Some(Instant::now()), busy: true },
            data: Some(Data::Pulls(vec![pull(12, "Grandchild", "grandchild", "child"), child,
                pull(10, "Parent", "parent", "main")])),
            ..Default::default()
        });
        cache.insert(Query::Pull(11), Cached {
            refresh: Refresh { started: Some(Instant::now()), busy: true },
            ..Default::default()
        });
    }

    #[gpui::test]
    fn github_pull_thread_opens_main_checkout_with_excerpt(cx: &mut gpui::TestAppContext) {
        let cwd = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").current_dir(cwd.path()).args(args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            output.stdout
        };
        git(&["init", "-qb", "main"]);
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.com", "commit", "-q", "--allow-empty", "-m", "initial"]);
        git(&["worktree", "add", "-qb", "topic", "linked"]);
        let linked = cwd.path().join("linked");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = pull_panel_test_root(&linked);
            let mut detail = ci_fix_detail();
            detail.pull.head_ref_name = "topic".into();
            detail.body = format!("{}末尾", "あ".repeat(1200));
            seed_ci_fix_panel(&mut root, detail);
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let button = cx.debug_bounds("github-pr-thread").unwrap().center();
        cx.simulate_click(button, gpui::Modifiers::default());
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert!(root.last_error.is_none(), "{:?}", root.last_error);
            assert!(root.new_thread.open);
            assert_eq!(std::fs::canonicalize(&root.new_thread.cwd).unwrap(), std::fs::canonicalize(cwd.path()).unwrap());
            assert_eq!(root.new_thread.worktree, Some(false));
            assert!(root.composer.draft.starts_with("PR #42 CI を直す\nhttps://github.com/example/project/pull/42\nブランチ: topic\n\n"));
            assert!(root.composer.draft.ends_with(&format!("{}…", "あ".repeat(1200))));
        });
        let worktrees = git(&["worktree", "list", "--porcelain"]);
        assert_eq!(String::from_utf8_lossy(&worktrees).lines().filter(|line| line.starts_with("worktree ")).count(), 2);
    }

    #[gpui::test]
    fn github_pull_edit_keeps_cache_and_protects_a_newer_form(cx: &mut gpui::TestAppContext) {
        let cwd = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, cx| {
            let mut root = pull_panel_test_root(cwd.path());
            let repo = seed_ci_fix_panel(&mut root, ci_fix_detail());
            let now = cx.background_executor().now();
            let cache = root.github.cache.get_mut(&RepoKey::from(&repo)).unwrap();
            cache.get_mut(&Query::Pull(42)).unwrap().refresh.started = Some(now);
            for (filter, _) in PULL_FILTERS {
                cache.insert(Query::Pulls(filter), Cached {
                    refresh: Refresh { started: Some(now), busy: true },
                    data: Some(Data::Pulls(vec![ci_fix_detail().pull])),
                    ..Default::default()
                });
            }
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            let button = cx.debug_bounds(selector).expect(selector).center();
            cx.simulate_click(button, gpui::Modifiers::default());
            cx.run_until_parked();
        };
        click(cx, "github-pr-reviewers");
        cx.simulate_input("alice, -bob");
        let reviewer_revision = view.read_with(cx, |root, _| {
            assert_eq!(root.github.compose, Some(Compose::PullReviewers(42)));
            assert_eq!(root.github.draft("compose"), "alice, -bob");
            root.github_compose_revision()
        });
        click(cx, "github-pr-labels");
        cx.simulate_input("bug, -old");
        view.update(cx, |root, cx| {
            let key = (RepoKey::from(root.github.repo().unwrap()), 42);
            root.finish_pull_edit(key.clone(), reviewer_revision, "alice, -bob", "レビュアーを更新しました", Ok(()));
            assert_eq!(root.github.compose, Some(Compose::PullLabels(42)));
            assert_eq!(root.github.draft("compose"), "bug, -old");
            for query in PULL_FILTERS.map(|(filter, _)| Query::Pulls(filter)).into_iter().chain([Query::Pull(42)]) {
                let cached = root.github.cached(&query).unwrap();
                assert!(cached.refresh.started.is_none());
                assert!(cached.data.is_some());
            }
            let revision = root.github_compose_revision();
            root.finish_pull_edit(key.clone(), revision, "bug, -old", "ラベルを更新しました", Err("保存できませんでした".into()));
            assert_eq!(root.last_error.as_deref(), Some("保存できませんでした"));
            assert_eq!(root.github.draft("compose"), "bug, -old");
            root.finish_pull_edit(key, revision, "bug, -old", "ラベルを更新しました", Ok(()));
            assert!(root.last_error.is_none());
            assert_eq!(root.fill.status.as_deref(), Some("ラベルを更新しました"));
            assert_eq!(root.focus, Focus::Composer);
            assert!(root.github.compose.is_none());
            root.github.compose = Some(Compose::PullReviewers(42));
            root.github.set_draft("compose", "lucy".into());
            let stale_revision = root.github_compose_revision();
            root.show_github_detail(Query::PullDiff(42), cx);
            root.github.compose = Some(Compose::PullLabels(43));
            root.github.set_draft("compose", "new screen draft".into());
            root.finish_pull_edit((RepoKey::from(root.github.repo().unwrap()), 42), stale_revision, "lucy", "更新しました", Err("画面移動後の保存失敗".into()));
            assert_eq!(root.last_error.as_deref(), Some("画面移動後の保存失敗"));
            assert_eq!(root.github.draft("compose"), "new screen draft");
            root.github.clear_compose();
            root.github.compose = Some(Compose::PullLabels(42));
            root.github.set_draft("compose", "ready".into());
            root.reset_github_fix_owner();
            assert!(root.github.compose.is_none());
            assert!(root.github.draft("compose").is_empty());
        });
    }

    #[gpui::test]
    fn selected_ci_and_review_fixes_insert_send_and_discard_after_thread_switch(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind};
        use hisyocode_core::session::{AgentKind, TurnStatus};
        let cwd = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.term_base = Some(cwd.path().to_owned());
            root.live = super::super::LivePanel::fake(FakeScript::new("github-ci-fix"));
            root.live.cwd = cwd.path().display().to_string();
            let id = root.live.start().unwrap();
            let mut first = super::super::tests::session(&id.0, "CI 修正", TurnStatus::Completed);
            first.cwd = Some(cwd.path().to_owned());
            first.agent = AgentKind::Other("fake".into());
            let mut second = super::super::tests::session("other", "別の会話", TurnStatus::Completed);
            second.cwd = first.cwd.clone();
            root.list = super::super::SessionList::new(vec![first, second]);
            root.list.select(0);
            root.composer.set_draft("既存の下書き");
            seed_ci_fix_panel(&mut root, ci_fix_detail());
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
        let click = |cx: &mut gpui::VisualTestContext, id: &'static str| {
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            let point = cx.debug_bounds(id).unwrap_or_else(|| panic!("missing {id}")).center();
            cx.simulate_click(point, gpui::Modifiers::default());
            cx.run_until_parked();
        };
        click(cx, "github-check-select-0");
        click(cx, "github-review-select-1");
        click(cx, "github-review-select-3");
        click(cx, "github-fix-insert");
        let prompt = view.read_with(cx, |root, _| {
            let text = root.composer.draft.strip_prefix("既存の下書き\n\n").unwrap();
            for expected in ["PR #42", "ビルド失敗", "https://example.org/ci", "全体の指摘", "src/lib.rs:12", "行の指摘"] {
                assert!(text.contains(expected), "{text}");
            }
            for omitted in ["選ばない失敗", "成功チェック", "普通のコメント"] {
                assert!(!text.contains(omitted), "{text}");
            }
            assert_eq!(root.focus, Focus::Composer);
            text.to_owned()
        });
        let (sent, received) = std::sync::mpsc::channel();
        let (supervisor, subscription, thread) = view.read_with(cx, |root, _| {
            let supervisor = root.live.supervisor_handle().unwrap();
            let subscription = supervisor.subscribe(std::sync::Arc::new(move |event| {
                if let AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } = &event.event {
                    sent.send((event.thread_id.0.clone(), text.clone())).unwrap();
                }
            }));
            (supervisor, subscription, root.list.selected_session().unwrap().id.0.clone())
        });
        view.update(cx, |root, _| {
            let key = root.selected_key().unwrap();
            root.turn_options.insert(key, hisyocode_core::agent::TurnOptions {
                model: Some("unsupported".into()), ..Default::default()
            });
        });
        click(cx, "github-fix-send");
        view.update(cx, |root, _| {
            assert!(root.last_error.is_some());
            assert_eq!(root.github.fix_selection.values().next().unwrap().checks.len(), 1);
            assert!(received.try_recv().is_err());
            root.turn_options.clear();
        });
        click(cx, "github-fix-send");
        assert_eq!(received.recv_timeout(Duration::from_secs(4)).unwrap(), (thread, prompt.clone()));
        view.update(cx, |root, cx| {
            assert_eq!(root.composer.draft, format!("既存の下書き\n\n{prompt}"));
            let repo = root.github.repo().unwrap().clone();
            let key = (RepoKey::from(&repo), 42);
            let selection = root.github.fix_selection.get_mut(&key).unwrap();
            assert!(selection.checks.is_empty() && selection.reviews.is_empty());
            selection.reviews.insert("id:review-1".into());
            root.start_pull_fix(key, false, cx);
            assert!(root.github.fix_busy);
            let other = root.list.sessions.iter().find(|session| session.id.0 == "other").unwrap();
            root.select_key(&super::super::ThreadKey::of(other));
            root.composer.set_draft("別の下書き");
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "別の下書き");
            assert!(!root.github.fix_busy);
        });
        assert!(received.try_recv().is_err());
        supervisor.unsubscribe(subscription);
    }

    #[gpui::test]
    fn auto_merge_pending_confirmation_and_result_follow_pr_state(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::session::TurnStatus;
        let cwd = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = |id: &str| {
                let mut row = super::super::tests::session(id, "PR", TurnStatus::Completed);
                row.cwd = Some(cwd.path().to_owned());
                row
            };
            let mut root = RootView::with_sessions(vec![session("first"), session("second")]);
            root.list.select(0);
            seed_ci_fix_panel(&mut root, ci_fix_detail());
            root
        });
        cx.simulate_resize(gpui::size(px(1600.), px(1350.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let enable = cx.debug_bounds("github-auto-merge-enable").unwrap().center();
        cx.simulate_click(enable, gpui::Modifiers::default());
        view.update(cx, |root, _| {
            assert_eq!(root.pending_confirm.as_ref().unwrap().command, AUTO_MERGE_CONFIRM);
            root.handle_key("enter").unwrap();
            assert!(root.pending_confirm.is_some());
            assert!(!root.remote_busy);
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let cancel = cx.debug_bounds("confirm-no").unwrap().center();
        cx.simulate_click(cancel, gpui::Modifiers::default());
        assert!(view.read_with(cx, |root, _| root.pending_confirm.is_none()));
        cx.simulate_click(enable, gpui::Modifiers::default());
        view.update(cx, |root, _| {
            assert!(root.pending_confirm.is_some());
            let current = root.displayed_key().unwrap();
            let other = root.list.sessions.iter().map(super::super::ThreadKey::of).find(|key| *key != current).unwrap();
            root.select_key(&other);
            assert!(root.pending_confirm.is_none());
            let key = (RepoKey::from(root.github.repo().unwrap()), 42);
            let mut detail = ci_fix_detail();
            detail.pull.auto_merge = Some(github::AutoMergeRequest {
                merge_method: "SQUASH".into(), enabled_at: None, enabled_by: None,
            });
            let repo_key = RepoKey::from(root.github.repo().unwrap());
            assert_eq!(root.github.observe_auto_merge(key.clone(), &detail.pull, false), None);
            assert!(!root.github.auto_merge_tracked.contains_key(&key));
            assert!(root.github.auto_merge_watching(&repo_key).is_empty());
            assert_eq!(root.github.observe_auto_merge(key.clone(), &detail.pull, true), None);
            assert_eq!(root.github.auto_merge_watching(&repo_key), [42]);
            let waiting = root.github.auto_merge_status(&key, &detail).unwrap();
            assert_eq!(waiting.state, AutoMergeState::Waiting);
            assert_eq!(waiting.conditions, ["失敗したチェック 2 件"]);
            detail.pull.auto_merge = None;
            detail.pull.state = "MERGED".into();
            assert_eq!(root.github.observe_auto_merge(key.clone(), &detail.pull, true), Some("PR #42 を自動マージでマージしました".into()));
            assert!(root.github.auto_merge_watching(&repo_key).is_empty());
            assert_eq!(root.github.observe_auto_merge(key.clone(), &detail.pull, true), None);
            let merged = root.github.auto_merge_status(&key, &detail).unwrap();
            assert_eq!((merged.method_label.as_str(), merged.state), ("スカッシュ", AutoMergeState::Merged));

            let configured_key = (repo_key.clone(), 43);
            root.github.track_auto_merge(configured_key.clone(), "リベース".into());
            assert_eq!(root.github.auto_merge_watching(&repo_key), [43]);
            let mut closed = ci_fix_detail().pull;
            closed.number = 43;
            closed.state = "CLOSED".into();
            assert_eq!(root.github.observe_auto_merge(configured_key, &closed, false), Some("PR #43 は自動マージ前にクローズされました".into()));
            assert!(root.github.auto_merge_watching(&repo_key).is_empty());
        });
    }

    #[test]
    fn activity_sorts_created_comment_and_commit_by_time() {
        let detail = github::PullDetail {
            pull: Pull {
                number: 1, title: "PR".into(), head_ref_name: "main".into(), head_ref_oid: String::new(), author: None,
                review_decision: None, checks: Vec::new(), url: String::new(),
                is_cross_repository: false, is_draft: false, updated_at: String::new(),
                additions: 0, deletions: 0, changed_files: 0, base_ref_name: String::new(), state: String::new(),
                auto_merge: None, merge_state_status: String::new(), mergeable: String::new(), merged_at: None,
            },
            body: String::new(),
            comments: vec![Comment { created_at: Some("2026-01-01T12:00:00Z".into()), ..Default::default() }],
            reviews: Vec::new(),
            created_at: "2026-01-01T00:00:00Z".into(),
            labels: Vec::new(), review_requests: Vec::new(), latest_reviews: Vec::new(),
            commits: vec![github::Commit { committed_date: "2026-01-02T00:00:00Z".into(), ..Default::default() }],
            inline: None,
        };
        let items = activity(&detail);
        assert!(matches!(items[0], Activity::Created));
        assert!(matches!(items[1], Activity::Comment(_, _)));
        assert!(matches!(items[2], Activity::Commit(_)));
    }

    #[test]
    fn pull_number_in_repo_matches_github_and_gitlab_merge_requests() {
        let project = ProjectDirectory {
            cwd: std::path::PathBuf::from("/project"),
            location: Location::Native,
        };
        let github_repo = Repository {
            project: project.clone(),
            host: GitHost::GitHub,
            slug: "github.com/coil398/hisyocode".into(),
            branch: None,
        };
        assert_eq!(
            pull_number_in_repo(
                &github_repo,
                "https://github.com/coil398/hisyocode/pull/20"
            ),
            Some(20)
        );
        assert_eq!(
            pull_number_in_repo(
                &github_repo,
                "https://GitHub.com/Coil398/Hisyocode/pull/20/files#diff"
            ),
            Some(20)
        );
        assert_eq!(
            pull_number_in_repo(
                &github_repo,
                "https://github.com/coil398/hisyocode/pull/20?x=1"
            ),
            Some(20)
        );
        assert_eq!(
            pull_number_in_repo(&github_repo, "https://github.com/other/repo/pull/20"),
            None
        );
        assert_eq!(
            pull_number_in_repo(
                &github_repo,
                "https://github.com/coil398/hisyocode/issues/20"
            ),
            None
        );
        assert_eq!(
            pull_number_in_repo(
                &github_repo,
                "https://github.com/coil398/hisyocode/pull/20abc"
            ),
            None
        );
        let gitlab_repo = Repository {
            project,
            host: GitHost::GitLab,
            slug: "gitlab.com/g/p".into(),
            branch: None,
        };
        assert_eq!(
            pull_number_in_repo(
                &gitlab_repo,
                "https://gitlab.com/g/p/-/merge_requests/7"
            ),
            Some(7)
        );
    }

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
    fn github_markdown_converts_html_blocks_and_inline_html() {
        let source = "Bumps [astral-sh/setup-uv](https://github.com/astral-sh/setup-uv) from 10.3.0 to 10.4.0.\n\n<details>\n<summary>Release notes</summary>\n<p><em>Sourced from <a href=\"https://github.com/astral-sh/setup-uv/releases\">astral-sh/setup-uv's releases</a>.</em></p>\n<blockquote>\n<h2>v10.4.0 New input <code>require-checksums</code></h2>\n<h2>Bug fixes</h2>\n<ul>\n<li>fix: resolve partial PEP 440 specifiers <a href=\"https://redirect.github.com/astral-sh/setup-uv/issues/1128\">#1128</a></li>\n</ul>\n</blockquote>\n</details>\n\n- ordinary Markdown list";
        let markdown = html_to_markdown(source);
        let document = crate::transcript_markdown::parse(&markdown);

        for tag in ["<details>", "<p>", "<h2>", "<li>", "<a href", "<code>"] {
            assert!(!document.plain.contains(tag), "unexpected {tag} in plain text");
        }
        for text in ["v10.4.0", "Bug fixes", "require-checksums", "#1128"] {
            assert!(document.plain.contains(text), "missing {text} in plain text");
        }
        fn contains_heading(blocks: &[crate::transcript_markdown::Block], title: &str) -> bool {
            blocks.iter().any(|block| match block {
                crate::transcript_markdown::Block::Text { heading, lines } => {
                    *heading > 0 && lines.iter().any(|line| line.text.contains(title))
                }
                crate::transcript_markdown::Block::Quote(blocks) => contains_heading(blocks, title),
                crate::transcript_markdown::Block::List(items) => items
                    .iter()
                    .any(|item| contains_heading(&item.blocks, title)),
                _ => false,
            })
        }
        fn contains_list(blocks: &[crate::transcript_markdown::Block]) -> bool {
            blocks.iter().any(|block| match block {
                crate::transcript_markdown::Block::List(_) => true,
                crate::transcript_markdown::Block::Quote(blocks) => contains_list(blocks),
                _ => false,
            })
        }
        assert!(contains_heading(&document.blocks, "Bug fixes"));
        assert!(contains_list(&document.blocks));

        for break_tag in ["<br>", "<br/>", "<br />", "<BR>"] {
            let inline = crate::transcript_markdown::parse(&html_to_markdown(&format!(
                "a{break_tag}b"
            )));
            assert!(
                inline.plain.contains("a\nb"),
                "expected hard break for {break_tag}: {:?}",
                inline.plain
            );
        }
        let inline = crate::transcript_markdown::parse(&html_to_markdown(
            "<img src=\"https://example.com/x.png\" alt=\"shot\">",
        ));
        assert!(contains_image(&inline.blocks));

        fn contains_image(blocks: &[crate::transcript_markdown::Block]) -> bool {
            blocks.iter().any(|block| match block {
                crate::transcript_markdown::Block::Images(images) => !images.is_empty(),
                crate::transcript_markdown::Block::Quote(blocks) => contains_image(blocks),
                crate::transcript_markdown::Block::List(items) => items
                    .iter()
                    .any(|item| contains_image(&item.blocks)),
                _ => false,
            })
        }

        let code = "`<div>`\n\n```html\n<div>literal</div>\n```";
        assert_eq!(html_to_markdown(code), code);
    }

    #[test]
    fn line_highlights_are_ordered_disjoint_and_on_character_boundaries() {
        let doc = crate::transcript_markdown::parse("**[`foo`](https://example.com)**");
        let crate::transcript_markdown::Block::Text { lines, .. } = &doc.blocks[0] else {
            panic!("expected text block");
        };
        let line = &lines[0];
        let highlights = line_highlights(line, Theme::DARK);
        assert!(!highlights.is_empty());
        for (index, (range, _)) in highlights.iter().enumerate() {
            assert!(line.text.is_char_boundary(range.start));
            assert!(line.text.is_char_boundary(range.end));
            if index > 0 {
                assert!(highlights[index - 1].0.end <= range.start);
            }
        }
    }

    #[test]
    fn relative_times_have_a_readable_label_and_full_tooltip() {
        let now = github::timestamp_ms("2026-11-30T08:30:00Z").unwrap();
        let (label, tip) = relative_time_label("2026-11-30T07:30:57Z", now).unwrap();
        assert_eq!(label, "59 分前");
        assert_eq!(tip, "2026-11-30 07:30:57 UTC");
        assert_eq!(
            relative_time_label("2026-11-30T07:29:57Z", now).unwrap().0,
            "1 時間前"
        );
        assert!(relative_time_label(" ", now).is_none());
        assert_eq!(
            relative_time_label("unparseable", now).unwrap(),
            ("unparseable".into(), "unparseable".into())
        );
    }

    #[test]
    fn github_panel_uses_theme_tokens_and_has_no_decorative_border_or_text_glyphs() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let sources: Vec<_> = crate::test_sources::production(&src).into_iter()
            .filter(|source| source.path.strip_prefix(&src).unwrap().to_string_lossy().contains("github_panel"))
            .collect();
        assert!(!sources.is_empty());
        for banned in [
            [".", "border_l", "("].concat(),
            [".", "border_l_1", "("].concat(),
            [".", "border_l_2", "("].concat(),
            [".", "border_l_4", "("].concat(),
            ["linear_", "gradient"].concat(),
            [".", "shadow", "_"].concat(),
            ["rgb(", "0x"].concat(),
            "\u{2713}".to_owned(),
            "\u{2717}".to_owned(),
            "\u{2022}".to_owned(),
        ] {
            for source in &sources {
                assert!(!source.text.contains(&banned), "unexpected {banned} in {}", source.path.display());
            }
        }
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
        let key = RepoKey {
            slug: "github.com/test/project".into(),
            distro: None,
        };
        for i in 0..=CACHE_ENTRIES {
            panel.cache.entry(key.clone()).or_default().insert(
                Query::Issue(i as u64),
                Cached {
                    refresh: Refresh {
                        busy: i == 0,
                        ..Refresh::default()
                    },
                    used: Some(now + Duration::from_secs(i as u64)),
                    ..Cached::default()
                },
            );
        }
        assert_eq!(panel.trim_cache(CACHE_ENTRIES), 1);
        let queries = &panel.cache[&key];
        assert_eq!(queries.len(), CACHE_ENTRIES);
        assert!(queries.contains_key(&Query::Issue(0)));
        assert!(!queries.contains_key(&Query::Issue(1)));
        assert!(queries.contains_key(&Query::Issue(CACHE_ENTRIES as u64)));
    }

    #[gpui::test]
    fn github_list_and_detail_views_render_cleanly_at_narrow_and_wide_widths(
        cx: &mut gpui::TestAppContext,
    ) {
        use crate::sidebar::now_ms;
        use hisyocode_core::session::TurnStatus;

        fn sample_pr() -> Pull {
            Pull {
                number: 18,
                head_ref_oid: "0123456789abcdef".into(),
                title: "右クリック対応".into(),
                head_ref_name: "main".into(),
                author: Some(github::User {
                    login: "bob".into(),
                }),
                review_decision: Some("CHANGES_REQUESTED".into()),
                checks: vec![
                    hisyocode_core::pr_open::Check {
                        name: "success".into(),
                        state: CheckState::Passed,
                        url: None,
                        run_id: None,
                    },
                    hisyocode_core::pr_open::Check {
                        name: "failure".into(),
                        state: CheckState::Failed,
                        url: None,
                        run_id: None,
                    },
                ],
                url: "https://github.com/coil398/hisyocode/pull/18".into(),
                is_cross_repository: false,
                is_draft: true,
                updated_at: "2026-11-29T10:00:00Z".into(),
                additions: 12,
                deletions: 4,
                changed_files: 2,
                base_ref_name: "main".into(),
                state: "OPEN".into(),
                auto_merge: None, merge_state_status: String::new(), mergeable: String::new(), merged_at: None,
            }
        }

        fn sample_comment(body: &str, path: Option<&str>) -> Comment {
            Comment {
                author: Some(github::User {
                    login: "reviewer".into(),
                }),
                body: body.into(),
                created_at: Some("2026-11-29T10:00:00Z".into()),
                path: path.map(str::to_owned),
                line: path.map(|_| 18),
                ..Default::default()
            }
        }

        let dir = std::env::temp_dir().join("hisyocode-gh-link-test");
        let draw =
            |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut session =
                crate::root::tests::session("gh-1", "GitHub 連携", TurnStatus::Completed);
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
            root.github.repository.data = Some(repo.clone());
            root.github.tab = Some(PanelTab::Issue);
            root.github.shown = Some(Query::Issues(IssueFilter::Open, String::new()));
            let key = RepoKey::from(&repo);
            let cache = root.github.cache.entry(key).or_default();
            cache.insert(
                Query::Issues(IssueFilter::Open, String::new()),
                Cached {
                    refresh: Refresh {
                        busy: true,
                        ..Refresh::default()
                    },
                    data: Some(Data::Issues(vec![github::Issue {
                        number: 42,
                        title: "リンクをドラッグする".into(),
                        labels: vec![github::Label { name: "bug".into() }],
                        author: Some(github::User {
                            login: "alice".into(),
                        }),
                        updated_at: "2026-11-29T10:00:00Z".into(),
                        url: "https://github.com/coil398/hisyocode/issues/42".into(),
                        state: "OPEN".into(),
                    }])),
                    error: None,
                    used: None,
                },
            );
            cache.insert(
                Query::Pulls(PullFilter::Open),
                Cached {
                    refresh: Refresh {
                        busy: true,
                        ..Refresh::default()
                    },
                    data: Some(Data::Pulls(vec![sample_pr()])),
                    error: None,
                    used: None,
                },
            );
            cache.insert(
                Query::BranchPull("main".into()),
                Cached {
                    refresh: Refresh {
                        busy: true,
                        ..Refresh::default()
                    },
                    data: Some(Data::Pulls(vec![sample_pr()])),
                    error: None,
                    used: None,
                },
            );
            root.sidebar.now_ms = now_ms();
            root.show_panel_tab(PanelTab::Issue);
            root
        });
        for width in [360., 1400.] {
            cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
            draw(cx);
            assert!(cx.debug_bounds("github-issue-42").is_some());
        }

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
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some("#42")
            );
        });

        right_click(cx, "github-issue-42");
        let copy_url = cx.debug_bounds("link-menu-copy").unwrap().center();
        cx.simulate_click(copy_url, gpui::Modifiers::default());
        draw(cx);
        cx.update(|_, cx| {
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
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
            assert_eq!(
                root.composer.draft,
                "https://github.com/coil398/hisyocode/issues/42"
            );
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
            if let Some(repo) = root.github.repository.data.as_mut() {
                repo.branch = Some("no-matching-pull".into());
            }
            root.show_panel_tab(PanelTab::Pull);
            root.github.tab = Some(PanelTab::Pull);
            root.github.shown = Some(Query::Pulls(PullFilter::Open));
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("github-pr-18").is_some());
        cx.simulate_resize(gpui::size(gpui::px(360.), gpui::px(760.)));
        draw(cx);
        assert!(cx.debug_bounds("github-pr-18").is_some());
        cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(760.)));
        draw(cx);
        assert!(cx.debug_bounds("github-pr-18").is_some());
        view.update(cx, |root, cx| {
            if let Some(repo) = root.github.repository.data.as_mut() {
                repo.branch = Some("main".into());
            }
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

        view.update(cx, |root, cx| {
            let key = RepoKey::from(root.github.repo().unwrap());
            let run = || Run {
                database_id: 7,
                workflow_name: "CI".into(),
                status: "completed".into(),
                conclusion: "success".into(),
                head_branch: "main".into(),
                event: "push".into(),
                created_at: "2026-11-29T10:00:00Z".into(),
                started_at: "2026-11-29T10:00:00Z".into(),
                updated_at: "2026-11-29T10:01:00Z".into(),
                url: "https://github.com/coil398/hisyocode/actions/runs/7".into(),
            };
            root.github.cache.entry(key.clone()).or_default().insert(
                Query::Runs(None),
                Cached {
                    refresh: Refresh {
                        busy: true,
                        ..Refresh::default()
                    },
                    data: Some(Data::Runs(vec![run()])),
                    ..Cached::default()
                },
            );
            root.github.cache.entry(key).or_default().insert(
                Query::Run(7),
                Cached {
                    refresh: Refresh {
                        busy: true,
                        ..Refresh::default()
                    },
                    data: Some(Data::Run(
                        github::RunDetail {
                            run: run(),
                            jobs: Vec::new(),
                        },
                        None,
                    )),
                    ..Cached::default()
                },
            );
            root.show_panel_tab(PanelTab::Actions);
            root.github.tab = Some(PanelTab::Actions);
            root.github.shown = Some(Query::Runs(None));
            cx.notify();
        });
        for width in [360., 1400.] {
            cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
            draw(cx);
            assert!(cx.debug_bounds("github-run-7").is_some());
        }
        view.update(cx, |root, cx| {
            root.github.detail = Some(Query::Run(7));
            cx.notify();
        });
        for width in [360., 1400.] {
            cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
            draw(cx);
            assert!(cx.debug_bounds("github-run-detail-7").is_some());
        }

        view.update(cx, |root, cx| {
            let key = RepoKey::from(root.github.repo().unwrap());
            root.github.cache.entry(key).or_default().insert(
                Query::Issue(42),
                Cached {
                    refresh: Refresh { busy: true, ..Refresh::default() },
                    data: Some(Data::Issue(github::IssueDetail {
                        number: 42,
                        title: "Markdown 詳細".into(),
                        url: "https://github.com/coil398/hisyocode/issues/42".into(),
                        body: "## 見出し\n\n```rust\nlet value = \"とても長い文字列をひとつの行に書いたコードブロックの例です。折り返さずに横へ動かして読みます。\";\n```\n\n> 引用\n\n| 数 | 説明長めの列 | 列3 | 列4 | 列5 | 列6 | 列7 | 列8 | 列9 | 列10 |\n| ---: | :--- | --- | --- | --- | --- | --- | --- | --- | --- |\n| 12 | **[`foo`](https://example.com)** | alpha | bravo | charlie | delta | echo | foxtrot | golf | hotel |".into(),
                        comments: vec![sample_comment("コメント本文", None)],
                        state: "OPEN".into(),
                        author: None,
                        updated_at: "2026-11-29T10:00:00Z".into(),
                        labels: vec![github::Label { name: "bug".into() }, github::Label { name: "ui".into() }],
                        assignees: Vec::new(),
                    })),
                    error: None,
                    used: None,
                },
            );
            root.show_panel_tab(PanelTab::Issue);
            root.github.tab = Some(PanelTab::Issue);
            root.github.detail = Some(Query::Issue(42));
            cx.notify();
        });
        for width in [360., 1400.] {
            cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
            draw(cx);
            assert!(cx.debug_bounds("github-issue-detail-42").is_some());
            if width == 360. {
                let scroll = cx.debug_bounds("github-markdown-table-scroll").unwrap();
                let grid = cx.debug_bounds("github-markdown-table-grid").unwrap();
                assert!(grid.size.width > scroll.size.width);
            }
        }
        cx.simulate_resize(gpui::size(gpui::px(1000.), gpui::px(760.)));
        for id in ["github-issue-body-1-scroll", "github-issue-body-3-scroll"] {
            crate::ui::scroll_tests::assert_scrolls_sideways(cx, id, 0);
        }
        let first_row_second_cell = cx
            .debug_bounds("github-issue-body-3-cell-0-1")
            .expect("table header second cell");
        let second_row_second_cell = cx
            .debug_bounds("github-issue-body-3-cell-1-1")
            .expect("table body second cell");
        assert_eq!(first_row_second_cell.left(), second_row_second_cell.left());

        view.update(cx, |root, cx| {
            let key = RepoKey::from(root.github.repo().unwrap());
            root.github.cache.entry(key).or_default().insert(
                Query::Pull(18),
                Cached {
                    refresh: Refresh {
                        busy: true,
                        ..Refresh::default()
                    },
                    data: Some(Data::Pull(github::PullDetail {
                        pull: sample_pr(),
                        body: "## PR 本文\n\n**[`foo`](https://example.com)**".into(),
                        comments: vec![Comment {
                            reaction_groups: vec![github::ReactionGroup {
                                content: "THUMBS_UP".into(),
                                users: github::ReactionUsers { total_count: 2 },
                            }],
                            ..sample_comment("コメント", None)
                        }],
                        reviews: vec![sample_comment("レビュー", None)],
                        created_at: "2026-01-01T00:00:00Z".into(),
                        labels: Vec::new(),
                        review_requests: Vec::new(),
                        latest_reviews: Vec::new(),
                        commits: vec![github::Commit {
                            oid: "abcdef0123456789".into(),
                            message_headline: "Add activity timeline".into(),
                            committed_date: "2026-01-02T00:00:00Z".into(),
                            authors: vec![github::User { login: "bob".into() }],
                        }],
                        inline: Some(Ok(vec![sample_comment(
                            "差分コメント",
                            Some("src/main.rs"),
                        )])),
                    })),
                    error: None,
                    used: None,
                },
            );
            root.show_panel_tab(PanelTab::Pull);
            root.github.tab = Some(PanelTab::Pull);
            root.github.detail = Some(Query::Pull(18));
            cx.notify();
        });
        for width in [360., 1400.] {
            cx.simulate_resize(gpui::size(gpui::px(width), gpui::px(760.)));
            draw(cx);
            assert!(cx.debug_bounds("github-pr-detail-18").is_some());
            if width == 1400. {
                assert!(cx.debug_bounds("github-pr-tab-files").is_some());
                assert!(cx.debug_bounds("github-activity-created").is_some());
                assert!(cx.debug_bounds("github-pr-approve").is_some());
                assert!(cx.debug_bounds("github-pr-merge").is_some());
                assert!(cx.debug_bounds("github-react-アクティビティ-0-THUMBS_UP").is_some());
            }
        }

        view.update(cx, |root, cx| {
            let key = RepoKey::from(root.github.repo().unwrap());
            let diff = format!("diff --git a/src/a.rs b/src/a.rs\n--- a/src/a.rs\n+++ b/src/a.rs\n@@ -1,2 +1,2 @@\n-old {}\n+new\n same\n", "x".repeat(300));
            root.github.cache.entry(key).or_default().insert(Query::PullDiff(18), Cached {
                refresh: Refresh { busy: true, ..Refresh::default() },
                data: Some(Data::PullDiff(hisyocode_core::pr_diff::parse(&diff))),
                error: None,
                used: None,
            });
            root.show_pull_diff(18, Some("src/a.rs".into()), cx);
            cx.notify();
        });
        crate::ui::scroll_tests::assert_scrolls_sideways(cx, "github-diff-lines-0", 0);
        view.update(cx, |root, cx| {
            root.github.detail = Some(Query::Pull(18));
            cx.notify();
        });
        draw(cx);

        if let Some(pill) = cx.debug_bounds("thread-info-pill") {
            cx.simulate_click(pill.center(), gpui::Modifiers::default());
            draw(cx);
            std::thread::sleep(std::time::Duration::from_millis(240));
            draw(cx);
        }
        drag_to_composer(cx, "github-thread-pr");
        view.read_with(cx, |root, _| {
            assert!(root.fill.prefs.thread_info.expanded);
            assert_eq!(
                root.composer.draft,
                "https://github.com/coil398/hisyocode/issues/42 https://github.com/coil398/hisyocode/pull/18 https://github.com/coil398/hisyocode/pull/18"
            );
            assert_eq!(root.focus, Focus::Composer);
        });
    }
}
