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

pub const UNSUPPORTED_ORIGIN: &str = "GitHub・GitLab の origin が見つからない";
pub const GITHUB_ACTIONS_ONLY: &str = "Actions は GitHub 用";
const NOT_LOGGED_IN: &str =
    "gh にログインしていない（設定→プロバイダーではなく gh auth login が必要）";

const ISSUE_FIELDS: &str = "number,title,labels,author,updatedAt,url,state";
const PR_FIELDS: &str =
    "number,title,headRefName,author,reviewDecision,statusCheckRollup,url,isCrossRepository";
const PR_DETAIL_FIELDS: &str = "number,title,headRefName,author,reviewDecision,statusCheckRollup,url,isCrossRepository,body,changedFiles,reviews,comments";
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

fn origin_repository(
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

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Query {
    Issues(IssueFilter, String),
    Pulls,
    BranchPull(String),
    Runs(Option<String>),
    Issue(u64),
    Pull(u64),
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
            Self::Pulls => vec![
                "pr", "list", "--state", "open", "--limit", "30", "--json", PR_FIELDS,
            ],
            Self::BranchPull(_) => vec!["pr", "list", "--state", "open", "--json", PR_FIELDS],
            Self::Runs(_) => vec!["run", "list", "--limit", "30", "--json", RUN_FIELDS],
            Self::Issue(_) => vec!["issue", "view", "--json", "number,title,body,comments,url"],
            Self::Pull(_) => vec!["pr", "view", "--json", PR_DETAIL_FIELDS],
            Self::Run(id) => {
                return vec![
                    "run".into(),
                    "view".into(),
                    id.to_string(),
                    "--json".into(),
                    format!("{RUN_FIELDS},jobs"),
                ]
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
            Self::Issue(number) | Self::Pull(number) => args.push(number.to_string()),
            Self::Pulls | Self::Runs(None) | Self::Run(_) | Self::JobLog(_) => {}
        }
        args
    }
}

#[derive(Debug, Deserialize)]
pub struct User {
    pub login: String,
}

#[derive(Debug, Deserialize)]
pub struct Label {
    pub name: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub labels: Vec<Label>,
    pub author: Option<User>,
    pub updated_at: String,
    #[serde(default)]
    pub url: String,
}

#[derive(Debug, Deserialize)]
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

#[derive(Debug, Deserialize)]
pub struct IssueDetail {
    pub number: u64,
    pub title: String,
    pub url: String,
    pub body: String,
    pub comments: Vec<Comment>,
}

#[derive(Debug, Deserialize)]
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
}

fn checks<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<Check>, D::Error> {
    serde_json::Value::deserialize(deserializer).map(|items| pr_open::parse_checks(&items))
}

impl Pull {
    pub fn is_branch(&self, branch: &str) -> bool {
        !self.is_cross_repository && self.head_ref_name == branch
    }

    pub fn checks_summary(&self) -> String {
        let mut totals = [0; 3];
        for check in &self.checks {
            totals[match check.state {
                CheckState::Passed => 0,
                CheckState::Failed => 1,
                CheckState::Pending | CheckState::Skipped => 2,
            }] += 1;
        }
        format!("✓ {}  ✗ {}  • {}", totals[0], totals[1], totals[2])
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

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PullDetail {
    #[serde(flatten)]
    pub pull: Pull,
    pub body: String,
    pub changed_files: Option<u64>,
    pub comments: Vec<Comment>,
    pub reviews: Vec<Comment>,
    #[serde(skip)]
    pub inline: Option<Result<Vec<Comment>, String>>,
}

#[derive(Debug, Deserialize)]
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

#[derive(Debug, Deserialize)]
pub struct Job {
    #[serde(rename = "databaseId")]
    pub database_id: u64,
    pub name: String,
    pub status: String,
    pub conclusion: String,
    pub steps: Vec<Step>,
}

#[derive(Debug, Deserialize)]
pub struct Step {
    pub name: String,
    pub status: String,
    pub conclusion: String,
}

#[derive(Debug, Deserialize)]
pub struct RunDetail {
    #[serde(flatten)]
    pub run: Run,
    pub jobs: Vec<Job>,
}

#[derive(Debug)]
pub enum Data {
    Issues(Vec<Issue>),
    Pulls(Vec<Pull>),
    Runs(Vec<Run>),
    Issue(IssueDetail),
    Pull(PullDetail),
    Run(RunDetail),
    JobLog(Vec<String>),
}

fn json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|err| format!("gh の応答を読めない（{err}）"))
}

fn parse(query: &Query, bytes: &[u8]) -> Result<Data, String> {
    Ok(match query {
        Query::Issues(..) => Data::Issues(json(bytes)?),
        Query::Pulls | Query::BranchPull(_) => Data::Pulls(json(bytes)?),
        Query::Runs(_) => Data::Runs(json(bytes)?),
        Query::Issue(_) => Data::Issue(json(bytes)?),
        Query::Pull(_) => Data::Pull(json(bytes)?),
        Query::Run(_) => Data::Run(json(bytes)?),
        Query::JobLog(_) => Data::JobLog(log_lines(bytes)),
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

fn gh_error(status: ExitStatus, stderr: &[u8]) -> String {
    let error = String::from_utf8_lossy(stderr);
    if status.code() == Some(4)
        || error.contains("gh auth login")
        || error.contains("HTTP 401")
        || error.contains("Bad credentials")
    {
        NOT_LOGGED_IN.into()
    } else if status.code() == Some(127) {
        "gh が見つからない".into()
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
    crate::project_files::filesystem_root(&repo.project)?;
    let mut command = crate::sys::cmd(&launch.program);
    location::apply_to_command(&launch, &mut command);
    let started = Instant::now();
    let result = command.output().map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            format!("{cli} が見つからない")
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

pub fn read(repo: &Repository, query: &Query) -> Result<Data, String> {
    if repo.host == GitHost::GitLab {
        return gitlab::read(repo, query);
    }
    let mut data = parse(query, &gh(repo, query.args())?)?;
    if let (Data::Pull(detail), Query::Pull(number)) = (&mut data, query) {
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
            for page in serde_json::Deserializer::from_slice(&bytes).into_iter::<Vec<Comment>>() {
                comments
                    .extend(page.map_err(|err| format!("レビューコメントを読めない（{err}）"))?);
            }
            Ok(comments)
        }));
    }
    Ok(data)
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
        assert!(!issue.url.is_empty());
        let Data::Issue(view) = parse(&Query::Issue(15179), ISSUE_VIEW).unwrap() else {
            panic!("expected issue")
        };
        assert_eq!(issue.url, view.url);
        assert_eq!(view.title, issue.title);
        assert!(!view.body.is_empty());
        assert_eq!(view.comments.len(), 2);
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
        assert_eq!(pr.checks_summary(), "✓ 2  ✗ 0  • 5");
        assert_eq!(pr.checks_state(), CheckState::Passed);
        let Data::Pull(detail) = parse(&Query::Pull(15183), PR_VIEW).unwrap() else {
            panic!("expected pull")
        };
        assert_eq!(detail.pull.number, pr.number);
        assert_eq!(detail.changed_files, Some(4));
        assert_eq!(
            detail.pull.review_decision.as_deref(),
            Some("REVIEW_REQUIRED")
        );
        assert!(!detail.body.is_empty());
        assert_eq!(detail.reviews.len(), 1);
        assert_eq!(detail.comments.len(), 1);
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
        let Data::Run(view) = parse(&Query::Run(run.database_id), RUN_VIEW).unwrap() else {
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
}
