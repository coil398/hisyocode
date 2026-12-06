//! Read the repository at origin using the project's GitHub or GitLab CLI.

use std::process::{ExitStatus, Output};
use std::time::Instant;

use serde::{de::DeserializeOwned, Deserialize};

use crate::agent::location::{self, HostOs, LaunchSpec};
use crate::pr_open::{self, Check, CheckState};
use crate::terminal::ProjectDirectory;
use crate::{
    githost::{self, GitHost},
    project_git,
};

#[path = "gitlab.rs"]
mod gitlab;
#[path = "host_rest.rs"]
mod host_rest;

pub use host_rest::NEED_LOGIN;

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
    let root = crate::project_files::git_path(root.strip_suffix(b"\n").unwrap_or(&root));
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
    PullDiff(Vec<crate::pr_diff::DiffFile>),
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
        Query::PullDiff(_) => Data::PullDiff(crate::pr_diff::parse(&String::from_utf8_lossy(bytes))),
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
    crate::project_files::filesystem_root(&repo.project)?;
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
    pub side: crate::pr_diff::Side,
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

#[derive(Debug, PartialEq, Deserialize)]
pub struct ProjectSummary {
    pub number: u64,
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusOption {
    pub id: String,
    pub name: String,
}

#[derive(Debug, PartialEq)]
pub struct ProjectItem {
    pub id: String,
    pub title: String,
    pub status: Option<String>,
    pub kind: String,
    pub number: Option<u64>,
    pub url: Option<String>,
    pub repository: Option<String>,
}

/// Projects のボード。列は「Status」フィールドの選択肢。
#[derive(Debug, PartialEq)]
pub struct ProjectBoard {
    pub id: String,
    pub number: u64,
    pub title: String,
    pub status_field: Option<String>,
    pub columns: Vec<StatusOption>,
    pub items: Vec<ProjectItem>,
}

fn project_owner(repo: &Repository) -> &str {
    repo.slug.split('/').nth(1).expect("validated repository")
}

fn parse_projects(bytes: &[u8]) -> Result<Vec<ProjectSummary>, String> {
    #[derive(Deserialize)]
    struct List {
        projects: Vec<ProjectSummary>,
    }
    Ok(json::<List>(bytes)?.projects)
}

fn parse_board(view: &[u8], fields: &[u8], items: &[u8]) -> Result<ProjectBoard, String> {
    #[derive(Deserialize)]
    struct View {
        id: String,
        number: u64,
        title: String,
    }
    #[derive(Deserialize)]
    struct Fields {
        fields: Vec<Field>,
    }
    #[derive(Deserialize)]
    struct Field {
        id: String,
        name: String,
        #[serde(default)]
        options: Vec<Opt>,
    }
    #[derive(Deserialize)]
    struct Opt {
        id: String,
        name: String,
    }
    #[derive(Deserialize)]
    struct Items {
        items: Vec<Item>,
    }
    #[derive(Deserialize)]
    struct Item {
        id: String,
        #[serde(default)]
        title: String,
        #[serde(default)]
        status: Option<String>,
        #[serde(default)]
        content: Option<Content>,
    }
    #[derive(Deserialize)]
    struct Content {
        #[serde(rename = "type", default)]
        kind: String,
        #[serde(default)]
        number: Option<u64>,
        #[serde(default)]
        url: Option<String>,
        #[serde(default)]
        repository: Option<String>,
    }
    let view: View = json(view)?;
    let fields: Fields = json(fields)?;
    let items: Items = json(items)?;
    let status = fields
        .fields
        .into_iter()
        .find(|field| field.name == "Status" && !field.options.is_empty());
    let (status_field, columns) = match status {
        Some(field) => (
            Some(field.id),
            field
                .options
                .into_iter()
                .map(|option| StatusOption { id: option.id, name: option.name })
                .collect(),
        ),
        None => (None, Vec::new()),
    };
    Ok(ProjectBoard {
        id: view.id,
        number: view.number,
        title: view.title,
        status_field,
        columns,
        items: items
            .items
            .into_iter()
            .map(|item| {
                let content = item.content.unwrap_or(Content {
                    kind: String::new(),
                    number: None,
                    url: None,
                    repository: None,
                });
                ProjectItem {
                    id: item.id,
                    title: item.title,
                    status: item.status,
                    kind: content.kind,
                    number: content.number,
                    url: content.url,
                    repository: content.repository,
                }
            })
            .collect(),
    })
}

fn read_projects(repo: &Repository, query: &Query) -> Result<Data, String> {
    let owner = project_owner(repo).to_owned();
    let call = |args: &[&str]| gh(repo, args.iter().map(|arg| (*arg).to_owned()).collect());
    match query {
        Query::Projects => Ok(Data::Projects(parse_projects(&call(&[
            "project", "list", "--owner", &owner, "--format", "json", "--limit", "30",
        ])?)?)),
        Query::Project(number) => {
            let number = number.to_string();
            let view = call(&["project", "view", &number, "--owner", &owner, "--format", "json"])?;
            let fields = call(&[
                "project", "field-list", &number, "--owner", &owner, "--format", "json", "--limit", "50",
            ])?;
            let items = call(&[
                "project", "item-list", &number, "--owner", &owner, "--format", "json", "--limit", "100",
            ])?;
            Ok(Data::Project(parse_board(&view, &fields, &items)?))
        }
        _ => unreachable!("Projects queries only"),
    }
}

/// カードを別の列へ動かす。
pub fn move_project_item(
    repo: &Repository,
    project_id: &str,
    field_id: &str,
    item: &str,
    option_id: &str,
) -> Result<(), String> {
    gh(
        repo,
        [
            "project", "item-edit", "--id", item, "--project-id", project_id, "--field-id", field_id,
            "--single-select-option-id", option_id,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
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

fn log_lines(bytes: &[u8]) -> Vec<String> {
    // Workflow stdout can include ANSI terminal escapes. The panel renders plain text.
    String::from_utf8_lossy(bytes)
        .lines()
        .map(|mut line| {
            let mut cleaned = String::new();
            while let Some((before, escape)) = line.split_once("\x1b[") {
                cleaned.push_str(before);
                line = escape
                    .bytes()
                    .position(|c| (0x40..=0x7e).contains(&c))
                    .map_or("", |end| &escape[end + 1..]);
            }
            cleaned.push_str(line);
            cleaned
        })
        .collect()
}

fn log_tail(bytes: &[u8]) -> String {
    let bytes = &bytes[bytes.len().saturating_sub(24 * 1024)..];
    let lines = log_lines(bytes);
    lines[lines.len().saturating_sub(80)..].join("\n").trim_end().to_owned()
}

pub fn actions_run_id(url: &str) -> Option<u64> {
    let (path, _) = url.split_once(['?', '#']).unwrap_or((url, ""));
    path.split_once("/actions/runs/")?.1.split('/').next()?.parse().ok()
}

pub fn actions_job_id(url: &str) -> Option<u64> {
    let (path, _) = url.split_once(['?', '#']).unwrap_or((url, ""));
    let job_path = if let Some((_, run)) = path.split_once("/actions/runs/") {
        let (id, rest) = run.split_once('/')?;
        id.parse::<u64>().ok()?;
        rest
    } else {
        path.strip_prefix('/')?
    };
    let (kind, id) = job_path.split_once('/')?;
    if !matches!(kind, "job" | "jobs") {
        return None;
    }
    id.split('/').next()?.parse().ok()
}

pub fn failed_job_log(repo: &Repository, job_id: u64) -> Option<String> {
    let read = |flag: &str| {
        gh(repo, vec!["run".into(), "view".into(), "--job".into(), job_id.to_string(), flag.into()])
            .ok().and_then(|bytes| fix_log_tail(&bytes))
    };
    read("--log-failed").or_else(|| read("--log"))
}

pub fn failed_check_log(repo: &Repository, check: &Check) -> Option<String> {
    if repo.host != GitHost::GitHub {
        return None;
    }
    let url = check.url.as_deref()?;
    if !url.starts_with('/') {
        let (_, target) = url.split_once("://")?;
        let (host, path) = target.split_once('/')?;
        let (repo_host, slug) = repo.slug.split_once('/')?;
        let (check_slug, _) = path.split_once("/actions/runs/")?;
        if !host.eq_ignore_ascii_case(repo_host) || !check_slug.eq_ignore_ascii_case(slug) {
            return None;
        }
    }
    if let Some(id) = actions_job_id(url) {
        return failed_job_log(repo, id);
    }
    let id = actions_run_id(url)?;
    let bytes = gh(repo, vec!["run".into(), "view".into(), id.to_string(), "--log-failed".into()]).ok()?;
    fix_log_tail(&bytes)
}

fn fix_log_tail(bytes: &[u8]) -> Option<String> {
    let text = log_tail(bytes);
    let mut start = text.len().saturating_sub(4096);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    let tail = text[start..].trim_end();
    (!tail.is_empty()).then(|| tail.to_owned())
}

#[derive(Debug)]
pub struct SelectedCheckFix {
    pub name: String,
    pub url: Option<String>,
    pub log_tail: Option<String>,
}

#[derive(Debug)]
pub struct SelectedReviewFix {
    pub author: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub body: String,
}

pub fn format_ci_and_review_fix_prompt(
    pr_number: u64,
    pr_title: &str,
    checks: &[SelectedCheckFix],
    reviews: &[SelectedReviewFix],
) -> Option<String> {
    use std::fmt::Write as _;
    let request = match (checks.is_empty(), reviews.is_empty()) {
        (false, false) => "失敗したチェックと指摘",
        (false, true) => "失敗したチェック",
        (true, false) => "レビューの指摘",
        (true, true) => return None,
    };
    let mut prompt = format!("PR #{pr_number}「{pr_title}」の{request}を修正してください。");
    if !checks.is_empty() {
        prompt.push_str("\n\n## 失敗したチェック");
        for check in checks {
            let _ = write!(prompt, "\n\n- {}", check.name);
            if let Some(url) = &check.url {
                let _ = write!(prompt, "\n  {url}");
            }
            append_fix_log(&mut prompt, check.log_tail.as_deref());
        }
    }
    if !reviews.is_empty() {
        prompt.push_str("\n\n## レビューの指摘");
        for review in reviews {
            let _ = write!(prompt, "\n\n- {}", review.author);
            if let Some(path) = &review.path {
                let _ = write!(prompt, " · {path}");
                if let Some(line) = review.line {
                    let _ = write!(prompt, ":{line}");
                }
            }
            let _ = write!(prompt, "\n{}", review.body);
        }
    }
    Some(prompt)
}

pub fn format_failed_job_prompt(workflow: &str, run_id: u64, job_name: &str, log_tail: Option<&str>) -> String {
    let mut prompt = format!("Actions「{workflow}」（実行 #{run_id}）の失敗したジョブ「{job_name}」を修正してください。");
    append_fix_log(&mut prompt, log_tail);
    prompt
}

fn append_fix_log(prompt: &mut String, log: Option<&str>) {
    use std::fmt::Write as _;
    if let Some(log) = log.filter(|log| !log.is_empty()) {
        let longest = log.split(|ch| ch != '`').map(str::len).max().unwrap_or(0);
        let fence = "`".repeat(3.max(longest + 1));
        let _ = write!(prompt, "\n\n失敗ログ末尾\n{fence}text\n{log}\n{fence}");
    }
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

/// Issue への操作。GitHub の `gh issue` だけが対応する。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IssueEdit {
    Comment(String),
    Close,
    Reopen,
    Labels { add: Vec<String>, remove: Vec<String> },
    Assignees { add: Vec<String>, remove: Vec<String> },
}

/// `a, -b` のような入力を追加と削除に分ける。
pub fn split_changes(text: &str) -> (Vec<String>, Vec<String>) {
    let mut add = Vec::new();
    let mut remove = Vec::new();
    for item in text.split(|c: char| c == ',' || c == '、') {
        let item = item.trim();
        if let Some(name) = item.strip_prefix('-') {
            if !name.is_empty() {
                remove.push(name.to_owned());
            }
        } else if !item.is_empty() {
            add.push(item.trim_start_matches('+').to_owned());
        }
    }
    (add, remove)
}

fn issue_edit_args(number: u64, edit: &IssueEdit) -> Result<Vec<String>, String> {
    let number = number.to_string();
    let mut args: Vec<String> = vec!["issue".into()];
    match edit {
        IssueEdit::Comment(body) => {
            if body.trim().is_empty() {
                return Err("コメントを入力してください".into());
            }
            args.extend(["comment".into(), number, "--body".into(), body.clone()]);
        }
        IssueEdit::Close => args.extend(["close".into(), number]),
        IssueEdit::Reopen => args.extend(["reopen".into(), number]),
        IssueEdit::Labels { add, remove } | IssueEdit::Assignees { add, remove } => {
            if add.is_empty() && remove.is_empty() {
                return Err("変更がありません".into());
            }
            let (add_flag, remove_flag) = if matches!(edit, IssueEdit::Labels { .. }) {
                ("--add-label", "--remove-label")
            } else {
                ("--add-assignee", "--remove-assignee")
            };
            args.extend(["edit".into(), number]);
            if !add.is_empty() {
                args.extend([add_flag.into(), add.join(",")]);
            }
            if !remove.is_empty() {
                args.extend([remove_flag.into(), remove.join(",")]);
            }
        }
    }
    Ok(args)
}

pub fn edit_issue(repo: &Repository, number: u64, edit: &IssueEdit) -> Result<(), String> {
    if repo.host != GitHost::GitHub {
        return Err("この操作は GitHub でしか使えません".into());
    }
    gh(repo, issue_edit_args(number, edit)?).map(drop)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PullEdit {
    pub add_reviewers: Vec<String>,
    pub remove_reviewers: Vec<String>,
    pub add_labels: Vec<String>,
    pub remove_labels: Vec<String>,
}

fn pull_edit_args(number: u64, edit: &PullEdit) -> Result<Vec<String>, String> {
    let mut args = vec!["pr".into(), "edit".into(), number.to_string()];
    for (flag, names) in [
        ("--add-reviewer", &edit.add_reviewers),
        ("--remove-reviewer", &edit.remove_reviewers),
        ("--add-label", &edit.add_labels),
        ("--remove-label", &edit.remove_labels),
    ] {
        if names.is_empty() {
            continue;
        }
        let values = names.iter().map(|name| {
            let name = name.trim();
            if name.is_empty() || name.starts_with('-') {
                return Err("レビュアーまたはラベルの名前を確認してください");
            }
            // gh はラベルとレビュアーを CSV として読む。
            Ok(if name.contains([',', '"', '\r', '\n']) {
                format!("\"{}\"", name.replace('"', "\"\""))
            } else {
                name.to_owned()
            })
        }).collect::<Result<Vec<_>, _>>()?;
        args.extend([flag.into(), values.join(",")]);
    }
    if args.len() == 3 {
        return Err("変更を入力してください".into());
    }
    Ok(args)
}

pub fn edit_pull(repo: &Repository, number: u64, edit: &PullEdit) -> Result<(), String> {
    if repo.host != GitHost::GitHub {
        return Err("この操作は GitHub でしか使えません".into());
    }
    gh(repo, pull_edit_args(number, edit)?).map(drop)
}

/// リポジトリのメイン作業フォルダを取得する。
pub fn main_checkout(project: &ProjectDirectory) -> Result<ProjectDirectory, String> {
    let list = project_git::git(project, &["worktree", "list", "--porcelain", "-z"])?;
    let path = list.split(|byte| *byte == 0).next()
        .and_then(|field| field.strip_prefix(b"worktree "))
        .ok_or("メインの作業フォルダが見つかりません")?;
    ProjectDirectory::new(&crate::project_files::git_path(path), project.location.clone())
}

/// worktree の起点にするもの。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum WorktreeSource {
    Pull { number: u64, branch: String, fork: bool },
    Issue { number: u64 },
}

/// worktree を切る起点とブランチ名。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorktreeStart {
    pub base: String,
    pub branch: String,
}

/// PR は先頭コミットを取得して起点にし、Issue は既定ブランチを起点にする。
pub fn worktree_start(repo: &Repository, source: &WorktreeSource) -> Result<WorktreeStart, String> {
    let git = |args: &[&str]| project_git::git(&repo.project, args).map(|out| String::from_utf8_lossy(&out).trim().to_owned());
    match source {
        WorktreeSource::Pull { number, branch, fork } => {
            let refspec = match repo.host {
                GitHost::GitLab => format!("merge-requests/{number}/head"),
                GitHost::Bitbucket if *fork || branch.starts_with('-') => return Err("フォークの PR は取得できません".into()),
                GitHost::Bitbucket => branch.clone(),
                _ => format!("pull/{number}/head"),
            };
            git(&["fetch", "origin", &refspec])?;
            let base = git(&["rev-parse", "--verify", "FETCH_HEAD^{commit}"])?;
            let local = project_git::branches(&repo.project)?.ok_or(UNSUPPORTED_ORIGIN)?.local;
            let branch = if *fork || local.iter().any(|name| name == branch) {
                format!("pr-{number}")
            } else {
                branch.clone()
            };
            Ok(WorktreeStart { base, branch })
        }
        WorktreeSource::Issue { number } => worktree_branch_start(&repo.project, &format!("issue-{number}")),
    }
}

/// 既定ブランチ（リモートがあればそちら）から `branch` を始める。
pub fn worktree_branch_start(project: &ProjectDirectory, branch: &str) -> Result<WorktreeStart, String> {
    let git = |args: &[&str]| project_git::git(project, args).map(|out| String::from_utf8_lossy(&out).trim().to_owned());
    let default = pr_open::default_base(project);
    let remote = format!("origin/{default}");
    let base = if git(&["rev-parse", "--verify", "--quiet", &format!("{remote}^{{commit}}")]).is_ok() {
        remote
    } else {
        default
    };
    Ok(WorktreeStart { base, branch: safe_branch(branch) })
}

fn safe_branch(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '/') { c } else { '-' })
        .collect();
    let cleaned = cleaned.trim_matches(|c| c == '-' || c == '/').replace("//", "/");
    if cleaned.is_empty() { "issue".into() } else { cleaned }
}

/// 手で入力したリモートブランチやコミットが解決できるか確かめる。
pub fn resolve_start(project: &ProjectDirectory, text: &str) -> Result<String, String> {
    let text = text.trim();
    if text.is_empty() || text.starts_with('-') {
        return Err("起点を入力してください".into());
    }
    project_git::git(project, &["rev-parse", "--verify", "--quiet", &format!("{text}^{{commit}}")])
        .map(|_| text.to_owned())
        .map_err(|_| format!("{text} が見つかりません"))
}

pub fn switch_pull(repo: &Repository, number: u64, branch: &str, fork: bool) -> Result<(), String> {
    let branches = project_git::branches(&repo.project)?.ok_or(UNSUPPORTED_ORIGIN)?;
    if !fork && branches.local.iter().any(|local| local == branch) {
        project_git::switch(&repo.project, branch, false)
    } else {
        let name = if fork {
            format!("pr-{number}")
        } else {
            branch.into()
        };
        gh(
            repo,
            vec![
                "pr".into(),
                "checkout".into(),
                number.to_string(),
                format!("--branch={name}"),
            ],
        )
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::location::Location;
    use std::path::PathBuf;

    const ISSUE_LIST: &[u8] = include_bytes!("../tests/fixtures/github/cli-issue-list.json");
    const ISSUE_VIEW: &[u8] = include_bytes!("../tests/fixtures/github/cli-issue-view.json");
    const PR_LIST: &[u8] = include_bytes!("../tests/fixtures/github/cli-pr-list.json");
    const PR_VIEW: &[u8] = include_bytes!("../tests/fixtures/github/cli-pr-view.json");
    const RUN_LIST: &[u8] = include_bytes!("../tests/fixtures/github/hisyocode-run-list.json");
    const RUN_VIEW: &[u8] = include_bytes!("../tests/fixtures/github/hisyocode-run-view.json");

    fn pull_with_auto_merge() -> PullDetail {
        serde_json::from_str(r#"{
          "number":42,"title":"CI","headRefName":"fix","isCrossRepository":false,"url":"",
          "state":"OPEN","body":"","comments":[],"reviews":[],
          "autoMergeRequest":{"mergeMethod":"SQUASH","enabledAt":"2026-01-02T00:00:00Z","enabledBy":{"login":"octocat"}},
          "mergeStateStatus":"BEHIND","mergeable":"CONFLICTING","mergedAt":null,
          "isDraft":true,"reviewDecision":"REVIEW_REQUIRED","statusCheckRollup":[
            {"name":"build","status":"COMPLETED","conclusion":"FAILURE"},
            {"name":"test","status":"IN_PROGRESS"}
          ]
        }"#).unwrap()
    }

    #[test]
    fn auto_merge_deserializes_and_lists_every_waiting_condition() {
        let mut detail = pull_with_auto_merge();
        let request = detail.pull.auto_merge.as_ref().unwrap();
        assert_eq!(request.merge_method, "SQUASH");
        assert_eq!(request.enabled_at.as_deref(), Some("2026-01-02T00:00:00Z"));
        assert_eq!(request.enabled_by.as_ref().unwrap().login, "octocat");
        assert_eq!(detail.pull.merge_state_status, "BEHIND");
        assert_eq!(detail.pull.mergeable, "CONFLICTING");
        assert!(detail.pull.merged_at.is_none());

        let status = detail.auto_merge_status().unwrap();
        assert_eq!(status.method_label, "スカッシュ");
        assert_eq!(status.state, AutoMergeState::Waiting);
        assert_eq!(status.conditions, [
            "ドラフトのまま", "失敗したチェック 1 件", "実行中のチェック 1 件",
            "承認がまだありません", "競合があります", "ベースブランチより古いです",
        ]);

        detail.pull.is_draft = false;
        detail.pull.checks.clear();
        detail.pull.mergeable = "MERGEABLE".into();
        detail.pull.merge_state_status = "DIRTY".into();
        detail.pull.review_decision = Some("CHANGES_REQUESTED".into());
        assert_eq!(detail.auto_merge_status().unwrap().conditions, ["変更を依頼されています", "競合があります"]);
        detail.pull.review_decision = None;
        detail.pull.merge_state_status = "BLOCKED".into();
        assert_eq!(detail.auto_merge_status().unwrap().conditions, ["保護ルールの条件を満たしていません"]);
        detail.pull.merge_state_status = "CLEAN".into();
        assert_eq!(detail.auto_merge_status().unwrap().conditions, ["マージの実行を待っています"]);
    }

    #[test]
    fn auto_merge_distinguishes_merged_closed_and_untracked_pulls() {
        let mut detail = pull_with_auto_merge();
        detail.pull.state = "MERGED".into();
        assert_eq!(detail.auto_merge_status().unwrap().state, AutoMergeState::Merged);
        assert!(detail.auto_merge_status().unwrap().conditions.is_empty());
        detail.pull.state = "CLOSED".into();
        assert_eq!(detail.auto_merge_status().unwrap().state, AutoMergeState::Closed);
        assert!(detail.auto_merge_status().unwrap().conditions.is_empty());
        detail.pull.merged_at = serde_json::from_str(r#""2026-01-03T00:00:00Z""#).unwrap();
        assert_eq!(detail.auto_merge_status().unwrap().state, AutoMergeState::Merged);
        detail.pull.auto_merge = None;
        assert!(detail.auto_merge_status().is_none());
    }

    #[test]
    fn parses_action_job_and_run_ids() {
        let url = "https://github.com/o/r/actions/runs/12345/job/67890?pr=42#step:1:1";
        assert_eq!((actions_run_id(url), actions_job_id(url)), (Some(12345), Some(67890)));
        assert_eq!(actions_job_id("/actions/runs/17/jobs/99"), Some(99));
        assert_eq!(actions_job_id("/jobs/765"), Some(765));
        assert_eq!(actions_job_id("/actions/runs/17/attempts/2"), None);
        assert_eq!(actions_job_id("/actions/runs/no/job/3"), None);
        assert_eq!(actions_job_id("/actions/runs/3"), None);
        assert_eq!(actions_run_id("/jobs/765"), None);
        assert_eq!(actions_run_id("https://example.org/ci?redirect=/actions/runs/42"), None);
    }

    #[test]
    fn formats_selected_ci_checks_reviews_and_failed_jobs() {
        let checks = [
            SelectedCheckFix { name: "build".into(), url: Some("https://example.org/check/1".into()), log_tail: Some("失敗".into()) },
            SelectedCheckFix { name: "external".into(), url: None, log_tail: None },
        ];
        let reviews = [
            SelectedReviewFix { author: "octocat".into(), path: Some("src/lib.rs".into()), line: Some(12), body: "境界を確認".into() },
            SelectedReviewFix { author: "hubot".into(), path: None, line: None, body: "説明を追加".into() },
        ];
        assert!(format_ci_and_review_fix_prompt(42, "CI", &[], &[]).is_none());
        let check_prompt = format_ci_and_review_fix_prompt(42, "CI", &checks, &[]).unwrap();
        assert!(check_prompt.starts_with("PR #42「CI」の失敗したチェックを修正してください。"));
        assert!(check_prompt.contains("https://example.org/check/1"));
        assert!(check_prompt.contains("```text\n失敗\n```"));
        assert!(check_prompt.contains("external"));
        assert_eq!(check_prompt.matches("失敗ログ末尾").count(), 1);
        let review_prompt = format_ci_and_review_fix_prompt(42, "CI", &[], &reviews).unwrap();
        assert!(review_prompt.starts_with("PR #42「CI」のレビューの指摘を修正してください。"));
        assert!(review_prompt.contains("octocat · src/lib.rs:12\n境界を確認"));
        assert!(review_prompt.contains("hubot\n説明を追加"));
        let both = format_ci_and_review_fix_prompt(42, "CI", &checks, &reviews).unwrap();
        assert!(both.starts_with("PR #42「CI」の失敗したチェックと指摘を修正してください。"));
        assert!(both.contains(&check_prompt[check_prompt.find("\n\n").unwrap()..]));
        assert!(both.contains(&review_prompt[review_prompt.find("\n\n").unwrap()..]));
        let job = format_failed_job_prompt("CI", 99, "linux", Some("失敗\n```"));
        assert!(job.contains("Actions「CI」（実行 #99）の失敗したジョブ「linux」"));
        assert!(job.contains("````text\n失敗\n```\n````"));
        assert!(!format_failed_job_prompt("CI", 99, "linux", None).contains("失敗ログ末尾"));
    }

    #[cfg(unix)]
    #[test]
    fn fetches_failed_job_logs_with_fallback_and_skips_external_ci() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "HISYOCODE_TEST_FAILED_JOB_PROJECT";
        if let Some(cwd) = std::env::var_os(CHILD) {
            let repo = Repository {
                project: ProjectDirectory::new(std::path::Path::new(&cwd), Default::default()).unwrap(),
                host: GitHost::GitHub, slug: "github.com/o/r".into(), branch: None,
            };
            let check = |url: &str| Check {
                name: "build".into(), state: CheckState::Failed, url: Some(url.into()), run_id: actions_run_id(url),
            };
            assert_eq!(failed_check_log(&repo, &check("https://github.com/o/r/actions/runs/12/job/80")).as_deref(), Some("job failure"));
            assert_eq!(failed_check_log(&repo, &check("https://github.com/o/r/actions/runs/12/jobs/81")).as_deref(), Some("full job log"));
            assert_eq!(failed_check_log(&repo, &check("https://github.com/o/r/actions/runs/12")).as_deref(), Some("run failure"));
            assert_eq!(failed_check_log(&repo, &check("https://example.org/o/r/actions/runs/12/job/80")), None);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("gh");
        std::fs::write(&fake, r#"#!/bin/sh
[ "$PWD" = "$HISYOCODE_TEST_FAILED_JOB_PROJECT" ] || exit 20
case "$*" in
  'run view --job 80 --log-failed --repo github.com/o/r') printf 'job failure
' ;;
  'run view --job 81 --log-failed --repo github.com/o/r') exit 1 ;;
  'run view --job 81 --log --repo github.com/o/r') printf 'full job log
' ;;
  'run view 12 --log-failed --repo github.com/o/r') printf 'run failure
' ;;
  *) exit 21 ;;
esac
"#).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "github::tests::fetches_failed_job_logs_with_fallback_and_skips_external_ci"])
            .env(CHILD, dir.path()).env("HISYOCODE_GH", fake)
            .output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
    }

    #[test]
    fn stack_query_reads_head_and_conflict_with_legacy_defaults() {
        let query = Query::Pulls(PullFilter::Stack);
        let args = query.args();
        assert_eq!(&args[..4], ["pr", "list", "--state", "open"]);
        let fields = args.last().unwrap().split(',').collect::<Vec<_>>();
        assert!(["headRefOid", "mergeable", "mergeStateStatus", "statusCheckRollup"]
            .into_iter().all(|field| fields.contains(&field)));
        let Data::Pulls(plain) = parse(&query, PR_LIST).unwrap() else { panic!("missing PR list") };
        assert_eq!(plain[0].head_ref_oid, "");
        assert!(!plain[0].has_conflict());
        let Data::Pulls(stacked) = parse(&query, br#"[{
            "number": 42, "title": "Child", "headRefName": "two", "baseRefName": "one", "url": "",
            "isCrossRepository": false, "statusCheckRollup": [], "headRefOid": "abc",
            "mergeable": "MERGEABLE", "mergeStateStatus": "DIRTY"
        }]"#).unwrap() else { panic!("missing PR list") };
        assert_eq!(stacked[0].head_ref_oid, "abc");
        assert!(stacked[0].has_conflict());
    }

    #[test]
    fn pull_filters_build_gh_list_arguments() {
        for (filter, flags) in [
            (PullFilter::Open, &[][..]),
            (PullFilter::ReviewRequested, &["--search", "review-requested:@me"][..]),
            (PullFilter::Mine, &["--author", "@me"][..]),
        ] {
            let mut expected = vec!["pr", "list", "--state", "open", "--limit", "30"];
            expected.extend_from_slice(flags);
            expected.extend(["--json", PR_FIELDS]);
            assert_eq!(Query::Pulls(filter).args(), expected);
        }
    }

    #[test]
    fn pull_edit_rejects_empty_edits_and_invalid_names() {
        assert_eq!(pull_edit_args(7, &PullEdit::default()).unwrap_err(), "変更を入力してください");
        for name in ["", " ", "-", " --repo", "-reviewer"] {
            let name = || vec![name.to_owned()];
            for edit in [
                PullEdit { add_reviewers: name(), ..Default::default() },
                PullEdit { remove_reviewers: name(), ..Default::default() },
                PullEdit { add_labels: name(), ..Default::default() },
                PullEdit { remove_labels: name(), ..Default::default() },
            ] {
                assert!(pull_edit_args(7, &edit).is_err());
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn pull_edit_passes_all_changes_to_gh() {
        use std::os::unix::fs::PermissionsExt;
        const CHILD: &str = "HISYOCODE_TEST_PULL_EDIT_PROJECT";
        if let Some(cwd) = std::env::var_os(CHILD) {
            let repo = Repository {
                project: ProjectDirectory::new(std::path::Path::new(&cwd), Default::default()).unwrap(),
                host: GitHost::GitHub, slug: "github.com/o/r".into(), branch: None,
            };
            edit_pull(&repo, 7, &PullEdit {
                add_reviewers: vec!["alice".into(), "o/team".into()],
                remove_reviewers: vec!["bob".into()],
                add_labels: vec!["needs review".into()],
                remove_labels: vec!["old".into()],
            }).unwrap();
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let fake = dir.path().join("gh");
        std::fs::write(&fake, r#"#!/bin/sh
[ "$PWD" = "$HISYOCODE_TEST_PULL_EDIT_PROJECT" ] &&
[ "$#" -eq 13 ] &&
[ "$1:$2:$3" = 'pr:edit:7' ] &&
[ "$4:$5:$6:$7" = '--add-reviewer:alice,o/team:--remove-reviewer:bob' ] &&
[ "$8:$9:${10}:${11}" = '--add-label:needs review:--remove-label:old' ] &&
[ "${12}:${13}" = '--repo:github.com/o/r' ]
"#).unwrap();
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "github::tests::pull_edit_passes_all_changes_to_gh"])
            .env(CHILD, dir.path()).env("HISYOCODE_GH", fake)
            .output().unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}");
    }

    #[test]
    fn fix_log_tail_keeps_the_end_on_a_utf8_boundary() {
        let log = format!("old {}\n\x1b[31m失敗\x1b[0m", "あ".repeat(2000));
        let tail = fix_log_tail(log.as_bytes()).unwrap();
        assert!(tail.len() <= 4096);
        assert!(tail.starts_with('あ'));
        assert!(tail.ends_with("\n失敗"));
        assert!(!tail.contains('\x1b'));
        assert!(fix_log_tail(b"  ").is_none());
    }

    #[test]
    fn review_payload_carries_line_comments_and_rejects_empty_reviews() {
        let comment = LineComment {
            path: "src/a.rs".into(),
            line: 12,
            side: crate::pr_diff::Side::Right,
            body: "ここは分けたい".into(),
        };
        let payload = review_payload(ReviewEvent::RequestChanges, "全体", &[comment]).unwrap();
        assert_eq!(payload["event"], "REQUEST_CHANGES");
        assert_eq!(payload["comments"][0]["line"], 12);
        assert_eq!(payload["comments"][0]["side"], "RIGHT");
        assert!(review_payload(ReviewEvent::Comment, " ", &[]).is_err());
        assert!(review_payload(ReviewEvent::Approve, "", &[]).is_ok());
    }

    #[test]
    fn comment_reaction_id_prefers_rest_node_id_and_ignores_numeric_ids() {
        let rest: Comment = serde_json::from_str(r#"{"id":5,"node_id":"PRRC_x","body":"b","user":null}"#).unwrap();
        assert_eq!(rest.reaction_id(), Some("PRRC_x"));
        let view: Comment = serde_json::from_str(r#"{"id":"IC_y","body":"b","author":null}"#).unwrap();
        assert_eq!(view.reaction_id(), Some("IC_y"));
        let plain: Comment = serde_json::from_str(r#"{"id":7,"body":"b","author":null}"#).unwrap();
        assert_eq!(plain.reaction_id(), None);
    }

    #[test]
    fn project_board_groups_items_by_status_columns() {
        let view = r#"{"id":"PVT_1","number":3,"title":"Roadmap","url":"u"}"#;
        let fields = r#"{"fields":[{"id":"F0","name":"Title","type":"ProjectV2Field"},{"id":"F1","name":"Status","type":"ProjectV2SingleSelectField","options":[{"id":"o1","name":"Todo"},{"id":"o2","name":"Done"}]}],"totalCount":2}"#;
        let items = r#"{"items":[{"id":"I1","title":"直す","status":"Todo","content":{"type":"Issue","number":9,"url":"https://github.com/example-repo/app/issues/9","repository":"example-repo/app","title":"直す"}},{"id":"I2","title":"メモ","content":{"type":"DraftIssue"}}],"totalCount":2}"#;
        let board = parse_board(view.as_bytes(), fields.as_bytes(), items.as_bytes()).unwrap();
        assert_eq!((board.id.as_str(), board.status_field.as_deref()), ("PVT_1", Some("F1")));
        assert_eq!(board.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>(), ["Todo", "Done"]);
        assert_eq!(board.items[0].number, Some(9));
        assert_eq!(board.items[1].status, None);
        assert_eq!(parse_projects(r#"{"projects":[{"number":3,"title":"Roadmap"}],"totalCount":1}"#.as_bytes()).unwrap().len(), 1);
    }

    #[test]
    fn issue_edits_become_gh_arguments() {
        let args = |edit| issue_edit_args(7, &edit).unwrap();
        assert_eq!(args(IssueEdit::Close), ["issue", "close", "7"]);
        assert_eq!(args(IssueEdit::Reopen), ["issue", "reopen", "7"]);
        assert_eq!(
            args(IssueEdit::Comment("確認しました".into())),
            ["issue", "comment", "7", "--body", "確認しました"]
        );
        let (add, remove) = split_changes("bug, -wontfix, +help, good first issue");
        assert_eq!(
            (add.as_slice(), remove.as_slice()),
            (&["bug".to_owned(), "help".to_owned(), "good first issue".to_owned()][..], &["wontfix".to_owned()][..])
        );
        assert_eq!(
            args(IssueEdit::Labels { add, remove }),
            ["issue", "edit", "7", "--add-label", "bug,help,good first issue", "--remove-label", "wontfix"]
        );
        assert_eq!(
            args(IssueEdit::Assignees { add: vec!["@me".into()], remove: Vec::new() }),
            ["issue", "edit", "7", "--add-assignee", "@me"]
        );
        assert!(issue_edit_args(7, &IssueEdit::Comment("  ".into())).is_err());
        assert!(issue_edit_args(7, &IssueEdit::Labels { add: Vec::new(), remove: Vec::new() }).is_err());
    }

    #[test]
    fn parses_issue_list_and_view() {
        let query = Query::Issues(IssueFilter::Open, String::new());
        let Data::Issues(empty) = parse(
            &query,
            include_bytes!("../tests/fixtures/github/hisyocode-issue-list.json"),
        )
        .unwrap() else {
            panic!("expected issues")
        };
        assert!(empty.is_empty());
        let Data::Issues(issues) = parse(&query, ISSUE_LIST).unwrap() else {
            panic!("expected issues")
        };
        let issue = &issues[0];
        assert_eq!(issue.number, 15179);
        assert!(issue.author.is_some());
        assert!(!issue.labels.is_empty());
        assert!(issue.updated_at.ends_with('Z'));
        assert_eq!(issue.state, "OPEN");
        assert!(!issue.url.is_empty());
        let Data::Issue(view) = parse(&Query::Issue(15179), ISSUE_VIEW).unwrap() else {
            panic!("expected issue")
        };
        assert_eq!(issue.url, view.url);
        assert_eq!(view.title, issue.title);
        assert!(!view.body.is_empty());
        assert_eq!(view.comments.len(), 2);
        assert_eq!(view.state, "");
        assert!(view.author.is_none());
        assert_eq!(view.updated_at, "");
        assert!(view.labels.is_empty());
        assert!(view.comments[0].author.is_some());
    }

    #[test]
    fn parses_issue_and_pull_links() {
        assert_eq!(
            parse_link("https://github.com/coil398/hisyocode/issues/12"),
            Some(("github.com/coil398/hisyocode".into(), Query::Issue(12)))
        );
        assert_eq!(
            parse_link("https://github.com/coil398/hisyocode/pull/7#issuecomment-1"),
            Some(("github.com/coil398/hisyocode".into(), Query::Pull(7)))
        );
        assert!(parse_link("https://github.com/coil398/hisyocode").is_none());
        assert!(parse_link("https://github.com/coil398/hisyocode/pull/7/files").is_none());
        assert!(parse_link("https://example.com/a/b/issues/1").is_none());
        assert!(parse_link("https://github.com/a/b/issues/x").is_none());
    }

    #[test]
    fn parses_pr_list_and_view_and_does_not_pin_an_unrelated_fork() {
        let Data::Pulls(empty) = parse(
            &Query::Pulls(PullFilter::Open),
            include_bytes!("../tests/fixtures/github/hisyocode-pr-list.json"),
        )
        .unwrap() else {
            panic!("expected pulls")
        };
        assert!(empty.is_empty());
        let Data::Pulls(pulls) = parse(&Query::Pulls(PullFilter::Open), PR_LIST).unwrap() else {
            panic!("expected pulls")
        };
        let pr = &pulls[0];
        assert_eq!(pr.number, 15183);
        assert!(pr.is_cross_repository);
        assert!(!pr.is_branch(&pr.head_ref_name));
        assert!(!pr.is_draft);
        assert_eq!(pr.updated_at, "");
        assert_eq!(pr.additions, 0);
        assert_eq!(pr.deletions, 0);
        assert_eq!(pr.changed_files, 0);
        assert_eq!(pr.base_ref_name, "");
        assert_eq!(pr.state, "");
        assert_eq!(
            pr.check_counts(),
            CheckCounts {
                passed: 2,
                failed: 0,
                pending: 0,
                skipped: 5
            }
        );
        assert_eq!(pr.checks_state(), CheckState::Passed);
        let Data::Pull(detail) = parse(&Query::Pull(15183), PR_VIEW).unwrap() else {
            panic!("expected pull")
        };
        assert_eq!(detail.pull.number, pr.number);
        assert_eq!(detail.pull.changed_files, 4);
        assert_eq!(
            detail.pull.review_decision.as_deref(),
            Some("REVIEW_REQUIRED")
        );
        assert!(!detail.body.is_empty());
        assert_eq!(detail.reviews.len(), 1);
        assert_eq!(detail.comments.len(), 1);
    }

    #[test]
    fn parses_pull_detail_timeline_fields_and_defaults_legacy_json() {
        let json = serde_json::json!({
            "number": 7,
            "title": "PR title",
            "headRefName": "feature",
            "headRefOid": "deadbeef",
            "author": {"login": "author"},
            "reviewDecision": "APPROVED",
            "statusCheckRollup": [],
            "url": "https://github.com/org/repo/pull/7",
            "isCrossRepository": false,
            "body": "PR body",
            "comments": [{"body": "Nice", "reactionGroups": [{"content": "THUMBS_UP", "users": {"totalCount": 3}}]}],
            "reviews": [],
            "createdAt": "2026-12-01T10:00:00Z",
            "labels": [{"name": "bug"}],
            "reviewRequests": [
                {"__typename": "User", "login": "alice"},
                {"__typename": "Team", "name": "core", "slug": "core"}
            ],
            "latestReviews": [{"author": {"login": "bob"}, "state": "APPROVED"}],
            "commits": [{
                "oid": "abc123",
                "messageHeadline": "Fix the thing",
                "committedDate": "2026-12-01T09:00:00Z",
                "authors": [{"login": "carol", "name": "Carol", "email": "carol@example.com"}]
            }]
        });
        let Data::Pull(detail) = parse(&Query::Pull(7), &serde_json::to_vec(&json).unwrap()).unwrap() else {
            panic!("expected pull")
        };
        assert_eq!(detail.pull.number, 7);
        assert_eq!(detail.pull.head_ref_oid, "deadbeef");
        assert_eq!(detail.comments[0].reaction_groups[0].content, "THUMBS_UP");
        assert_eq!(detail.comments[0].reaction_groups[0].users.total_count, 3);
        assert_eq!(detail.created_at, "2026-12-01T10:00:00Z");
        assert_eq!(detail.labels[0].name, "bug");
        assert_eq!(detail.review_requests[0].login, "alice");
        assert_eq!(detail.review_requests[1].login, "core");
        assert_eq!(detail.latest_reviews[0].state, "APPROVED");
        assert_eq!(detail.latest_reviews[0].author.as_ref().unwrap().login, "bob");
        assert_eq!(detail.commits[0].oid, "abc123");
        assert_eq!(detail.commits[0].message_headline, "Fix the thing");
        assert_eq!(detail.commits[0].committed_date, "2026-12-01T09:00:00Z");
        assert_eq!(detail.commits[0].authors[0].login, "carol");

        let legacy = serde_json::json!({
            "number": 8,
            "title": "Old PR",
            "headRefName": "main",
            "author": null,
            "reviewDecision": null,
            "statusCheckRollup": [],
            "url": "https://github.com/org/repo/pull/8",
            "isCrossRepository": false,
            "body": "",
            "comments": [],
            "reviews": []
        });
        let Data::Pull(detail) = parse(&Query::Pull(8), &serde_json::to_vec(&legacy).unwrap()).unwrap() else {
            panic!("expected pull")
        };
        assert_eq!(detail.created_at, "");
        assert_eq!(detail.pull.head_ref_oid, "");
        assert!(detail.comments.is_empty());
        assert!(detail.labels.is_empty());
        assert!(detail.review_requests.is_empty());
        assert!(detail.latest_reviews.is_empty());
        assert!(detail.commits.is_empty());
    }

    #[test]
    fn reaction_api_mapping_covers_supported_reactions() {
        assert_eq!(Reaction::ALL.map(Reaction::emoji), ["👍", "❤️", "🎉", "👀"]);
        assert_eq!(Reaction::from_api("THUMBS_UP"), Some(Reaction::ThumbsUp));
        assert_eq!(Reaction::from_api("HEART"), Some(Reaction::Heart));
        assert_eq!(Reaction::from_api("HOORAY"), Some(Reaction::Hooray));
        assert_eq!(Reaction::from_api("EYES"), Some(Reaction::Eyes));
        assert_eq!(Reaction::from_api("THUMBS_DOWN"), None);
    }

    #[test]
    fn legacy_issue_and_pull_fields_default_and_check_counts_distinguish_states() {
        let issue: IssueDetail =
            serde_json::from_str(r#"{"number":1,"title":"x","url":"u","body":"","comments":[]}"#)
                .unwrap();
        assert_eq!(issue.state, "");
        assert!(issue.author.is_none());
        assert!(issue.labels.is_empty());
        let pull: Pull = serde_json::from_str(r#"{"number":1,"title":"x","headRefName":"b","author":null,"reviewDecision":null,"statusCheckRollup":[{"__typename":"CheckRun","name":"a","status":"COMPLETED","conclusion":"SUCCESS"},{"__typename":"CheckRun","name":"b","status":"COMPLETED","conclusion":"FAILURE"},{"__typename":"CheckRun","name":"c","status":"IN_PROGRESS","conclusion":null},{"__typename":"CheckRun","name":"d","status":"COMPLETED","conclusion":"SKIPPED"}],"url":"u","isCrossRepository":false}"#).unwrap();
        assert!(!pull.is_draft);
        assert_eq!(pull.updated_at, "");
        assert_eq!(pull.check_counts().total(), 4);
        assert_eq!(pull.check_counts().failed, 1);
        assert_eq!(
            pull.check_counts(),
            CheckCounts {
                passed: 1,
                failed: 1,
                pending: 1,
                skipped: 1
            }
        );

        let pull: Pull = serde_json::from_str(r#"{"number":2,"title":"y","headRefName":"topic","author":null,"reviewDecision":null,"statusCheckRollup":[],"url":"u","isCrossRepository":false,"isDraft":true,"updatedAt":"2026-11-30T07:30:00Z","additions":12,"deletions":4,"changedFiles":3,"baseRefName":"main","state":"OPEN"}"#).unwrap();
        assert!(pull.is_draft);
        assert_eq!(pull.updated_at, "2026-11-30T07:30:00Z");
        assert_eq!(
            (pull.additions, pull.deletions, pull.changed_files),
            (12, 4, 3)
        );
        assert_eq!(pull.base_ref_name, "main");
        assert_eq!(pull.state, "OPEN");

        let issue: IssueDetail = serde_json::from_str(r#"{"number":9,"title":"z","url":"u","body":"","comments":[],"state":"CLOSED","author":{"login":"alice"},"updatedAt":"2026-11-30T07:30:00Z","labels":[{"name":"bug"}]}"#).unwrap();
        assert_eq!(issue.state, "CLOSED");
        assert_eq!(
            issue.author.as_ref().map(|author| author.login.as_str()),
            Some("alice")
        );
        assert_eq!(issue.updated_at, "2026-11-30T07:30:00Z");
        assert_eq!(issue.labels[0].name, "bug");
    }

    #[test]
    fn parses_run_list_and_job_ids() {
        let Data::Runs(runs) = parse(&Query::Runs(None), RUN_LIST).unwrap() else {
            panic!("expected runs")
        };
        let run = &runs[0];
        assert_eq!(run.database_id, 46157369353);
        assert!(run.failed());
        assert_eq!(run.elapsed_seconds(0), Some(569));
        assert!(!runs[1].failed());
        let Data::Run(view, None) = parse(&Query::Run(run.database_id), RUN_VIEW).unwrap() else {
            panic!("expected run")
        };
        assert_eq!(view.run.database_id, run.database_id);
        assert_eq!(view.jobs[0].database_id, 141016888026);
        assert_eq!(view.jobs[1].database_id, 141016888236);
        assert_eq!(
            Query::JobLog(view.jobs[1].database_id).args(),
            ["run", "view", "--job", "141016888236", "--log"],
        );
        assert!(view.jobs.iter().any(|job| {
            job.conclusion == "failure" && job.steps.iter().any(|step| step.conclusion == "failure")
        }));
        let lines = (1..=100).map(|n| format!("line {n}\n")).collect::<String>();
        let tail = log_tail(lines.as_bytes());
        assert_eq!(tail.lines().count(), 80);
        assert!(tail.starts_with("line 21\n"));
        assert!(tail.ends_with("line 100"));
        assert_eq!(log_tail(b"\x1b[31merror\x1b[0m\n"), "error");
    }

    #[test]
    fn job_log_keeps_all_lines_and_strips_ansi_codes() {
        let long_line = "出力".repeat(5_000);
        let text = format!(
            "\x1b[31mfirst\x1b[0m\r\n\n{long_line}\n{}",
            "step\n".repeat(100)
        );
        let Data::JobLog(lines) = parse(&Query::JobLog(42), text.as_bytes()).unwrap() else {
            panic!("expected job log");
        };
        assert_eq!(lines.len(), 103);
        assert_eq!(&lines[..3], &["first", "", &long_line]);
        assert_eq!(lines.last().unwrap(), "step");
        assert!(log_lines(b"").is_empty());
    }

    #[test]
    fn constructs_native_and_wsl_commands_without_interpolating_search() {
        let mut repo = Repository {
            project: ProjectDirectory {
                cwd: PathBuf::from("/work with spaces"),
                location: Location::Native,
            },
            slug: "github.com/coil398/hisyocode".into(),
            host: GitHost::GitHub,
            branch: None,
        };
        let query = Query::Issues(IssueFilter::Assigned, "$(stuff) label:bug".into());
        let native = gh_launch(&repo, "gh", query.args(), HostOs::Unix).unwrap();
        assert_eq!(native.program, "gh");
        assert_eq!(native.cwd.as_deref(), Some(repo.project.cwd.as_path()));
        assert_eq!(
            native.args,
            [
                "issue",
                "list",
                "--state",
                "open",
                "--limit",
                "30",
                "--json",
                ISSUE_FIELDS,
                "--assignee=@me",
                "--search=$(stuff) label:bug",
                "--repo",
                "github.com/coil398/hisyocode"
            ]
        );
        assert!(native
            .env
            .contains(&("GH_PROMPT_DISABLED".into(), "1".into())));
        repo.project.location = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        let wsl = gh_launch(&repo, "gh", query.args(), HostOs::Windows).unwrap();
        assert_eq!(wsl.program, "wsl.exe");
        assert_eq!(wsl.cwd, None);
        assert_eq!(
            wsl.args[..8],
            [
                "-d",
                "Ubuntu",
                "--cd",
                "/work with spaces",
                "--exec",
                "bash",
                "-lc",
                r#"exec "$0" "$@""#
            ]
        );
        assert!(wsl
            .args
            .ends_with(&[vec!["gh".into()], native.args].concat()));
    }

    #[test]
    fn identifies_github_origin_without_exposing_url_credentials() {
        for origin in [
            "git@github.com:Coil398/hisyocode.git",
            "ssh://git@github.com:22/coil398/hisyocode.git",
            "https://user:example-secret@github.com/coil398/hisyocode",
            "ssh://git@ssh.github.com:443/coil398/hisyocode.git",
        ] {
            assert_eq!(
                origin_repository(origin, |_| false),
                Some((GitHost::GitHub, "github.com/coil398/hisyocode".into()))
            );
        }
        assert!(
            origin_repository("git@github.com.example.net:coil398/hisyocode.git", |_| {
                false
            })
            .is_none()
        );
        assert!(
            origin_repository("https://github.com/coil398/hisyocode/extra", |_| false).is_none()
        );
    }

    #[test]
    fn ignores_local_origin_paths_with_git_hosts_and_colons() {
        for origin in [
            "/tmp/github.com:owner/repo",
            "dir/user@github.com:owner/repo",
        ] {
            assert!(origin_repository(origin, |_| false).is_none(), "{origin}");
        }
    }

    #[test]
    fn identifies_gitea_forgejo_and_bitbucket_origins() {
        assert_eq!(
            origin_repository("https://gitea.example.com/org/app.git", |_| false),
            Some((GitHost::Gitea, "gitea.example.com/org/app".into()))
        );
        assert_eq!(
            origin_repository("git@codeberg.org:user/app.git", |_| false),
            Some((GitHost::Forgejo, "codeberg.org/user/app".into()))
        );
        assert_eq!(
            origin_repository("git@bitbucket.org:team/app.git", |_| false),
            Some((GitHost::Bitbucket, "bitbucket.org/team/app".into()))
        );
        assert!(origin_repository("https://bitbucket.org/team/app/extra", |_| false).is_none());
    }

    #[test]
    fn identifies_gitlab_origin_with_nested_namespace_and_web_port() {
        for origin in [
            "https://user:example-secret@gitlab.example.com/Org/Sub/App.git",
            "ssh://git@gitlab.example.com:2222/Org/Sub/App.git",
            "git@gitlab.example.com:Org/Sub/App.git",
        ] {
            assert_eq!(
                origin_repository(origin, |_| false),
                Some((GitHost::GitLab, "gitlab.example.com/Org/Sub/App".into()))
            );
        }
        assert_eq!(
            origin_repository("https://gitlab.example.com:8443/group/app", |_| false),
            Some((GitHost::GitLab, "gitlab.example.com:8443/group/app".into()))
        );
        assert!(origin_repository("https://gitlab.com/group/../app", |_| false).is_none());
        assert_eq!(
            origin_repository("ssh://git@salsa.debian.org/Org/Team/App.git", |host| host
                == "salsa.debian.org"),
            Some((GitHost::GitLab, "salsa.debian.org/Org/Team/App".into()))
        );
    }

    #[test]
    fn worktree_start_resolves_commits_and_issue_base() {
        let dir = tempfile::Builder::new().prefix("worktree-start").tempdir().unwrap();
        let project = ProjectDirectory::new(dir.path(), Location::Native).unwrap();
        let git = |args: &[&str]| project_git::git(&project, args).unwrap();
        git(&["init", "-q", "-b", "main"]);
        std::fs::write(dir.path().join("a"), "a").unwrap();
        git(&["add", "."]);
        git(&["-c", "user.name=QA", "-c", "user.email=qa@example.invalid", "commit", "-qm", "first"]);
        let head = String::from_utf8(git(&["rev-parse", "HEAD"])).unwrap();
        assert_eq!(resolve_start(&project, &head[..8]).unwrap(), head[..8]);
        assert!(resolve_start(&project, "origin/missing").is_err());
        assert!(resolve_start(&project, "--output=x").is_err());
        let repo = Repository { project, host: GitHost::GitHub, slug: "github.com/example-repo/app".into(), branch: None };
        let start = worktree_start(&repo, &WorktreeSource::Issue { number: 7 }).unwrap();
        assert_eq!(start, WorktreeStart { base: "main".into(), branch: "issue-7".into() });
        let named = worktree_branch_start(&repo.project, "coil/eng-12: 直す").unwrap();
        assert_eq!(named.branch, "coil/eng-12");
    }
}
