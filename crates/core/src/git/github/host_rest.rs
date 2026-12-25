use std::time::Duration;

use serde_json::Value;

use super::{
    Comment, Data, Issue, IssueDetail, IssueFilter, Label, Pull, PullDetail, Query, Repository, User,
};
use crate::git::githost::GitHost;
use crate::git::pr_open::{Check, CheckState};
use crate::providers::service_auth::{self, Service};

pub const NEED_LOGIN: &str = "NEED_LOGIN";
const TIMEOUT: Duration = Duration::from_secs(15);

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn opt_text(value: &Value) -> Option<String> {
    value.as_str().filter(|text| !text.is_empty()).map(str::to_owned)
}

fn number(value: &Value) -> u64 {
    value.as_u64().unwrap_or_default()
}

fn user(value: &Value, keys: &[&str]) -> Option<User> {
    keys.iter().find_map(|key| opt_text(&value[*key])).map(|login| User { login })
}

fn get(service: &Service, url: &str) -> Result<Vec<u8>, String> {
    let http = reqwest::blocking::Client::builder()
        .timeout(TIMEOUT)
        .user_agent("hisyocode")
        .build()
        .map_err(|error| error.to_string())?;
    let token = match service_auth::token(service) {
        Ok(token) => Some(token),
        Err(error) if error == "NEED_LOGIN" => None,
        Err(error) => return Err(error),
    };
    let mut request = http.get(url);
    if let Some(token) = &token {
        request = request.bearer_auth(&token.access);
    }
    let response = request.send().map_err(|error| {
        if error.is_timeout() { "接続がタイムアウトしました".into() } else { error.to_string() }
    })?;
    let status = response.status();
    if matches!(status.as_u16(), 401 | 403 | 404) && token.is_none() {
        return Err(NEED_LOGIN.into());
    }
    if status.as_u16() == 401 {
        return Err(NEED_LOGIN.into());
    }
    let bytes = response.bytes().map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("{} の要求に失敗しました（{status}）", service.label()));
    }
    Ok(bytes.to_vec())
}

fn get_json(service: &Service, url: &str) -> Result<Value, String> {
    serde_json::from_slice(&get(service, url)?).map_err(|error| format!("{} の応答を読めません（{error}）", service.label()))
}

pub(super) fn read(repo: &Repository, query: &Query) -> Result<Data, String> {
    let (authority, path) = repo.slug.split_once('/').expect("validated repository");
    match repo.host {
        GitHost::Bitbucket => bitbucket(path, query),
        _ => gitea(&Service::Gitea(authority.to_owned()), authority, path, query),
    }
}

// ---- Gitea / Forgejo ----

fn gitea_comment(value: &Value) -> Comment {
    Comment {
        author: user(&value["user"], &["login"]),
        body: text(&value["body"]),
        created_at: opt_text(&value["created_at"]).or_else(|| opt_text(&value["submitted_at"])),
        path: opt_text(&value["path"]),
        line: value["position"].as_u64().filter(|line| *line > 0),
        ..Default::default()
    }
}

fn gitea_issue(value: &Value) -> Issue {
    Issue {
        number: number(&value["number"]),
        title: text(&value["title"]),
        labels: value["labels"].as_array().into_iter().flatten().map(|label| Label { name: text(&label["name"]) }).collect(),
        author: user(&value["user"], &["login"]),
        updated_at: text(&value["updated_at"]),
        state: text(&value["state"]),
        url: text(&value["html_url"]),
    }
}

fn gitea_pull(value: &Value) -> Pull {
    let head_repo = text(&value["head"]["repo"]["full_name"]);
    let base_repo = text(&value["base"]["repo"]["full_name"]);
    Pull {
        number: number(&value["number"]),
        title: text(&value["title"]),
        head_ref_name: text(&value["head"]["ref"]),
        head_ref_oid: text(&value["head"]["sha"]),
        author: user(&value["user"], &["login"]),
        review_decision: None,
        checks: Vec::new(),
        url: text(&value["html_url"]),
        is_cross_repository: head_repo != base_repo,
        is_draft: value["draft"].as_bool().unwrap_or_default(),
        updated_at: text(&value["updated_at"]),
        additions: number(&value["additions"]),
        deletions: number(&value["deletions"]),
        changed_files: number(&value["changed_files"]),
        base_ref_name: text(&value["base"]["ref"]),
        auto_merge: None,
        merge_state_status: String::new(),
        mergeable: String::new(),
        merged_at: None,
        state: if value["merged"].as_bool().unwrap_or_default() { "MERGED".into() } else { text(&value["state"]) },
    }
}

fn gitea_check_state(status: &str) -> CheckState {
    match status {
        "success" | "warning" => CheckState::Passed,
        "failure" | "error" => CheckState::Failed,
        "skipped" => CheckState::Skipped,
        _ => CheckState::Pending,
    }
}

fn gitea_checks(value: &Value) -> Vec<Check> {
    value["statuses"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|status| Check {
            name: text(&status["context"]),
            state: gitea_check_state(&text(&status["status"])),
            url: opt_text(&status["target_url"]),
            run_id: None,
        })
        .collect()
}

fn gitea(service: &Service, authority: &str, path: &str, query: &Query) -> Result<Data, String> {
    let api = format!("https://{authority}/api/v1/repos/{path}");
    let list = |value: Value| value.as_array().cloned().unwrap_or_default();
    Ok(match query {
        Query::Issues(filter, search) => {
            let state = if *filter == IssueFilter::Closed { "closed" } else { "open" };
            let mut url = format!("{api}/issues?type=issues&state={state}&limit=30");
            if *filter == IssueFilter::Assigned {
                let me = text(&get_json(service, &format!("https://{authority}/api/v1/user"))?["login"]);
                url.push_str(&format!("&assigned_by={}", crate::oauth::urlenc(&me)));
            }
            if !search.is_empty() {
                url.push_str(&format!("&q={}", crate::oauth::urlenc(search)));
            }
            Data::Issues(list(get_json(service, &url)?).iter().map(gitea_issue).collect())
        }
        Query::Pulls(_) => Data::Pulls(list(get_json(service, &format!("{api}/pulls?state=open&limit=30"))?).iter().map(gitea_pull).collect()),
        Query::BranchPull(branch) => Data::Pulls(
            list(get_json(service, &format!("{api}/pulls?state=open&limit=50"))?)
                .iter()
                .filter(|pull| text(&pull["head"]["ref"]) == *branch)
                .map(gitea_pull)
                .collect(),
        ),
        Query::Issue(n) => {
            let issue = get_json(service, &format!("{api}/issues/{n}"))?;
            let summary = gitea_issue(&issue);
            let comments = list(get_json(service, &format!("{api}/issues/{n}/comments"))?).iter().map(gitea_comment).collect();
            Data::Issue(IssueDetail {
                number: summary.number,
                title: summary.title,
                url: summary.url,
                body: text(&issue["body"]),
                comments,
                state: summary.state,
                author: summary.author,
                updated_at: summary.updated_at,
                labels: summary.labels,
                assignees: issue["assignees"].as_array().into_iter().flatten().filter_map(|u| user(u, &["login"])).collect(),
            })
        }
        Query::Pull(n) => {
            let value = get_json(service, &format!("{api}/pulls/{n}"))?;
            let mut pull = gitea_pull(&value);
            let sha = text(&value["head"]["sha"]);
            if !sha.is_empty() {
                if let Ok(status) = get_json(service, &format!("{api}/commits/{sha}/status")) {
                    pull.checks = gitea_checks(&status);
                }
            }
            Data::Pull(PullDetail {
                pull,
                body: text(&value["body"]),
                comments: list(get_json(service, &format!("{api}/issues/{n}/comments"))?).iter().map(gitea_comment).collect(),
                reviews: list(get_json(service, &format!("{api}/pulls/{n}/reviews"))?)
                    .iter()
                    .map(gitea_comment)
                    .filter(|review| !review.body.trim().is_empty())
                    .collect(),
                created_at: text(&value["created_at"]),
                labels: value["labels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|label| Label { name: text(&label["name"]) })
                    .collect(),
                review_requests: Vec::new(),
                latest_reviews: Vec::new(),
                commits: Vec::new(),
                inline: None,
            })
        }
        Query::PullDiff(n) => {
            let bytes = get(service, &format!("{api}/pulls/{n}.diff"))?;
            Data::PullDiff(crate::git::pr_diff::parse(&String::from_utf8_lossy(&bytes)))
        }
        _ => return Err("この操作は GitHub でしか使えません".into()),
    })
}

// ---- Bitbucket Cloud ----

fn bitbucket_user(value: &Value) -> Option<User> {
    user(value, &["display_name", "nickname"])
}

fn bitbucket_comment(value: &Value) -> Comment {
    Comment {
        author: bitbucket_user(&value["user"]),
        body: text(&value["content"]["raw"]),
        created_at: opt_text(&value["created_on"]),
        path: opt_text(&value["inline"]["path"]),
        line: value["inline"]["to"].as_u64(),
        ..Default::default()
    }
}

fn bitbucket_pull(value: &Value) -> Pull {
    let source = text(&value["source"]["repository"]["full_name"]);
    let destination = text(&value["destination"]["repository"]["full_name"]);
    Pull {
        number: number(&value["id"]),
        title: text(&value["title"]),
        head_ref_name: text(&value["source"]["branch"]["name"]),
        head_ref_oid: String::new(),
        author: bitbucket_user(&value["author"]),
        review_decision: None,
        checks: Vec::new(),
        url: text(&value["links"]["html"]["href"]),
        is_cross_repository: !source.is_empty() && source != destination,
        is_draft: value["draft"].as_bool().unwrap_or_default(),
        updated_at: text(&value["updated_on"]),
        additions: 0,
        deletions: 0,
        changed_files: 0,
        base_ref_name: text(&value["destination"]["branch"]["name"]),
        auto_merge: None,
        merge_state_status: String::new(),
        mergeable: String::new(),
        merged_at: None,
        state: text(&value["state"]),
    }
}

fn bitbucket_issue(value: &Value) -> Issue {
    Issue {
        number: number(&value["id"]),
        title: text(&value["title"]),
        labels: Vec::new(),
        author: bitbucket_user(&value["reporter"]),
        updated_at: text(&value["updated_on"]),
        state: text(&value["state"]),
        url: text(&value["links"]["html"]["href"]),
    }
}

fn bitbucket_check_state(state: &str) -> CheckState {
    match state {
        "SUCCESSFUL" => CheckState::Passed,
        "FAILED" => CheckState::Failed,
        "STOPPED" => CheckState::Skipped,
        _ => CheckState::Pending,
    }
}

fn bitbucket(path: &str, query: &Query) -> Result<Data, String> {
    let service = Service::Bitbucket;
    let api = format!("https://api.bitbucket.org/2.0/repositories/{path}");
    let values = |value: Value| value["values"].as_array().cloned().unwrap_or_default();
    Ok(match query {
        Query::Issues(filter, search) => {
            let mut q = if *filter == IssueFilter::Closed {
                "state!=\"new\" AND state!=\"open\" AND state!=\"on hold\"".to_owned()
            } else {
                "(state=\"new\" OR state=\"open\")".to_owned()
            };
            if *filter == IssueFilter::Assigned {
                let uuid = text(&get_json(&service, "https://api.bitbucket.org/2.0/user")?["uuid"]);
                q.push_str(&format!(" AND assignee.uuid=\"{}\"", uuid.replace('"', "")));
            }
            if !search.is_empty() {
                q.push_str(&format!(" AND title~\"{}\"", search.replace('"', "")));
            }
            let url = format!("{api}/issues?pagelen=30&sort=-updated_on&q={}", crate::oauth::urlenc(&q));
            Data::Issues(values(get_json(&service, &url)?).iter().map(bitbucket_issue).collect())
        }
        Query::Pulls(_) => Data::Pulls(
            values(get_json(&service, &format!("{api}/pullrequests?state=OPEN&pagelen=30"))?).iter().map(bitbucket_pull).collect(),
        ),
        Query::BranchPull(branch) => {
            let q = crate::oauth::urlenc(&format!("source.branch.name=\"{}\"", branch.replace('"', "")));
            Data::Pulls(
                values(get_json(&service, &format!("{api}/pullrequests?state=OPEN&pagelen=30&q={q}"))?)
                    .iter()
                    .map(bitbucket_pull)
                    .collect(),
            )
        }
        Query::Issue(n) => {
            let issue = get_json(&service, &format!("{api}/issues/{n}"))?;
            let summary = bitbucket_issue(&issue);
            let comments = values(get_json(&service, &format!("{api}/issues/{n}/comments?pagelen=100"))?)
                .iter()
                .map(bitbucket_comment)
                .filter(|comment| !comment.body.trim().is_empty())
                .collect();
            Data::Issue(IssueDetail {
                number: summary.number,
                title: summary.title,
                url: summary.url,
                body: text(&issue["content"]["raw"]),
                comments,
                state: summary.state,
                author: summary.author,
                updated_at: summary.updated_at,
                labels: Vec::new(),
                assignees: bitbucket_user(&issue["assignee"]).into_iter().collect(),
            })
        }
        Query::Pull(n) => {
            let value = get_json(&service, &format!("{api}/pullrequests/{n}"))?;
            let mut pull = bitbucket_pull(&value);
            if let Ok(statuses) = get_json(&service, &format!("{api}/pullrequests/{n}/statuses?pagelen=50")) {
                pull.checks = values(statuses)
                    .iter()
                    .map(|status| Check {
                        name: text(&status["name"]),
                        state: bitbucket_check_state(&text(&status["state"])),
                        url: opt_text(&status["url"]),
                        run_id: None,
                    })
                    .collect();
            }
            let (inline, comments): (Vec<_>, Vec<_>) = values(get_json(&service, &format!("{api}/pullrequests/{n}/comments?pagelen=100"))?)
                .iter()
                .filter(|comment| !comment["deleted"].as_bool().unwrap_or_default())
                .map(bitbucket_comment)
                .partition(|comment| comment.path.is_some());
            Data::Pull(PullDetail {
                pull,
                body: text(&value["description"]),
                comments,
                reviews: Vec::new(),
                created_at: text(&value["created_on"]),
                labels: Vec::new(),
                review_requests: Vec::new(),
                latest_reviews: Vec::new(),
                commits: Vec::new(),
                inline: Some(Ok(inline)),
            })
        }
        Query::PullDiff(n) => {
            let bytes = get(&service, &format!("{api}/pullrequests/{n}/diff"))?;
            Data::PullDiff(crate::git::pr_diff::parse(&String::from_utf8_lossy(&bytes)))
        }
        _ => return Err("この操作は GitHub でしか使えません".into()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gitea_pull_marks_forks_merges_and_status() {
        let value: Value = serde_json::from_str(
            r#"{"number":4,"title":"t","head":{"ref":"topic","sha":"abc","repo":{"full_name":"fork/app"}},"base":{"ref":"main","repo":{"full_name":"org/app"}},"user":{"login":"alice"},"html_url":"https://git.example.com/org/app/pulls/4","merged":true,"state":"closed","updated_at":"t","additions":3,"deletions":1,"changed_files":2}"#,
        )
        .unwrap();
        let pull = gitea_pull(&value);
        assert!(pull.is_cross_repository);
        assert_eq!((pull.state.as_str(), pull.changed_files, pull.base_ref_name.as_str()), ("MERGED", 2, "main"));
        let status: Value = serde_json::from_str(r#"{"statuses":[{"context":"ci","status":"failure","target_url":"u"},{"context":"lint","status":"success"}]}"#).unwrap();
        let checks = gitea_checks(&status);
        assert_eq!((checks[0].state, checks[1].state), (CheckState::Failed, CheckState::Passed));
    }

    #[test]
    fn bitbucket_pull_and_comment_split_inline_comments() {
        let value: Value = serde_json::from_str(
            r#"{"id":9,"title":"t","author":{"display_name":"Bob"},"source":{"branch":{"name":"topic"},"repository":{"full_name":"ws/app"}},"destination":{"branch":{"name":"main"},"repository":{"full_name":"ws/app"}},"links":{"html":{"href":"https://bitbucket.org/ws/app/pull-requests/9"}},"state":"OPEN","updated_on":"t"}"#,
        )
        .unwrap();
        let pull = bitbucket_pull(&value);
        assert_eq!((pull.number, pull.is_cross_repository, pull.author.unwrap().login.as_str()), (9, false, "Bob"));
        let comment: Value = serde_json::from_str(r#"{"content":{"raw":"直して"},"user":{"nickname":"carol"},"inline":{"path":"a.rs","to":7},"created_on":"t"}"#).unwrap();
        let comment = bitbucket_comment(&comment);
        assert_eq!((comment.path.as_deref(), comment.line), (Some("a.rs"), Some(7)));
        assert_eq!(bitbucket_check_state("INPROGRESS"), CheckState::Pending);
    }
}
