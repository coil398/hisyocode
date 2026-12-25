//! Read the repository at origin using the project's GitHub or GitLab CLI.

use std::process::{ExitStatus, Output};
use std::time::Instant;

use serde::{de::DeserializeOwned, Deserialize};

use crate::agent::location::{self, HostOs, LaunchSpec};
use crate::git::pr_open::{self, Check, CheckState};
use crate::terminal::ProjectDirectory;
use crate::{
    git::githost::{self, GitHost},
    git::project_git,
};

mod gitlab;
mod host_rest;

pub use host_rest::NEED_LOGIN;

mod board;
mod edit;
mod fix_logs;

use board::read_projects;
#[cfg(test)]
use board::{parse_board, parse_projects};
pub use board::{ProjectBoard, ProjectItem, ProjectSummary, StatusOption, move_project_item};
#[cfg(test)]
use edit::{issue_edit_args, pull_edit_args};
pub use edit::{
    IssueEdit, PullEdit, WorktreeSource, WorktreeStart, edit_issue, edit_pull, main_checkout,
    resolve_start, split_changes, switch_pull, worktree_branch_start, worktree_start,
};
use fix_logs::{log_lines, log_tail};
#[cfg(test)]
use fix_logs::fix_log_tail;
pub use fix_logs::{
    SelectedCheckFix, SelectedReviewFix, actions_job_id, actions_run_id, failed_check_log,
    failed_job_log, format_ci_and_review_fix_prompt, format_failed_job_prompt,
};

pub const UNSUPPORTED_ORIGIN: &str = "対応する Git ホストの origin が見つかりません";
pub const GITHUB_ACTIONS_ONLY: &str = "Actions は GitHub 用";
const NOT_LOGGED_IN: &str =
    "gh にログインしていません（設定→プロバイダーではなく gh auth login が必要）";

pub fn timestamp_ms(iso: &str) -> Option<u64> {
    crate::scan::datetime_ms(iso)
}

const ISSUE_FIELDS: &str = "number,title,labels,author,updatedAt,url,state";
const PR_FIELDS: &str = "number,title,headRefName,author,reviewDecision,statusCheckRollup,url,isCrossRepository,isDraft,updatedAt,additions,deletions,changedFiles,baseRefName,state,autoMergeRequest,mergedAt";
const PR_STACK_FIELDS: &str = "number,title,headRefName,author,reviewDecision,statusCheckRollup,url,isCrossRepository,isDraft,baseRefName,state,headRefOid,mergeable,mergeStateStatus";
const PR_DETAIL_FIELDS: &str = "number,title,headRefName,author,reviewDecision,statusCheckRollup,url,isCrossRepository,body,changedFiles,reviews,comments,isDraft,updatedAt,additions,deletions,baseRefName,state,createdAt,labels,reviewRequests,latestReviews,commits,headRefOid,autoMergeRequest,mergeStateStatus,mergeable,mergedAt";
const RUN_FIELDS: &str =
    "databaseId,workflowName,status,conclusion,headBranch,event,createdAt,startedAt,updatedAt,url";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    pub project: ProjectDirectory,
    pub host: GitHost,
    pub slug: String,
    pub branch: Option<String>,
}

pub fn repository(project: &ProjectDirectory) -> Result<Repository, String> {
    let root = project_git::git(project, &["rev-parse", "--show-toplevel"]).map_err(|error| {
        if error.contains("not a git repository") {
            UNSUPPORTED_ORIGIN.into()
        } else {
            error
        }
    })?;
    let root = crate::project::project_files::git_path(root.strip_suffix(b"\n").unwrap_or(&root));
    let project = ProjectDirectory::new(&root, project.location.clone())?;
    let origin = project_git::git(&project, &["remote", "get-url", "origin"]).map_err(|error| {
        if error.contains("No such remote") {
            UNSUPPORTED_ORIGIN.into()
        } else {
            error
        }
    })?;
    let (host, slug) = origin_repository(String::from_utf8_lossy(&origin).trim(), |host| {
        gitlab::configured_host(&project, host)
    })
    .ok_or(UNSUPPORTED_ORIGIN)?;
    let branch = project_git::git(&project, &["branch", "--show-current"])?;
    let branch = String::from_utf8_lossy(&branch).trim().to_owned();
    Ok(Repository {
        project,
        host,
        slug,
        branch: (!branch.is_empty()).then_some(branch),
    })
}

pub(crate) fn origin_repository(
    origin: &str,
    configured_gitlab: impl FnOnce(&str) -> bool,
) -> Option<(GitHost, String)> {
    let (host, path) = if let Some((scheme, address)) = origin.split_once("://") {
        let (authority, path) = address.split_once('/')?;
        let authority = authority.rsplit('@').next()?;
        let host = match scheme {
            "http" | "https" => authority,
            "ssh" | "git" => authority.split(':').next()?,
            _ => return None,
        };
        (host, path)
    } else {
        let (address, path) = origin.split_once(':')?;
        if address.contains('/') {
            return None;
        }
        (address.rsplit('@').next()?, path)
    };
    let bare_host = host.split(':').next()?.to_ascii_lowercase();
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let valid = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    if !path.contains('/') || !path.split('/').all(valid) {
        return None;
    }
    match githost::detect(&bare_host) {
        GitHost::GitHub if path.matches('/').count() == 1 => {
            let host = if bare_host == "ssh.github.com" {
                "github.com"
            } else {
                &bare_host
            };
            Some((
                GitHost::GitHub,
                format!("{host}/{path}").to_ascii_lowercase(),
            ))
        }
        GitHost::GitLab => Some((
            GitHost::GitLab,
            format!("{}/{path}", host.to_ascii_lowercase()),
        )),
        host_kind @ (GitHost::Gitea | GitHost::Forgejo | GitHost::Bitbucket)
            if path.matches('/').count() == 1 =>
        {
            Some((host_kind, format!("{}/{path}", host.to_ascii_lowercase())))
        }
        GitHost::Other(_) if valid(&bare_host) && configured_gitlab(&bare_host) => Some((
            GitHost::GitLab,
            format!("{}/{path}", host.to_ascii_lowercase()),
        )),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IssueFilter {
    #[default]
    Open,
    Closed,
    Assigned,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum PullFilter {
    #[default]
    Open,
    ReviewRequested,
    Mine,
    Stack,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Query {
    Issues(IssueFilter, String),
    Pulls(PullFilter),
    BranchPull(String),
    Runs(Option<String>),
    Issue(u64),
    Pull(u64),
    PullDiff(u64),
    Projects,
    Project(u64),
    Run(u64),
    JobLog(u64),
}

impl Query {
    fn args(&self) -> Vec<String> {
        let args = match self {
            Self::Issues(filter, _) => {
                let state = if *filter == IssueFilter::Closed {
                    "closed"
                } else {
                    "open"
                };
                vec![
                    "issue",
                    "list",
                    "--state",
                    state,
                    "--limit",
                    "30",
                    "--json",
                    ISSUE_FIELDS,
                ]
            }
            Self::Pulls(filter) => {
                let (limit, fields) = if *filter == PullFilter::Stack {
                    // gh paginates up to this limit. A truncated list can hide a stack parent.
                    ("2147483647", PR_STACK_FIELDS)
                } else {
                    ("30", PR_FIELDS)
                };
                let mut args = vec!["pr", "list", "--state", "open", "--limit", limit];
                match filter {
                    PullFilter::Open | PullFilter::Stack => {}
                    PullFilter::ReviewRequested => args.extend(["--search", "review-requested:@me"]),
                    PullFilter::Mine => args.extend(["--author", "@me"]),
                }
                args.extend(["--json", fields]);
                args
            }
            Self::BranchPull(_) => vec!["pr", "list", "--state", "open", "--json", PR_FIELDS],
            Self::Runs(_) => vec!["run", "list", "--limit", "30", "--json", RUN_FIELDS],
            Self::Issue(_) => vec![
                "issue",
                "view",
                "--json",
                "number,title,body,comments,url,state,author,updatedAt,labels,assignees",
            ],
            Self::Pull(_) => vec!["pr", "view", "--json", PR_DETAIL_FIELDS],
            Self::PullDiff(_) => vec!["pr", "diff", "--color=never"],
            Self::Projects | Self::Project(_) => return Vec::new(),
            Self::Run(id) => {
                return vec![
                    "run".into(),
                    "view".into(),
                    id.to_string(),
                    "--json".into(),
                    format!("{RUN_FIELDS},jobs"),
                ];
            }
            Self::JobLog(id) => {
                return vec![
                    "run".into(),
                    "view".into(),
                    "--job".into(),
                    id.to_string(),
                    "--log".into(),
                ]
            }
        };
        let mut args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        match self {
            Self::Issues(filter, search) => {
                if *filter == IssueFilter::Assigned {
                    args.push("--assignee=@me".into());
                }
                if !search.is_empty() {
                    args.push(format!("--search={search}"));
                }
            }
            Self::BranchPull(branch) => args.push(format!("--head={branch}")),
            Self::Runs(Some(branch)) => args.push(format!("--branch={branch}")),
            Self::Issue(number) | Self::Pull(number) | Self::PullDiff(number) => {
                args.push(number.to_string())
            }
            Self::Pulls(_) | Self::Runs(None) | Self::Run(_) | Self::JobLog(_) | Self::Projects | Self::Project(_) => {}
        }
        args
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct User {
    #[serde(default)]
    pub login: String,
}

#[derive(Debug, PartialEq, Deserialize)]
pub struct Label {
    pub name: String,
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub labels: Vec<Label>,
    pub author: Option<User>,
    pub updated_at: String,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    /// GraphQL のノード ID。`gh pr view` は `id`、REST は `node_id` で返す。
    #[serde(default, rename = "id", deserialize_with = "string_id")]
    pub gql_id: Option<String>,
    #[serde(default, rename = "node_id")]
    pub rest_node_id: Option<String>,
    #[serde(alias = "user")]
    pub author: Option<User>,
    pub body: String,
    #[serde(default, alias = "created_at", alias = "submittedAt")]
    pub created_at: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u64>,
    #[serde(default)]
    pub reaction_groups: Vec<ReactionGroup>,
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionGroup {
    /// THUMBS_UP / THUMBS_DOWN / LAUGH / HOORAY / CONFUSED / HEART / ROCKET / EYES
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub users: ReactionUsers,
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReactionUsers {
    #[serde(default)]
    pub total_count: u64,
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reviewer {
    /// User は login、Team は name（slug より読みやすい）を入れる。
    #[serde(default, alias = "name")]
    pub login: String,
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Review {
    pub author: Option<User>,
    /// APPROVED / CHANGES_REQUESTED / COMMENTED / DISMISSED / PENDING
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Default, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Commit {
    #[serde(default)]
    pub oid: String,
    #[serde(default)]
    pub message_headline: String,
    #[serde(default)]
    pub committed_date: String,
    #[serde(default)]
    pub authors: Vec<User>,
}

fn string_id<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    Ok(match serde_json::Value::deserialize(deserializer)? {
        serde_json::Value::String(id) => Some(id),
        _ => None,
    })
}

impl Comment {
    /// リアクションを付けるときの対象 ID。
    pub fn reaction_id(&self) -> Option<&str> {
        self.rest_node_id.as_deref().or(self.gql_id.as_deref())
    }
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct IssueDetail {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub body: String,
    pub comments: Vec<Comment>,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub assignees: Vec<User>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CheckCounts {
    pub passed: usize,
    pub failed: usize,
    pub pending: usize,
    pub skipped: usize,
}

impl CheckCounts {
    pub fn total(&self) -> usize {
        self.passed + self.failed + self.pending + self.skipped
    }
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoMergeRequest {
    #[serde(default)]
    pub merge_method: String,
    #[serde(default)]
    pub enabled_at: Option<String>,
    #[serde(default)]
    pub enabled_by: Option<User>,
}

impl AutoMergeRequest {
    pub fn method_label(&self) -> &'static str {
        match self.merge_method.as_str() {
            "MERGE" => "マージ",
            "SQUASH" => "スカッシュ",
            "REBASE" => "リベース",
            _ => "自動マージ",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoMergeState { Waiting, Merged, Closed }

#[derive(Debug, PartialEq, Eq)]
pub struct AutoMergeStatus {
    pub method_label: String,
    pub state: AutoMergeState,
    pub conditions: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pull {
    pub number: u64,
    pub title: String,
    pub head_ref_name: String,
    #[serde(default)]
    pub head_ref_oid: String,
    pub author: Option<User>,
    pub review_decision: Option<String>,
    #[serde(rename = "statusCheckRollup", deserialize_with = "checks")]
    pub checks: Vec<Check>,
    pub url: String,
    pub is_cross_repository: bool,
    #[serde(default)]
    pub is_draft: bool,
    #[serde(default)]
    pub updated_at: String,
    #[serde(default)]
    pub additions: u64,
    #[serde(default)]
    pub deletions: u64,
    #[serde(default)]
    pub changed_files: u64,
    #[serde(default)]
    pub base_ref_name: String,
    #[serde(default)]
    pub state: String,
    #[serde(default, rename = "autoMergeRequest")]
    pub auto_merge: Option<AutoMergeRequest>,
    #[serde(default)]
    pub merge_state_status: String,
    #[serde(default)]
    pub mergeable: String,
    #[serde(default)]
    pub merged_at: Option<String>,
}

fn checks<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Check>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(|items| pr_open::parse_checks(&items))
}

impl Pull {
    pub fn has_conflict(&self) -> bool {
        self.mergeable == "CONFLICTING" || self.merge_state_status == "DIRTY"
    }

    pub fn merge_result(&self) -> Option<AutoMergeState> {
        if self.state == "MERGED" || self.merged_at.is_some() {
            Some(AutoMergeState::Merged)
        } else if self.state == "CLOSED" {
            Some(AutoMergeState::Closed)
        } else {
            None
        }
    }

    pub fn auto_merge_waiting(&self) -> bool {
        self.auto_merge.is_some() && self.merge_result().is_none()
    }

    pub fn check_counts(&self) -> CheckCounts {
        let mut counts = CheckCounts::default();
        for check in &self.checks {
            match check.state {
                CheckState::Passed => counts.passed += 1,
                CheckState::Failed => counts.failed += 1,
                CheckState::Pending => counts.pending += 1,
                CheckState::Skipped => counts.skipped += 1,
            }
        }
        counts
    }

    pub fn is_branch(&self, branch: &str) -> bool {
        !self.is_cross_repository && self.head_ref_name == branch
    }

    pub fn checks_state(&self) -> CheckState {
        if self
            .checks
            .iter()
            .any(|check| check.state == CheckState::Failed)
        {
            CheckState::Failed
        } else if self
            .checks
            .iter()
            .any(|check| check.state == CheckState::Pending)
        {
            CheckState::Pending
        } else if self
            .checks
            .iter()
            .any(|check| check.state == CheckState::Passed)
        {
            CheckState::Passed
        } else {
            CheckState::Skipped
        }
    }
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullDetail {
    #[serde(flatten)]
    pub pull: Pull,
    pub body: String,
    pub comments: Vec<Comment>,
    pub reviews: Vec<Comment>,
    #[serde(default)]
    pub created_at: String,
    #[serde(default)]
    pub labels: Vec<Label>,
    #[serde(default)]
    pub review_requests: Vec<Reviewer>,
    #[serde(default)]
    pub latest_reviews: Vec<Review>,
    #[serde(default)]
    pub commits: Vec<Commit>,
    #[serde(skip)]
    pub inline: Option<Result<Vec<Comment>, String>>,
}

impl PullDetail {
    pub fn auto_merge_status(&self) -> Option<AutoMergeStatus> {
        let pull = &self.pull;
        let request = pull.auto_merge.as_ref()?;
        let state = pull.merge_result().unwrap_or(AutoMergeState::Waiting);
        let mut conditions = Vec::new();
        if state == AutoMergeState::Waiting {
            let counts = pull.check_counts();
            if pull.is_draft { conditions.push("ドラフトのまま".into()); }
            if counts.failed > 0 { conditions.push(format!("失敗したチェック {} 件", counts.failed)); }
            if counts.pending > 0 { conditions.push(format!("実行中のチェック {} 件", counts.pending)); }
            match pull.review_decision.as_deref() {
                Some("REVIEW_REQUIRED") => conditions.push("承認がまだありません".into()),
                Some("CHANGES_REQUESTED") => conditions.push("変更を依頼されています".into()),
                _ => {}
            }
            if pull.has_conflict() {
                conditions.push("競合があります".into());
            }
            if pull.merge_state_status == "BEHIND" {
                conditions.push("ベースブランチより古いです".into());
            }
            if conditions.is_empty() {
                conditions.push(if pull.merge_state_status == "BLOCKED" {
                    "保護ルールの条件を満たしていません"
                } else {
                    "マージの実行を待っています"
                }.into());
            }
        }
        Some(AutoMergeStatus { method_label: request.method_label().into(), state, conditions })
    }
}

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub database_id: u64,
    pub workflow_name: String,
    pub status: String,
    pub conclusion: String,
    pub head_branch: String,
    pub event: String,
    pub created_at: String,
    pub started_at: String,
    pub updated_at: String,
    pub url: String,
}

impl Run {
    pub fn failed(&self) -> bool {
        self.status == "completed" && matches!(self.conclusion.as_str(), "failure" | "timed_out")
    }

    pub fn started_at_ms(&self) -> Option<u64> {
        crate::scan::datetime_ms(&self.started_at)
    }

    pub fn elapsed_seconds(&self, now_ms: u64) -> Option<u64> {
        if matches!(
            self.status.as_str(),
            "queued" | "requested" | "waiting" | "pending"
        ) {
            return None;
        }
        let started = self.started_at_ms()?;
        let ended = if self.status == "completed" {
            crate::scan::datetime_ms(&self.updated_at)?
        } else {
            now_ms
        };
        ended.checked_sub(started).map(|ms| ms / 1000)
    }
}

#[derive(Debug, PartialEq, Deserialize)]
pub struct Job {
    #[serde(rename = "databaseId")]
    pub database_id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: String,
    pub steps: Vec<Step>,
}

#[derive(Debug, PartialEq, Deserialize)]
pub struct Step {
    pub name: String,
    pub status: String,
    pub conclusion: String,
}

#[derive(Debug, PartialEq, Deserialize)]
pub struct RunDetail {
    #[serde(flatten)]
    pub run: Run,
    pub jobs: Vec<Job>,
}

#[derive(Debug, PartialEq)]
pub enum Data {
    Issues(Vec<Issue>),
    Pulls(Vec<Pull>),
    Runs(Vec<Run>),
    Issue(IssueDetail),
    Pull(PullDetail),
    PullDiff(Vec<crate::git::pr_diff::DiffFile>),
    Projects(Vec<ProjectSummary>),
    Project(ProjectBoard),
    Run(RunDetail, Option<Result<String, String>>),
    JobLog(Vec<String>),
}

fn json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|err| format!("gh の応答を読めません（{err}）"))
}

fn parse(query: &Query, bytes: &[u8]) -> Result<Data, String> {
    Ok(match query {
        Query::Issues(..) => Data::Issues(json(bytes)?),
        Query::Pulls(_) | Query::BranchPull(_) => Data::Pulls(json(bytes)?),
        Query::Runs(_) => Data::Runs(json(bytes)?),
        Query::Issue(_) => Data::Issue(json(bytes)?),
        Query::Pull(_) => Data::Pull(json(bytes)?),
        Query::PullDiff(_) => Data::PullDiff(crate::git::pr_diff::parse(&String::from_utf8_lossy(bytes))),
        Query::Run(_) => Data::Run(json(bytes)?, None),
        Query::Projects | Query::Project(_) => unreachable!("read handles Projects"),
        Query::JobLog(_) => Data::JobLog(log_lines(bytes)),
    })
}

fn gh_launch(
    repo: &Repository,
    program: &str,
    mut args: Vec<String>,
    host: HostOs,
) -> Result<LaunchSpec, String> {
    if !matches!(args[0].as_str(), "api" | "project") {
        args.extend(["--repo".into(), repo.slug.clone()]);
    }
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    project_git::launch(&repo.project, program, &args, host)
}

fn gh_error(status: ExitStatus, stderr: &[u8]) -> String {
    let error = String::from_utf8_lossy(stderr);
    if error.contains("missing required scopes") {
        "Projects を読むには gh auth refresh -s project を実行してください".into()
    } else if status.code() == Some(4)
        || error.contains("gh auth login")
        || error.contains("HTTP 401")
        || error.contains("Bad credentials")
    {
        NOT_LOGGED_IN.into()
    } else if status.code() == Some(127) {
        "gh が見つかりません".into()
    } else if error.trim().is_empty() {
        format!("gh が失敗（{status}）")
    } else {
        error.trim().chars().take(1000).collect()
    }
}

fn cli_output(
    repo: &Repository,
    cli: &str,
    action: &str,
    launch: LaunchSpec,
) -> Result<Output, String> {
    cli_output_with_input(repo, cli, action, launch, None)
}

fn cli_output_with_input(
    repo: &Repository,
    cli: &str,
    action: &str,
    launch: LaunchSpec,
    input: Option<&[u8]>,
) -> Result<Output, String> {
    use std::io::Write;
    crate::project::project_files::filesystem_root(&repo.project)?;
    let mut command = crate::sys::cmd(&launch.program);
    location::apply_to_command(&launch, &mut command);
    let started = Instant::now();
    let result = (|| {
        let Some(input) = input else { return command.output() };
        let mut child = command
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?;
        child.stdin.take().expect("piped stdin").write_all(input)?;
        child.wait_with_output()
    })()
    .map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("{cli} が見つかりません")
        } else {
            error.to_string()
        }
    });
    crate::dlog::kv(
        "git_host.cli",
        &[
            ("repo", &repo.slug),
            ("cli", cli),
            ("command", action),
            (
                "status",
                &result
                    .as_ref()
                    .map_or_else(|_| "spawn error".into(), |out| out.status.to_string()),
            ),
            (
                "bytes",
                &result
                    .as_ref()
                    .map_or(0, |out| out.stdout.len())
                    .to_string(),
            ),
            ("ms", &started.elapsed().as_millis().to_string()),
        ],
    );
    result
}

fn gh(repo: &Repository, args: Vec<String>) -> Result<Vec<u8>, String> {
    let action = match args.as_slice() {
        [_, _, flag, id, ..] if flag == "--job" => format!("run view --job {id}"),
        _ => format!("{} {}", args[0], args[1]),
    };
    let launch = gh_launch(repo, &pr_open::gh_bin(), args, HostOs::current())?;
    let output = cli_output(repo, "gh", &action, launch)?;
    output
        .status
        .success()
        .then_some(output.stdout)
        .ok_or_else(|| gh_error(output.status, &output.stderr))
}

fn gh_input(repo: &Repository, args: Vec<String>, input: &[u8]) -> Result<Vec<u8>, String> {
    let action = format!("{} {}", args[0], args[1]);
    let launch = gh_launch(repo, &pr_open::gh_bin(), args, HostOs::current())?;
    let output = cli_output_with_input(repo, "gh", &action, launch, Some(input))?;
    output
        .status
        .success()
        .then_some(output.stdout)
        .ok_or_else(|| gh_error(output.status, &output.stderr))
}

/// 差分の行につけた下書きコメント。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LineComment {
    pub path: String,
    pub line: u32,
    pub side: crate::git::pr_diff::Side,
    pub body: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ReviewEvent {
    #[default]
    Comment,
    Approve,
    RequestChanges,
}

impl ReviewEvent {
    fn api(self) -> &'static str {
        match self {
            Self::Comment => "COMMENT",
            Self::Approve => "APPROVE",
            Self::RequestChanges => "REQUEST_CHANGES",
        }
    }
}

fn review_payload(event: ReviewEvent, body: &str, comments: &[LineComment]) -> Result<serde_json::Value, String> {
    if comments.is_empty() && body.trim().is_empty() && event != ReviewEvent::Approve {
        return Err("コメントを入力してください".into());
    }
    Ok(serde_json::json!({
        "event": event.api(),
        "body": body,
        "comments": comments.iter().map(|comment| serde_json::json!({
            "path": comment.path,
            "line": comment.line,
            "side": comment.side.api(),
            "body": comment.body,
        })).collect::<Vec<_>>(),
    }))
}

/// 下書きの行コメントをまとめて一つのレビューとして出す。GitHub だけ。
pub fn submit_review(
    repo: &Repository,
    number: u64,
    event: ReviewEvent,
    body: &str,
    comments: &[LineComment],
) -> Result<(), String> {
    if repo.host != GitHost::GitHub {
        return Err("この操作は GitHub でしか使えません".into());
    }
    let payload = review_payload(event, body, comments)?;
    let (host, slug) = repo.slug.split_once('/').expect("validated repository");
    let args = vec![
        "api".into(),
        format!("repos/{slug}/pulls/{number}/reviews"),
        "--hostname".into(),
        host.into(),
        "--method".into(),
        "POST".into(),
        "--input".into(),
        "-".into(),
    ];
    gh_input(repo, args, payload.to_string().as_bytes()).map(drop)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reaction {
    ThumbsUp,
    Heart,
    Hooray,
    Eyes,
}

impl Reaction {
    fn api(self) -> &'static str {
        match self {
            Self::ThumbsUp => "THUMBS_UP",
            Self::Heart => "HEART",
            Self::Hooray => "HOORAY",
            Self::Eyes => "EYES",
        }
    }

    pub const ALL: [Reaction; 4] = [Self::ThumbsUp, Self::Heart, Self::Hooray, Self::Eyes];

    pub fn emoji(self) -> &'static str {
        match self {
            Self::ThumbsUp => "👍",
            Self::Heart => "❤️",
            Self::Hooray => "🎉",
            Self::Eyes => "👀",
        }
    }

    pub fn from_api(content: &str) -> Option<Self> {
        match content {
            "THUMBS_UP" => Some(Self::ThumbsUp),
            "HEART" => Some(Self::Heart),
            "HOORAY" => Some(Self::Hooray),
            "EYES" => Some(Self::Eyes),
            _ => None,
        }
    }
}

/// コメントにリアクションを付ける。GitHub だけ。
pub fn react(repo: &Repository, subject: &str, reaction: Reaction) -> Result<(), String> {
    if repo.host != GitHost::GitHub {
        return Err("この操作は GitHub でしか使えません".into());
    }
    let (host, _) = repo.slug.split_once('/').expect("validated repository");
    gh(
        repo,
        vec![
            "api".into(),
            "graphql".into(),
            "--hostname".into(),
            host.into(),
            "-f".into(),
            "query=mutation($id:ID!,$content:ReactionContent!){addReaction(input:{subjectId:$id,content:$content}){reaction{content}}}".into(),
            "-f".into(),
            format!("id={subject}"),
            "-f".into(),
            format!("content={}", reaction.api()),
        ],
    )
    .map(drop)
}

pub fn read(repo: &Repository, query: &Query) -> Result<Data, String> {
    if repo.host == GitHost::GitLab {
        return gitlab::read(repo, query);
    }
    if matches!(repo.host, GitHost::Gitea | GitHost::Forgejo | GitHost::Bitbucket) {
        return host_rest::read(repo, query);
    }
    if matches!(query, Query::Projects | Query::Project(_)) {
        return read_projects(repo, query);
    }
    let mut data = parse(query, &gh(repo, query.args())?)?;
    match (&mut data, query) {
        (Data::Pull(detail), Query::Pull(number)) => {
            let (host, slug) = repo.slug.split_once('/').expect("validated repository");
            let args = [
                "api".into(),
                format!("repos/{slug}/pulls/{number}/comments"),
                "--hostname".into(),
                host.into(),
                "--paginate".into(),
            ];
            detail.inline = Some(gh(repo, args.into()).and_then(|bytes| {
                // --paginate emits a JSON array per page.
                let mut comments = Vec::new();
                for page in serde_json::Deserializer::from_slice(&bytes).into_iter::<Vec<Comment>>()
                {
                    comments.extend(
                        page.map_err(|err| format!("レビューコメントを読めません（{err}）"))?,
                    );
                }
                Ok(comments)
            }));
        }
        (Data::Run(detail, log), Query::Run(id))
            if detail
                .jobs
                .iter()
                .any(|job| matches!(job.conclusion.as_str(), "failure" | "timed_out")) =>
        {
            *log = Some(
                gh(
                    repo,
                    vec![
                        "run".into(),
                        "view".into(),
                        id.to_string(),
                        "--log-failed".into(),
                    ],
                )
                .map(|bytes| log_tail(&bytes)),
            );
        }
        _ => {}
    }
    Ok(data)
}

/// 貼り付けた Issue・PR の URL を読んで得た件名と本文。
#[derive(Debug, PartialEq, Eq)]
pub struct LinkContent {
    /// 添付の名前に使う短い見出し。
    pub label: String,
    pub text: String,
}

/// `https://github.com/{owner}/{repo}/issues/{n}` と `.../pull/{n}`。空白を含む文字列は対象にしない。
pub fn parse_link(url: &str) -> Option<(String, Query)> {
    let rest = url.strip_prefix("https://github.com/")?;
    let mut parts = rest.split(['?', '#']).next()?.trim_end_matches('/').split('/');
    let (owner, repo, kind, number) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
    if parts.next().is_some() || owner.is_empty() || repo.is_empty() || url.contains(char::is_whitespace) {
        return None;
    }
    let number = number.parse().ok()?;
    let query = match kind {
        "issues" => Query::Issue(number),
        "pull" => Query::Pull(number),
        _ => return None,
    };
    Some((format!("github.com/{owner}/{repo}"), query))
}

/// URL の Issue・PR の件名と本文を読む。
pub fn read_link(project: &ProjectDirectory, url: &str) -> Result<LinkContent, String> {
    let (slug, query) = parse_link(url).ok_or("Issue・PR の URL ではありません")?;
    let repo = Repository { project: project.clone(), host: GitHost::GitHub, slug, branch: None };
    let (title, body) = match parse(&query, &gh(&repo, query.args())?)? {
        Data::Issue(issue) => (issue.title, issue.body),
        Data::Pull(detail) => (detail.pull.title, detail.body),
        _ => unreachable!("issue and pull queries parse to their own data"),
    };
    let repo_name = repo.slug.rsplit('/').next().unwrap_or_default();
    let (Query::Issue(number) | Query::Pull(number)) = query else { unreachable!() };
    Ok(LinkContent {
        label: format!("{repo_name}#{number} {title}"),
        text: format!("# {title}\n{url}\n\n{}\n", body.trim()),
    })
}

pub fn change_auto_merge(repo: &Repository, number: u64, method: Option<pr_open::MergeMethod>) -> Result<String, String> {
    pr_open::change_auto_merge_in(&repo.project, number, method, Some(&repo.slug))
}

pub fn rerun(repo: &Repository, id: u64) -> Result<(), String> {
    gh(
        repo,
        vec![
            "run".into(),
            "rerun".into(),
            id.to_string(),
            "--failed".into(),
        ],
    )
    .map(drop)
}

#[cfg(test)]
mod tests;
