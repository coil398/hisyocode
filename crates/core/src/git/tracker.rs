//! Linear と Jira の課題。一覧・検索・詳細を OAuth のトークンで読む。

use std::time::Duration;

use serde_json::{json, Value};

use crate::providers::service_auth::{self, Service};

pub use crate::providers::service_auth::Service as TrackerService;

pub const NEED_LOGIN: &str = "NEED_LOGIN";
const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackerIssue {
    pub key: String,
    pub title: String,
    pub status: String,
    pub assignee: Option<String>,
    pub url: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackerComment {
    pub author: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackerDetail {
    pub issue: TrackerIssue,
    pub description: String,
    pub comments: Vec<TrackerComment>,
    /// 作業ブランチの名前。Linear は課題が持つ名前、Jira は課題キー。
    pub branch: String,
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn send(service: &Service, request: reqwest::blocking::RequestBuilder) -> Result<Value, String> {
    let token = service_auth::token(service)?;
    let response = request
        .bearer_auth(&token.access)
        .header("Accept", "application/json")
        .send()
        .map_err(|error| if error.is_timeout() { "接続がタイムアウトしました".into() } else { error.to_string() })?;
    let status = response.status();
    if status.as_u16() == 401 {
        return Err(NEED_LOGIN.into());
    }
    let raw = response.text().map_err(|error| error.to_string())?;
    if !status.is_success() {
        return Err(format!("{} の要求に失敗しました（{status}）", service.label()));
    }
    serde_json::from_str(&raw).map_err(|error| format!("{} の応答を読めません（{error}）", service.label()))
}

fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .timeout(TIMEOUT)
        .user_agent("hisyocode")
        .build()
        .map_err(|error| error.to_string())
}

fn linear(query: &str, variables: Value) -> Result<Value, String> {
    let request = client()?
        .post("https://api.linear.app/graphql")
        .header("Content-Type", "application/json")
        .body(json!({"query": query, "variables": variables}).to_string());
    let value = send(&Service::Linear, request)?;
    if let Some(error) = value["errors"][0]["message"].as_str() {
        return Err(error.to_owned());
    }
    Ok(value["data"].clone())
}

const LINEAR_FIELDS: &str = "id identifier title url updatedAt branchName state { name } assignee { name }";

fn linear_issue(value: &Value) -> TrackerIssue {
    TrackerIssue {
        key: text(&value["identifier"]),
        title: text(&value["title"]),
        status: text(&value["state"]["name"]),
        assignee: value["assignee"]["name"].as_str().map(str::to_owned),
        url: text(&value["url"]),
        updated_at: text(&value["updatedAt"]),
    }
}

/// Jira の本文は ADF という入れ子の JSON。文字だけを段落ごとに取り出す。
pub fn adf_text(value: &Value) -> String {
    fn walk(value: &Value, out: &mut String) {
        match value["type"].as_str() {
            Some("text") => out.push_str(value["text"].as_str().unwrap_or_default()),
            Some("hardBreak") => out.push('\n'),
            Some("mention") => out.push_str(value["attrs"]["text"].as_str().unwrap_or_default()),
            _ => {
                for child in value["content"].as_array().into_iter().flatten() {
                    walk(child, out);
                }
                if matches!(value["type"].as_str(), Some("paragraph" | "heading" | "listItem" | "codeBlock" | "blockquote")) {
                    out.push('\n');
                }
            }
        }
    }
    match value {
        Value::String(text) => text.clone(),
        Value::Object(_) => {
            let mut out = String::new();
            walk(value, &mut out);
            out.trim().to_owned()
        }
        _ => String::new(),
    }
}

struct JiraSite {
    id: String,
    url: String,
}

fn jira_site() -> Result<JiraSite, String> {
    let token = service_auth::token(&Service::Jira)?;
    let (id, url) = token.extra.split_once('|').ok_or("NEED_LOGIN")?;
    Ok(JiraSite { id: id.into(), url: url.into() })
}

fn jira_issue(site: &JiraSite, value: &Value) -> TrackerIssue {
    let key = text(&value["key"]);
    TrackerIssue {
        url: format!("{}/browse/{key}", site.url),
        key,
        title: text(&value["fields"]["summary"]),
        status: text(&value["fields"]["status"]["name"]),
        assignee: value["fields"]["assignee"]["displayName"].as_str().map(str::to_owned),
        updated_at: text(&value["fields"]["updated"]),
    }
}

fn jira_jql(search: &str) -> String {
    let search = search.trim();
    let is_key = search.split_once('-').is_some_and(|(project, number)| {
        !project.is_empty()
            && project.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !number.is_empty()
            && number.chars().all(|c| c.is_ascii_digit())
    });
    if search.is_empty() {
        "assignee = currentUser() AND statusCategory != Done ORDER BY updated DESC".into()
    } else if is_key {
        format!("key = \"{search}\"")
    } else {
        format!("text ~ \"{}\" ORDER BY updated DESC", search.replace(['"', '\\'], " "))
    }
}

/// 自分に割り当てられた課題、または検索語に合う課題。
pub fn list(service: &Service, search: &str) -> Result<Vec<TrackerIssue>, String> {
    match service {
        Service::Linear => {
            let search = search.trim();
            let data = if search.is_empty() {
                linear(
                    &format!("query {{ issues(first: 30, orderBy: updatedAt, filter: {{ assignee: {{ isMe: {{ eq: true }} }}, state: {{ type: {{ nin: [\"completed\", \"canceled\"] }} }} }}) {{ nodes {{ {LINEAR_FIELDS} }} }} }}"),
                    json!({}),
                )?["issues"]["nodes"]
                    .clone()
            } else {
                linear(
                    &format!("query($q: String!) {{ searchIssues(term: $q, first: 30) {{ nodes {{ {LINEAR_FIELDS} }} }} }}"),
                    json!({"q": search}),
                )?["searchIssues"]["nodes"]
                    .clone()
            };
            Ok(data.as_array().into_iter().flatten().map(linear_issue).collect())
        }
        Service::Jira => {
            let site = jira_site()?;
            let url = format!(
                "https://api.atlassian.com/ex/jira/{}/rest/api/3/search/jql?maxResults=30&fields=summary,status,assignee,updated&jql={}",
                site.id,
                crate::oauth::urlenc(&jira_jql(search)).replace('+', "%20")
            );
            let value = send(service, client()?.get(url))?;
            Ok(value["issues"].as_array().into_iter().flatten().map(|issue| jira_issue(&site, issue)).collect())
        }
        _ => Err("課題を扱えないサービスです".into()),
    }
}

pub fn detail(service: &Service, key: &str) -> Result<TrackerDetail, String> {
    match service {
        Service::Linear => {
            let data = linear(
                &format!("query($id: String!) {{ issue(id: $id) {{ {LINEAR_FIELDS} description comments(first: 50) {{ nodes {{ body createdAt user {{ name }} }} }} }} }}"),
                json!({"id": key}),
            )?;
            let issue = &data["issue"];
            Ok(TrackerDetail {
                issue: linear_issue(issue),
                description: text(&issue["description"]),
                comments: issue["comments"]["nodes"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|comment| TrackerComment {
                        author: text(&comment["user"]["name"]),
                        body: text(&comment["body"]),
                        created_at: text(&comment["createdAt"]),
                    })
                    .collect(),
                branch: text(&issue["branchName"]),
            })
        }
        Service::Jira => {
            let site = jira_site()?;
            let url = format!(
                "https://api.atlassian.com/ex/jira/{}/rest/api/3/issue/{}?fields=summary,description,status,assignee,updated,comment",
                site.id,
                crate::oauth::urlenc(key)
            );
            let value = send(service, client()?.get(url))?;
            Ok(TrackerDetail {
                issue: jira_issue(&site, &value),
                description: adf_text(&value["fields"]["description"]),
                comments: value["fields"]["comment"]["comments"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|comment| TrackerComment {
                        author: text(&comment["author"]["displayName"]),
                        body: adf_text(&comment["body"]),
                        created_at: text(&comment["created"]),
                    })
                    .collect(),
                branch: key.to_ascii_lowercase(),
            })
        }
        _ => Err("課題を扱えないサービスです".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adf_flattens_paragraphs_and_mentions() {
        let doc: Value = serde_json::from_str(
            r#"{"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"ログイン"},{"type":"hardBreak"},{"type":"mention","attrs":{"text":"@alice"}}]},{"type":"paragraph","content":[{"type":"text","text":"直す"}]}]}"#,
        )
        .unwrap();
        assert_eq!(adf_text(&doc), "ログイン\n@alice\n直す");
        assert_eq!(adf_text(&Value::Null), "");
    }

    #[test]
    fn jql_covers_mine_keys_and_free_text() {
        assert!(jira_jql("").starts_with("assignee = currentUser()"));
        assert_eq!(jira_jql(" PROJ-12 "), "key = \"PROJ-12\"");
        assert_eq!(jira_jql("a\"b"), "text ~ \"a b\" ORDER BY updated DESC");
    }

    #[test]
    fn issues_map_from_both_services() {
        let linear: Value = serde_json::from_str(r#"{"identifier":"ENG-4","title":"t","url":"u","updatedAt":"x","state":{"name":"In Progress"},"assignee":{"name":"Al"}}"#).unwrap();
        let issue = linear_issue(&linear);
        assert_eq!((issue.key.as_str(), issue.status.as_str(), issue.assignee.as_deref()), ("ENG-4", "In Progress", Some("Al")));
        let site = JiraSite { id: "c".into(), url: "https://x.atlassian.net".into() };
        let jira: Value = serde_json::from_str(r#"{"key":"P-1","fields":{"summary":"s","status":{"name":"To Do"},"assignee":null,"updated":"y"}}"#).unwrap();
        let issue = jira_issue(&site, &jira);
        assert_eq!((issue.url.as_str(), issue.assignee), ("https://x.atlassian.net/browse/P-1", None));
    }
}
