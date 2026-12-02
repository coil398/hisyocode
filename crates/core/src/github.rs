//! Read the GitHub repository at origin using the project's own gh CLI.

use std::process::{Command, ExitStatus};
use std::time::Instant;

use serde::{de::DeserializeOwned, Deserialize};

use crate::agent::location::{self, HostOs, LaunchSpec};
use crate::pr_open::{self, Check, CheckState};
use crate::terminal::ProjectDirectory;
use crate::{githost, project_git};

pub const NOT_GITHUB: &str = "GitHub のリポジトリではありません";
const NOT_LOGGED_IN: &str =
    "gh にログインしていません（設定→プロバイダーではなく gh auth login が必要）";

pub fn timestamp_ms(iso: &str) -> Option<u64> {
    crate::scan::datetime_ms(iso)
}

const ISSUE_FIELDS: &str = "number,title,labels,author,updatedAt,url,state";
const PR_FIELDS: &str = "number,title,headRefName,author,reviewDecision,statusCheckRollup,url,isCrossRepository,isDraft,updatedAt,additions,deletions,changedFiles,baseRefName,state";
const PR_DETAIL_FIELDS: &str = "number,title,headRefName,author,reviewDecision,statusCheckRollup,url,isCrossRepository,body,changedFiles,reviews,comments,isDraft,updatedAt,additions,deletions,baseRefName,state";
const RUN_FIELDS: &str =
    "databaseId,workflowName,status,conclusion,headBranch,event,createdAt,startedAt,updatedAt,url";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repository {
    pub project: ProjectDirectory,
    pub slug: String,
    pub branch: Option<String>,
}

pub fn repository(project: &ProjectDirectory) -> Result<Repository, String> {
    let root = project_git::git(project, &["rev-parse", "--show-toplevel"]).map_err(|error| {
        if error.contains("not a git repository") {
            NOT_GITHUB.into()
        } else {
            error
        }
    })?;
    let root = crate::project_files::git_path(root.strip_suffix(b"\n").unwrap_or(&root));
    let project = ProjectDirectory::new(&root, project.location.clone())?;
    let origin = project_git::git(&project, &["remote", "get-url", "origin"]).map_err(|error| {
        if error.contains("No such remote") {
            NOT_GITHUB.into()
        } else {
            error
        }
    })?;
    let slug = github_slug(String::from_utf8_lossy(&origin).trim()).ok_or(NOT_GITHUB)?;
    let branch = project_git::git(&project, &["branch", "--show-current"])?;
    let branch = String::from_utf8_lossy(&branch).trim().to_owned();
    Ok(Repository {
        project,
        slug,
        branch: (!branch.is_empty()).then_some(branch),
    })
}

fn github_slug(origin: &str) -> Option<String> {
    let (host, path) = if let Some((_, address)) = origin.split_once("://") {
        let (authority, path) = address.split_once('/')?;
        (authority.rsplit('@').next()?.split(':').next()?, path)
    } else {
        let (address, path) = origin.split_once(':')?;
        (address.rsplit('@').next()?, path)
    };
    if githost::detect(host) != githost::GitHost::GitHub {
        return None;
    }
    let host = if host.eq_ignore_ascii_case("ssh.github.com") {
        "github.com"
    } else {
        host
    };
    let path = path.trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    let valid = |part: &str| {
        !part.is_empty()
            && !matches!(part, "." | "..")
            && part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    };
    (valid(owner) && valid(repo)).then(|| format!("{host}/{owner}/{repo}").to_ascii_lowercase())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum IssueFilter {
    #[default]
    Open,
    Closed,
    Assigned,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Query {
    Issues(IssueFilter, String),
    Pulls,
    BranchPull(String),
    Runs(Option<String>),
    Issue(u64),
    Pull(u64),
    Run(u64),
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
            Self::Pulls => vec![
                "pr", "list", "--state", "open", "--limit", "30", "--json", PR_FIELDS,
            ],
            Self::BranchPull(_) => vec!["pr", "list", "--state", "open", "--json", PR_FIELDS],
            Self::Runs(_) => vec!["run", "list", "--limit", "30", "--json", RUN_FIELDS],
            Self::Issue(_) => vec![
                "issue",
                "view",
                "--json",
                "number,title,body,comments,url,state,author,updatedAt,labels",
            ],
            Self::Pull(_) => vec!["pr", "view", "--json", PR_DETAIL_FIELDS],
            Self::Run(id) => {
                return vec![
                    "run".into(),
                    "view".into(),
                    id.to_string(),
                    "--json".into(),
                    format!("{RUN_FIELDS},jobs"),
                ];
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
            Self::Issue(number) | Self::Pull(number) => args.push(number.to_string()),
            Self::Pulls | Self::Runs(None) | Self::Run(_) => {}
        }
        args
    }
}

#[derive(Debug, PartialEq, Deserialize)]
pub struct User {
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

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Comment {
    #[serde(alias = "user")]
    pub author: Option<User>,
    pub body: String,
    #[serde(default, alias = "created_at", alias = "submittedAt")]
    pub created_at: Option<String>,
    #[serde(default)]
    pub path: Option<String>,
    #[serde(default)]
    pub line: Option<u64>,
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

#[derive(Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pull {
    pub number: u64,
    pub title: String,
    pub head_ref_name: String,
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
}

fn checks<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Check>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(|items| pr_open::parse_checks(&items))
}

impl Pull {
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
    #[serde(skip)]
    pub inline: Option<Result<Vec<Comment>, String>>,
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
    Run(RunDetail, Option<Result<String, String>>),
}

fn json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|err| format!("gh の応答を読めません（{err}）"))
}

fn parse(query: &Query, bytes: &[u8]) -> Result<Data, String> {
    Ok(match query {
        Query::Issues(..) => Data::Issues(json(bytes)?),
        Query::Pulls | Query::BranchPull(_) => Data::Pulls(json(bytes)?),
        Query::Runs(_) => Data::Runs(json(bytes)?),
        Query::Issue(_) => Data::Issue(json(bytes)?),
        Query::Pull(_) => Data::Pull(json(bytes)?),
        Query::Run(_) => Data::Run(json(bytes)?, None),
    })
}

fn gh_launch(
    repo: &Repository,
    program: &str,
    mut args: Vec<String>,
    host: HostOs,
) -> Result<LaunchSpec, String> {
    if args[0] != "api" {
        args.extend(["--repo".into(), repo.slug.clone()]);
    }
    let args: Vec<_> = args.iter().map(String::as_str).collect();
    project_git::launch(&repo.project, program, &args, host)
}

fn gh_command(repo: &Repository, args: Vec<String>) -> Result<Command, String> {
    crate::project_files::filesystem_root(&repo.project)?;
    let launch = gh_launch(repo, &pr_open::gh_bin(), args, HostOs::current())?;
    let mut command = crate::sys::cmd(&launch.program);
    location::apply_to_command(&launch, &mut command);
    Ok(command)
}

fn gh_error(status: ExitStatus, stderr: &[u8]) -> String {
    let error = String::from_utf8_lossy(stderr);
    if status.code() == Some(4)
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

fn gh(repo: &Repository, args: Vec<String>) -> Result<Vec<u8>, String> {
    let action = format!("{} {}", args[0], args[1]);
    let started = Instant::now();
    let result = gh_command(repo, args)?.output().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            "gh が見つかりません".into()
        } else {
            error.to_string()
        }
    });
    crate::dlog::kv(
        "github.gh",
        &[
            ("repo", &repo.slug),
            ("command", &action),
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
    let output = result?;
    output
        .status
        .success()
        .then_some(output.stdout)
        .ok_or_else(|| gh_error(output.status, &output.stderr))
}

pub fn read(repo: &Repository, query: &Query) -> Result<Data, String> {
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

fn log_tail(bytes: &[u8]) -> String {
    let bytes = &bytes[bytes.len().saturating_sub(24 * 1024)..];
    let text = String::from_utf8_lossy(bytes);
    let start = text
        .match_indices('\n')
        .rev()
        .nth(80)
        .map_or(0, |(i, _)| i + 1);
    // Workflow stdout can include ANSI terminal escapes. The panel renders plain text.
    let mut raw = text[start..].trim_end();
    let mut cleaned = String::new();
    while let Some((before, escape)) = raw.split_once("\x1b[") {
        cleaned.push_str(before);
        raw = escape
            .bytes()
            .position(|c| (0x40..=0x7e).contains(&c))
            .map_or("", |end| &escape[end + 1..]);
    }
    cleaned.push_str(raw);
    cleaned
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

pub fn switch_pull(repo: &Repository, number: u64, branch: &str, fork: bool) -> Result<(), String> {
    let branches = project_git::branches(&repo.project)?.ok_or(NOT_GITHUB)?;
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
    fn parses_pr_list_and_view_and_does_not_pin_an_unrelated_fork() {
        let Data::Pulls(empty) = parse(
            &Query::Pulls,
            include_bytes!("../tests/fixtures/github/hisyocode-pr-list.json"),
        )
        .unwrap() else {
            panic!("expected pulls")
        };
        assert!(empty.is_empty());
        let Data::Pulls(pulls) = parse(&Query::Pulls, PR_LIST).unwrap() else {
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
    fn parses_run_list_view_and_failed_log_tail() {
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
    fn constructs_native_and_wsl_commands_without_interpolating_search() {
        let mut repo = Repository {
            project: ProjectDirectory {
                cwd: PathBuf::from("/work with spaces"),
                location: Location::Native,
            },
            slug: "github.com/coil398/hisyocode".into(),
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
                github_slug(origin).as_deref(),
                Some("github.com/coil398/hisyocode")
            );
        }
        assert!(github_slug("git@github.com.example.net:coil398/hisyocode.git").is_none());
        assert!(github_slug("https://github.com/coil398/hisyocode/extra").is_none());
    }
}
