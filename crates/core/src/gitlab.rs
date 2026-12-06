use serde::{de::DeserializeOwned, Deserialize};

use super::{
    cli_output, Comment, Data, Issue, IssueDetail, IssueFilter, Label, Pull, PullDetail, Query,
    Repository, Reviewer, User, GITHUB_ACTIONS_ONLY,
};
use crate::{agent::location::HostOs, githost, project_git, terminal::ProjectDirectory};

pub(super) fn configured_host(project: &ProjectDirectory, host: &str) -> bool {
    // Match the instance's configured API hostname, which can include a web port.
    project_git::project_output(
        project,
        &githost::glab_bin(),
        &["config", "get", "api_host", "--host", host],
    )
    .is_ok_and(|output| {
        output.status.success()
            && String::from_utf8_lossy(&output.stdout)
                .trim()
                .split(':')
                .next()
                .is_some_and(|api_host| api_host.eq_ignore_ascii_case(host))
    })
}

#[derive(Deserialize)]
struct Author {
    username: String,
}

impl From<Author> for User {
    fn from(author: Author) -> Self {
        Self {
            login: author.username,
        }
    }
}

#[derive(Deserialize)]
struct IssueResponse {
    iid: u64,
    title: String,
    description: Option<String>,
    web_url: String,
    labels: Vec<String>,
    author: Option<Author>,
    updated_at: String,
    #[serde(default)]
    state: String,
}

impl From<IssueResponse> for Issue {
    fn from(issue: IssueResponse) -> Self {
        Self {
            number: issue.iid,
            title: issue.title,
            labels: issue
                .labels
                .into_iter()
                .map(|name| Label { name })
                .collect(),
            author: issue.author.map(User::from),
            updated_at: issue.updated_at,
            url: issue.web_url,
            state: issue.state,
        }
    }
}

#[derive(Deserialize)]
struct MergeRequest {
    iid: u64,
    title: String,
    description: Option<String>,
    web_url: String,
    author: Option<Author>,
    source_branch: String,
    source_project_id: Option<u64>,
    target_project_id: u64,
    changes_count: Option<String>,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    updated_at: String,
    #[serde(default)]
    target_branch: String,
    #[serde(default)]
    state: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    labels: Vec<String>,
    #[serde(default)]
    reviewers: Vec<Author>,
    #[serde(default)]
    sha: String,
}

impl From<MergeRequest> for Pull {
    fn from(mr: MergeRequest) -> Self {
        Self {
            number: mr.iid,
            title: mr.title,
            head_ref_name: mr.source_branch,
            author: mr.author.map(User::from),
            review_decision: None,
            checks: Vec::new(),
            url: mr.web_url,
            is_cross_repository: mr.source_project_id != Some(mr.target_project_id),
            is_draft: mr.draft,
            updated_at: mr.updated_at,
            additions: 0,
            deletions: 0,
            changed_files: mr.changes_count.as_deref().and_then(|count| count.parse().ok()).unwrap_or_default(),
            base_ref_name: mr.target_branch,
            state: mr.state,
            auto_merge: None,
            merge_state_status: String::new(),
            mergeable: String::new(),
            merged_at: None,
        }
    }
}

#[derive(Deserialize)]
struct Note {
    author: Option<Author>,
    body: String,
    created_at: String,
    system: bool,
}

fn api(
    repo: &Repository,
    endpoint: &str,
    fields: &[&str],
    paginate: bool,
) -> Result<Vec<u8>, String> {
    let (authority, _) = repo.slug.split_once('/').expect("validated repository");
    let host = authority
        .split_once(':')
        .map_or(authority, |(host, _)| host);
    let mut args = vec!["api", endpoint, "--hostname", host, "--method", "GET"];
    for field in fields {
        args.extend(["--raw-field", field]);
    }
    if paginate {
        args.push("--paginate");
    }
    let launch = project_git::launch(
        &repo.project,
        &githost::glab_bin(),
        &args,
        HostOs::current(),
    )?;
    let output = cli_output(repo, "glab", endpoint, launch)?;
    if output.status.success() {
        return Ok(output.stdout);
    }
    let error = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(127) {
        Err("glab が見つかりません".into())
    } else if error.contains("glab auth login") || error.contains("401 Unauthorized") {
        Err(format!("glab auth login --hostname {host} が必要"))
    } else if error.trim().is_empty() {
        Err(format!("glab が失敗（{}）", output.status))
    } else {
        Err(error.trim().chars().take(1000).collect())
    }
}

fn json<T: DeserializeOwned>(bytes: &[u8]) -> Result<T, String> {
    serde_json::from_slice(bytes).map_err(|err| format!("glab の応答を読めない（{err}）"))
}

fn comments(bytes: &[u8]) -> Result<Vec<Comment>, String> {
    let mut comments = Vec::new();
    for page in serde_json::Deserializer::from_slice(bytes).into_iter::<Vec<Note>>() {
        let notes = page.map_err(|err| format!("glab のコメントを読めない（{err}）"))?;
        comments.extend(
            notes
                .into_iter()
                .filter(|note| !note.system)
                .map(|note| Comment {
                    author: note.author.map(User::from),
                    body: note.body,
                    created_at: Some(note.created_at),
                    path: None,
                    line: None,
                    ..Default::default()
                }),
        );
    }
    Ok(comments)
}

pub(super) fn read(repo: &Repository, query: &Query) -> Result<Data, String> {
    let (_, path) = repo.slug.split_once('/').expect("validated repository");
    read_project(path, query, |endpoint, fields, paginate| {
        api(repo, endpoint, fields, paginate)
    })
}

fn read_project(
    path: &str,
    query: &Query,
    mut api: impl FnMut(&str, &[&str], bool) -> Result<Vec<u8>, String>,
) -> Result<Data, String> {
    // The validated path consists of URL-safe names separated by slashes.
    let project = format!("projects/{}", path.replace('/', "%2F"));
    Ok(match query {
        Query::Issues(filter, search) => {
            let mut fields = vec![
                "per_page=30",
                "order_by=updated_at",
                if *filter == IssueFilter::Closed {
                    "state=closed"
                } else {
                    "state=opened"
                },
                if *filter == IssueFilter::Assigned {
                    "scope=assigned_to_me"
                } else {
                    "scope=all"
                },
            ];
            let search_field = format!("search={search}");
            if !search.is_empty() {
                fields.push(&search_field);
            }
            let issues: Vec<IssueResponse> =
                json(&api(&format!("{project}/issues"), &fields, false)?)?;
            Data::Issues(issues.into_iter().map(Issue::from).collect())
        }
        Query::Pulls(_) | Query::BranchPull(_) => {
            let mut fields = vec!["per_page=30", "state=opened", "scope=all"];
            let branch_field;
            if let Query::BranchPull(branch) = query {
                branch_field = format!("source_branch={branch}");
                fields.push(&branch_field);
            }
            let mrs: Vec<MergeRequest> =
                json(&api(&format!("{project}/merge_requests"), &fields, false)?)?;
            Data::Pulls(mrs.into_iter().map(Pull::from).collect())
        }
        Query::Issue(number) => {
            let endpoint = format!("{project}/issues/{number}");
            let issue: IssueResponse = json(&api(&endpoint, &[], false)?)?;
            let mut issue = issue;
            let body = issue.description.take().unwrap_or_default();
            let issue = Issue::from(issue);
            Data::Issue(IssueDetail {
                number: issue.number,
                title: issue.title,
                url: issue.url,
                body,
                state: issue.state,
                author: issue.author,
                updated_at: issue.updated_at,
                labels: issue.labels,
                assignees: Vec::new(),
                comments: comments(&api(
                    &format!("{endpoint}/notes"),
                    &["sort=asc", "per_page=100"],
                    true,
                )?)?,
            })
        }
        Query::Pull(number) => {
            let endpoint = format!("{project}/merge_requests/{number}");
            let mut mr: MergeRequest = json(&api(&endpoint, &[], false)?)?;
            let created_at = mr.created_at.clone();
            let head_ref_oid = mr.sha.clone();
            let labels = mr.labels.iter().cloned().map(|name| Label { name }).collect();
            let review_requests = mr
                .reviewers
                .iter()
                .map(|reviewer| Reviewer {
                    login: reviewer.username.clone(),
                })
                .collect();
            Data::Pull(PullDetail {
                body: mr.description.take().unwrap_or_default(),
                head_ref_oid,
                pull: mr.into(),
                comments: comments(&api(
                    &format!("{endpoint}/notes"),
                    &["sort=asc", "per_page=100"],
                    true,
                )?)?,
                reviews: Vec::new(),
                created_at,
                labels,
                review_requests,
                latest_reviews: Vec::new(),
                commits: Vec::new(),
                inline: None,
            })
        }
        Query::PullDiff(number) => {
            #[derive(Deserialize)]
            struct Changes {
                changes: Vec<Change>,
            }
            #[derive(Deserialize)]
            struct Change {
                old_path: String,
                new_path: String,
                diff: String,
            }
            let changes: Changes = json(&api(
                &format!("{project}/merge_requests/{number}/changes"),
                &[],
                false,
            )?)?;
            let text = changes
                .changes
                .iter()
                .map(|change| {
                    format!(
                        "diff --git a/{old} b/{new}\n--- a/{old}\n+++ b/{new}\n{}",
                        change.diff,
                        old = change.old_path,
                        new = change.new_path
                    )
                })
                .collect::<String>();
            Data::PullDiff(crate::pr_diff::parse(&text))
        }
        Query::Runs(_) | Query::Run(_) | Query::JobLog(_) => return Err(GITHUB_ACTIONS_ONLY.into()),
        Query::Projects | Query::Project(_) => return Err("Projects は GitHub でしか使えません".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const ISSUE: &str = r#"{"id":100,"iid":7,"title":"Issue","description":null,
        "labels":["bug"],"author":{"username":"alice"},"updated_at":"2026-11-29T10:00:00Z",
        "web_url":"https://gitlab.com/Org/Team/App/-/issues/7"}"#;
    const MR: &str = r#"{"id":101,"iid":9,"title":"MR","description":"Summary",
        "source_branch":"topic/one","source_project_id":2,"target_project_id":3,
        "changes_count":"1000+","author":{"username":"bob"},
        "web_url":"https://gitlab.com/Org/Team/App/-/merge_requests/9"}"#;
    const NOTES: &str = r#"[{"body":"added label","created_at":"t1","system":true,"author":null}]
        [{"body":"Needs a test","created_at":"t2","system":false,"author":{"username":"alice"}}]"#;

    #[test]
    fn routes_gitlab_issues_using_project_iid_and_preserves_filters() {
        let result = read_project(
            "Org/Team/App",
            &Query::Issues(IssueFilter::Assigned, "a & b".into()),
            |endpoint, fields, paginate| {
                assert_eq!(endpoint, "projects/Org%2FTeam%2FApp/issues");
                assert!(fields.contains(&"scope=assigned_to_me"));
                assert!(fields.contains(&"state=opened"));
                assert!(fields.contains(&"search=a & b"));
                assert!(!paginate);
                Ok(format!("[{ISSUE}]").into_bytes())
            },
        )
        .unwrap();
        let Data::Issues(issues) = result else {
            panic!("expected issues")
        };
        assert_eq!(issues[0].number, 7);
        assert_eq!(issues[0].labels[0].name, "bug");
        assert_eq!(issues[0].author.as_ref().unwrap().login, "alice");

        let result = read_project("Org/Team/App", &Query::Issue(7), |endpoint, _, paginate| {
            Ok(match endpoint {
                "projects/Org%2FTeam%2FApp/issues/7" if !paginate => ISSUE,
                "projects/Org%2FTeam%2FApp/issues/7/notes" if paginate => NOTES,
                _ => panic!("unexpected endpoint: {endpoint}"),
            }
            .as_bytes()
            .to_vec())
        })
        .unwrap();
        let Data::Issue(issue) = result else {
            panic!("expected issue")
        };
        assert!(issue.body.is_empty());
        assert_eq!(issue.url, issues[0].url);
        assert_eq!(issue.comments.len(), 1);
        assert_eq!(issue.comments[0].body, "Needs a test");
    }

    #[test]
    fn routes_gitlab_merge_requests_and_keeps_forks_and_unknown_counts_distinct() {
        let result = read_project(
            "Org/Team/App",
            &Query::BranchPull("topic/one".into()),
            |endpoint, fields, paginate| {
                assert_eq!(endpoint, "projects/Org%2FTeam%2FApp/merge_requests");
                assert!(fields.contains(&"source_branch=topic/one"));
                assert!(fields.contains(&"state=opened"));
                assert!(!paginate);
                Ok(format!("[{MR}]").into_bytes())
            },
        )
        .unwrap();
        let Data::Pulls(pulls) = result else {
            panic!("expected merge requests")
        };
        assert_eq!(pulls[0].number, 9);
        assert!(!pulls[0].is_branch("topic/one"));

        let result = read_project("Org/Team/App", &Query::Pull(9), |endpoint, _, paginate| {
            Ok(match endpoint {
                "projects/Org%2FTeam%2FApp/merge_requests/9" if !paginate => MR,
                "projects/Org%2FTeam%2FApp/merge_requests/9/notes" if paginate => NOTES,
                _ => panic!("unexpected endpoint: {endpoint}"),
            }
            .as_bytes()
            .to_vec())
        })
        .unwrap();
        let Data::Pull(detail) = result else {
            panic!("expected merge request")
        };
        assert_eq!(detail.pull.url, pulls[0].url);
        assert_eq!(detail.body, "Summary");
        assert_eq!(detail.pull.changed_files, 0);
        assert_eq!(detail.comments[0].body, "Needs a test");
    }
}
