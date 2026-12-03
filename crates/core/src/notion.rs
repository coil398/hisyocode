//! Notion authentication and API access shared by the desktop plugin and widgets.

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use reqwest::blocking::{Client, RequestBuilder, Response};
use reqwest::{Method, StatusCode, Url};
use serde_json::{json, Value};

use crate::{dlog, oauth, widgets};

const API_ORIGIN: &str = "https://api.notion.com";
const API_VERSION: &str = "2026-03-11";
const WIDGET_API_VERSION: &str = "2022-06-28";
const TIMEOUT: Duration = Duration::from_secs(12);
static CREDENTIALS: Mutex<()> = Mutex::new(());

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    Reconnect,
    Request(String),
}

impl From<&str> for Error {
    fn from(message: &str) -> Self {
        Self::Request(message.into())
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reconnect => f.write_str("Notion に再接続して"),
            Self::Request(message) => f.write_str(message),
        }
    }
}

pub fn token() -> String {
    let _guard = CREDENTIALS.lock().unwrap();
    widgets::load_cfg().notion.trim().to_owned()
}

fn save_token(access: &str, refresh: &str) -> Result<(), String> {
    let _guard = CREDENTIALS.lock().unwrap();
    write_token(access, refresh)
}

fn write_token(access: &str, refresh: &str) -> Result<(), String> {
    let mut cfg = widgets::load_cfg();
    cfg.notion = access.into();
    cfg.notion_refresh = refresh.into();
    widgets::save_cfg(&cfg)?;
    widgets::bust();
    Ok(())
}

pub fn clear_token() -> Result<(), String> {
    save_token("", "")
}

pub fn save_client(id: &str, secret: &str) -> Result<(), String> {
    if id.trim().is_empty() || secret.trim().is_empty() {
        return Err("公開インテグレーションのクライアントIDとシークレットが必要です".into());
    }
    oauth::save_notion_oauth(id, secret)
}

fn integration_token(raw: &str) -> Result<String, String> {
    oauth::take_token(raw, oauth::NOTION_TOKEN_PREFIXES)
        .ok_or_else(|| "Notion のトークンを入力".into())
}

pub fn set_token(raw: &str) -> Result<(), String> {
    save_token(&integration_token(raw)?, "")
}

/// Blocks while the browser returns the OAuth code to the local callback.
/// Call `oauth::reset_listen` before scheduling the job so it can be canceled immediately.
pub fn login() -> Result<String, String> {
    if oauth::listen_canceled() {
        return Err("やめました".into());
    }
    let (id, secret) = oauth::notion_client();
    if id.is_empty() || secret.is_empty() {
        let token = oauth::find_token("notion");
        if token.is_empty() {
            return Err("NEED_NOTION_OAUTH".into());
        }
        save_token(&token, "")?;
        return Ok("つながりました".into());
    }
    let state = oauth::random_state();
    let redirect = oauth::NOTION_REDIRECT;
    let url = format!(
        "{API_ORIGIN}/v1/oauth/authorize?client_id={}&response_type=code&owner=user&redirect_uri={}&state={}",
        oauth::urlenc(&id),
        oauth::urlenc(redirect),
        oauth::urlenc(&state)
    );
    crate::sys::open_url(&url)?;
    let code =
        oauth::listen_code_with_state(oauth::NOTION_PORT, Duration::from_secs(180), Some(&state))?;
    let body = json!({
        "grant_type": "authorization_code",
        "code": code,
        "redirect_uri": redirect,
    });
    let client = http_client(TIMEOUT).map_err(|error| error.to_string())?;
    let tokens =
        exchange_tokens(&client, &id, &secret, &body).map_err(|error| error.to_string())?;
    save_token(&tokens.0, &tokens.1)?;
    Ok("つながった".into())
}

fn exchange_tokens(
    client: &Client,
    id: &str,
    secret: &str,
    body: &Value,
) -> Result<(String, String), Error> {
    let request = client
        .post(format!("{API_ORIGIN}/v1/oauth/token"))
        .basic_auth(id, Some(secret))
        .header("Notion-Version", API_VERSION)
        .header("Content-Type", "application/json")
        .body(body.to_string());
    let response = send(request, "notion.oauth", &Method::POST)?;
    let status = response.status();
    let raw = response.text().map_err(http_error)?;
    parse_token_exchange(status, &raw)
}

fn parse_token_exchange(status: StatusCode, raw: &str) -> Result<(String, String), Error> {
    let body: Value = serde_json::from_str(raw).unwrap_or_default();
    if !status.is_success() {
        if status == StatusCode::UNAUTHORIZED
            || status == StatusCode::FORBIDDEN
            || body["code"] == "invalid_grant"
        {
            return Err(Error::Reconnect);
        }
        return Err(Error::Request(format!("Notion の認証エラー ({status})")));
    }
    let access = body["access_token"]
        .as_str()
        .filter(|token| !token.is_empty())
        .ok_or("Notion のトークンが取れません")?;
    let refresh = body["refresh_token"].as_str().unwrap_or_default();
    Ok((access.into(), refresh.into()))
}

fn refresh_token(client: &Client, expired: &str) -> Result<String, Error> {
    let _guard = CREDENTIALS.lock().unwrap();
    let cfg = widgets::load_cfg();
    let current = cfg.notion.trim();
    if current.is_empty() {
        return Err(Error::Reconnect);
    }
    if current != expired {
        return Ok(current.into());
    }
    let (id, secret) = oauth::notion_client();
    if cfg.notion_refresh.is_empty() || id.is_empty() || secret.is_empty() {
        return Err(Error::Reconnect);
    }
    let body = json!({"grant_type": "refresh_token", "refresh_token": cfg.notion_refresh});
    let (access, refresh) = exchange_tokens(client, &id, &secret, &body)?;
    if refresh.is_empty() {
        return Err("Notion の更新トークンが取れません".into());
    }
    write_token(&access, &refresh).map_err(Error::Request)?;
    Ok(access)
}

pub fn request(method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
    let client = http_client(TIMEOUT).map_err(|error| error.to_string())?;
    authenticated(&client, WIDGET_API_VERSION, method, path, body)
        .map_err(|error| error.to_string())
}

pub(crate) fn request_with_token(
    token: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value, String> {
    let client = http_client(timeout).map_err(|error| error.to_string())?;
    bearer_request(&client, WIDGET_API_VERSION, token, method, path, body)
        .map_err(|error| error.to_string())
}

fn authenticated(
    client: &Client,
    version: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, Error> {
    let access = token();
    retry_unauthorized(
        &access,
        |access| bearer_request(client, version, access, method, path, body),
        |expired| refresh_token(client, expired),
    )
}

fn retry_unauthorized<T>(
    access: &str,
    mut request: impl FnMut(&str) -> Result<T, Error>,
    refresh: impl FnOnce(&str) -> Result<String, Error>,
) -> Result<T, Error> {
    match request(access) {
        Err(Error::Reconnect) if !access.is_empty() => request(&refresh(access)?),
        result => result,
    }
}

fn http_error(error: reqwest::Error) -> Error {
    Error::Request(error.without_url().to_string())
}

fn http_client(timeout: Duration) -> Result<Client, Error> {
    Client::builder()
        .timeout(timeout)
        .build()
        .map_err(http_error)
}

fn bearer_request(
    client: &Client,
    version: &str,
    access: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
) -> Result<Value, Error> {
    if access.is_empty() {
        return Err(Error::Reconnect);
    }
    let method = match method.to_ascii_uppercase().as_str() {
        "GET" => Method::GET,
        "POST" => Method::POST,
        "PATCH" => Method::PATCH,
        "DELETE" => Method::DELETE,
        _ => return Err("method".into()),
    };
    if !path.starts_with("/v1/") || path.contains("..") || path.contains(' ') {
        return Err("path は /v1/ から".into());
    }
    let url = Url::parse(&format!("{API_ORIGIN}{path}")).map_err(|_| "path は /v1/ から")?;
    if !url.path().starts_with("/v1/") {
        return Err("path は /v1/ から".into());
    }
    let mut request = client
        .request(method.clone(), url)
        .bearer_auth(access)
        .header("Notion-Version", version)
        .header("Content-Type", "application/json");
    if matches!(method, Method::POST | Method::PATCH) {
        request = request.body(body.map_or_else(|| "{}".into(), Value::to_string));
    }
    let response = send(request, "notion.request", &method)?;
    if response.status() == StatusCode::UNAUTHORIZED {
        return Err(Error::Reconnect);
    }
    let raw = response
        .error_for_status()
        .and_then(Response::text)
        .map_err(http_error)?;
    serde_json::from_str(&raw).map_err(|error| Error::Request(error.to_string()))
}

fn send(request: RequestBuilder, event: &str, method: &Method) -> Result<Response, Error> {
    let start = Instant::now();
    let response = request.send();
    let status = response.as_ref().map_or_else(
        |err| {
            if err.is_timeout() {
                "timeout".into()
            } else {
                "failed".into()
            }
        },
        |response| response.status().as_u16().to_string(),
    );
    dlog::kv(
        event,
        &[
            ("method", method.as_str()),
            ("status", &status),
            ("ms", &start.elapsed().as_millis().to_string()),
        ],
    );
    response.map_err(http_error)
}

#[derive(Debug, PartialEq, Eq)]
pub struct RecentPage {
    pub id: String,
    pub title: String,
    pub url: String,
    pub last_edited: String,
}

#[derive(Debug)]
pub struct PageBatch {
    pub pages: Vec<RecentPage>,
    pub next_cursor: Option<String>,
}

pub fn recent_pages(limit: usize, cursor: Option<&str>) -> Result<PageBatch, Error> {
    let client = http_client(TIMEOUT)?;
    let body = json!({
        "sort": {"direction": "descending", "timestamp": "last_edited_time"},
        "filter": {"property": "object", "value": "page"},
    });
    let (pages, next_cursor) = fetch_list(limit, cursor, body, parse_page, |body| {
        authenticated(&client, API_VERSION, "POST", "/v1/search", Some(body))
    })?;
    dlog::kv(
        "notion.recent_pages",
        &[
            ("limit", &limit.to_string()),
            ("count", &pages.len().to_string()),
        ],
    );
    Ok(PageBatch { pages, next_cursor })
}

fn fetch_list<T>(
    limit: usize,
    cursor: Option<&str>,
    mut body: Value,
    parse: impl Fn(&Value, &str) -> Option<T>,
    mut request: impl FnMut(&Value) -> Result<Value, Error>,
) -> Result<(Vec<T>, Option<String>), Error> {
    let mut items = Vec::new();
    let mut ids = HashSet::new();
    let mut cursors = HashSet::new();
    let mut next_cursor = cursor.map(str::to_owned);
    while items.len() < limit {
        if let Some(cursor) = &next_cursor {
            cursors.insert(cursor.clone());
            body["start_cursor"] = json!(cursor);
        }
        body["page_size"] = json!((limit - items.len()).min(100));
        let response = request(&body)?;
        let results = response["results"]
            .as_array()
            .ok_or("Notion の一覧が不正")?;
        items.extend(results.iter().filter_map(|item| {
            if item["is_archived"] == true || item["in_trash"] == true {
                return None;
            }
            let id = item["id"].as_str().filter(|id| !id.trim().is_empty())?;
            let value = parse(item, id)?;
            ids.insert(id.to_owned()).then_some(value)
        }));
        next_cursor = None;
        if response["has_more"] != true {
            break;
        }
        let cursor = response["next_cursor"]
            .as_str()
            .filter(|cursor| !cursor.is_empty() && !cursors.contains(*cursor))
            .ok_or("Notion の一覧を最後まで取得できません")?;
        next_cursor = Some(cursor.into());
    }
    items.truncate(limit);
    Ok((items, next_cursor))
}

fn parse_page(page: &Value, id: &str) -> Option<RecentPage> {
    if page["object"] != "page" {
        return None;
    }
    let url = Url::parse(page["url"].as_str()?).ok()?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return None;
    }
    Some(RecentPage {
        id: id.into(),
        title: title(page),
        url: url.into(),
        last_edited: page["last_edited_time"].as_str()?.into(),
    })
}

#[derive(Clone, Debug)]
pub struct TaskDatabase {
    pub id: String,
    pub title: String,
}

pub fn task_databases() -> Result<Vec<TaskDatabase>, Error> {
    let client = http_client(TIMEOUT)?;
    let body = json!({
        "sort": {"direction": "descending", "timestamp": "last_edited_time"},
        "filter": {"property": "object", "value": "data_source"},
    });
    let (databases, _) = fetch_list(
        usize::MAX,
        None,
        body,
        |source, id| {
            (source["object"] == "data_source").then(|| TaskDatabase {
                id: id.into(),
                title: title(source),
            })
        },
        |body| authenticated(&client, API_VERSION, "POST", "/v1/search", Some(body)),
    )?;
    dlog::kv(
        "notion.task_databases",
        &[("count", &databases.len().to_string())],
    );
    Ok(databases)
}

#[derive(Clone, Debug)]
pub struct TaskProperty {
    pub name: String,
    id: String,
    kind: TaskPropertyKind,
}

#[derive(Clone, Debug)]
enum TaskPropertyKind {
    Checkbox,
    Status { completed: Vec<String> },
}

impl TaskProperty {
    fn open_filter(&self) -> Value {
        match &self.kind {
            TaskPropertyKind::Checkbox => {
                json!({"property": self.id, "checkbox": {"equals": false}})
            }
            TaskPropertyKind::Status { completed } => json!({"or": [
                {"property": self.id, "status": {"is_empty": true}},
                {"property": self.id, "status": {"does_not_equal": completed}},
            ]}),
        }
    }

    fn completion(&self) -> Value {
        let value = match &self.kind {
            TaskPropertyKind::Checkbox => json!({"checkbox": true}),
            TaskPropertyKind::Status { completed } => json!({"status": {"name": completed[0]}}),
        };
        json!({"properties": {(&self.id): value}})
    }
}

pub fn task_properties(database: &TaskDatabase) -> Result<Vec<TaskProperty>, Error> {
    let client = http_client(TIMEOUT)?;
    let path = format!("/v1/data_sources/{}", database.id);
    let schema = authenticated(&client, API_VERSION, "GET", &path, None)?;
    parse_task_properties(&schema)
}

fn parse_task_properties(schema: &Value) -> Result<Vec<TaskProperty>, Error> {
    let properties = schema["properties"]
        .as_object()
        .ok_or("Notion の項目を取得できません")?;
    Ok(properties
        .iter()
        .filter_map(|(name, property)| {
            let id = property["id"].as_str()?.to_owned();
            let kind = match property["type"].as_str()? {
                "checkbox" => TaskPropertyKind::Checkbox,
                "status" => {
                    let status = &property["status"];
                    let group = status["groups"].as_array()?.iter().find(|group| {
                        matches!(group["name"].as_str(), Some("Complete" | "完了"))
                    })?;
                    let options = status["options"].as_array()?;
                    let completed: Vec<String> = group["option_ids"]
                        .as_array()?
                        .iter()
                        .filter_map(|id| {
                            let option = options.iter().find(|option| option["id"] == *id)?;
                            Some(option["name"].as_str()?.into())
                        })
                        .collect();
                    if completed.is_empty() {
                        return None;
                    }
                    TaskPropertyKind::Status { completed }
                }
                _ => return None,
            };
            Some(TaskProperty {
                name: name.clone(),
                id,
                kind,
            })
        })
        .collect())
}

#[derive(Debug)]
pub struct Task {
    pub id: String,
    pub title: String,
}

pub fn open_tasks(database: &TaskDatabase, property: &TaskProperty) -> Result<Vec<Task>, Error> {
    let client = http_client(TIMEOUT)?;
    let path = format!("/v1/data_sources/{}/query", database.id);
    let body = json!({"filter": property.open_filter()});
    let (tasks, _) = fetch_list(
        usize::MAX,
        None,
        body,
        |page, id| {
            (page["object"] == "page").then(|| Task {
                id: id.into(),
                title: title(page),
            })
        },
        |body| authenticated(&client, API_VERSION, "POST", &path, Some(body)),
    )?;
    dlog::kv("notion.open_tasks", &[("count", &tasks.len().to_string())]);
    Ok(tasks)
}

pub fn complete_task(task_id: &str, property: &TaskProperty) -> Result<(), Error> {
    let client = http_client(TIMEOUT)?;
    let path = format!("/v1/pages/{task_id}");
    authenticated(
        &client,
        API_VERSION,
        "PATCH",
        &path,
        Some(&property.completion()),
    )?;
    widgets::bust();
    Ok(())
}

pub(crate) fn title(page: &Value) -> String {
    if let Some(properties) = page["properties"].as_object() {
        for property in properties
            .values()
            .filter(|property| property["type"] == "title")
        {
            if let Some(parts) = property["title"].as_array() {
                let title: String = parts
                    .iter()
                    .filter_map(|part| part["plain_text"].as_str())
                    .collect();
                if !title.is_empty() {
                    return title;
                }
            }
        }
    }
    page["title"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| part["plain_text"].as_str())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_page_property_and_database_titles() {
        assert_eq!(
            title(&json!({"properties": {
                "名前": {"type": "title", "title": [{"plain_text": "企画"}, {"plain_text": "案"}]},
            }})),
            "企画案"
        );
        assert_eq!(title(&json!({"title": [{"plain_text": "資料"}]})), "資料");
        assert_eq!(title(&json!({})), "");
    }

    #[test]
    fn accepts_notion_integration_tokens_only() {
        for prefix in ["secret_", "ntn_"] {
            let valid = format!("{prefix}0123456789abcdefghij");
            assert_eq!(integration_token(&format!(" \"{valid}\" ")).unwrap(), valid);
        }
        for invalid in [
            "",
            "secret_short",
            "xoxb_0123456789abcdefghij",
            "ntn_0123456789abcdefghij!",
        ] {
            assert!(integration_token(invalid).is_err());
        }
    }

    #[test]
    fn parses_page_results_in_response_order() {
        let response = json!({"results": [
            {"object": "database", "id": "db"},
            {"object": "page", "id": "a", "url": "https://notion.so/a", "last_edited_time": "2026-11-30T02:00:00Z",
             "properties": {"Name": {"type": "title", "title": [{"plain_text": "A"}]}}},
            {"object": "page", "id": "incomplete"},
            {"object": "page", "id": "trashed", "url": "https://notion.so/trashed", "last_edited_time": "2026-11-30T02:00:00Z", "in_trash": true},
            {"object": "page", "id": "is-archived", "url": "https://notion.so/archived", "last_edited_time": "2026-11-30T02:00:00Z", "is_archived": true},
            {"object": "page", "id": "invalid-url", "url": "file:///tmp/page", "last_edited_time": "2026-11-30T02:00:00Z"},
            {"object": "page", "id": "b", "url": "https://notion.so/b", "last_edited_time": "2026-11-30T01:00:00Z"}
        ]});
        let (parsed, _) =
            fetch_list(8, None, json!({}), parse_page, |_| Ok(response.clone())).unwrap();
        assert_eq!(
            parsed,
            [
                RecentPage {
                    id: "a".into(),
                    title: "A".into(),
                    url: "https://notion.so/a".into(),
                    last_edited: "2026-11-30T02:00:00Z".into()
                },
                RecentPage {
                    id: "b".into(),
                    title: "".into(),
                    url: "https://notion.so/b".into(),
                    last_edited: "2026-11-30T01:00:00Z".into()
                },
            ]
        );
        let (empty, _) = fetch_list(8, None, json!({}), parse_page, |_| {
            Ok(json!({"results": []}))
        })
        .unwrap();
        assert!(empty.is_empty());
        assert!(fetch_list(8, None, json!({}), parse_page, |_| Ok(json!({}))).is_err());
    }

    #[test]
    fn recent_pages_follow_the_cursor_and_keep_unique_pages() {
        let page = |id: &str| {
            json!({
                "object": "page", "id": id, "url": format!("https://notion.so/{id}"),
                "last_edited_time": "2026-11-30T02:00:00Z",
            })
        };
        let mut calls = 0;
        let (pages, cursor) = fetch_list(2, None, json!({}), parse_page, |body| {
            calls += 1;
            match calls {
                1 => {
                    assert_eq!(body["page_size"], 2);
                    assert!(body.get("start_cursor").is_none());
                    Ok(json!({"results": [page("one")], "has_more": true, "next_cursor": "next"}))
                }
                2 => {
                    assert_eq!(body["page_size"], 1);
                    assert_eq!(body["start_cursor"], "next");
                    Ok(json!({"results": [page("one")], "has_more": true, "next_cursor": "after-duplicate"}))
                }
                3 => {
                    assert_eq!(body["page_size"], 1);
                    assert_eq!(body["start_cursor"], "after-duplicate");
                    Ok(json!({"results": [page("two")], "has_more": true, "next_cursor": "after-two"}))
                }
                _ => panic!("unexpected search"),
            }
        })
        .unwrap();
        assert_eq!(cursor.as_deref(), Some("after-two"));
        assert_eq!(
            pages
                .iter()
                .map(|page| page.id.as_str())
                .collect::<Vec<_>>(),
            ["one", "two"]
        );
    }

    #[test]
    fn recent_pages_fail_when_search_repeats_its_cursor() {
        let result = fetch_list(8, Some("repeated"), json!({}), parse_page, |body| {
            assert_eq!(body["start_cursor"], "repeated");
            Ok(json!({"results": [], "has_more": true, "next_cursor": "repeated"}))
        });
        assert!(result.is_err());
    }

    #[test]
    fn recent_pages_load_beyond_the_first_eight() {
        let first_batch = json!({
            "results": (0..8).map(|index| json!({
                "object": "page", "id": index.to_string(),
                "url": format!("https://notion.so/{index}"),
                "last_edited_time": "2026-11-30T02:00:00Z",
            })).collect::<Vec<_>>(),
            "has_more": true,
            "next_cursor": "page-nine"
        });
        let (recent, cursor) =
            fetch_list(8, None, json!({}), parse_page, |_| Ok(first_batch.clone())).unwrap();
        assert_eq!(recent.len(), 8);
        let (older, end) = fetch_list(8, cursor.as_deref(), json!({}), parse_page, |body| {
            assert_eq!(body["start_cursor"], "page-nine");
            Ok(json!({"results": [{
                "object": "page", "id": "older", "url": "https://notion.so/older",
                "last_edited_time": "2026-11-28T00:00:00Z"
            }], "has_more": false}))
        })
        .unwrap();
        assert_eq!(older[0].url, "https://notion.so/older");
        assert!(end.is_none());
    }

    #[test]
    fn retries_only_unauthorized_and_only_once() {
        let mut attempts = Vec::new();
        let result = retry_unauthorized(
            "expired",
            |token| {
                attempts.push(token.to_owned());
                if token == "new" {
                    Ok(42)
                } else {
                    Err(Error::Reconnect)
                }
            },
            |expired| {
                assert_eq!(expired, "expired");
                Ok("new".into())
            },
        );
        assert_eq!(result, Ok(42));
        assert_eq!(attempts, ["expired", "new"]);

        let mut attempts = 0;
        assert_eq!(
            retry_unauthorized(
                "expired",
                |_| {
                    attempts += 1;
                    Err::<(), _>(Error::Reconnect)
                },
                |_| Ok("new".into()),
            ),
            Err(Error::Reconnect)
        );
        assert_eq!(attempts, 2);

        assert_eq!(
            retry_unauthorized(
                "valid",
                |_| Err::<(), _>("timeout".into()),
                |_| panic!("must not refresh")
            ),
            Err("timeout".into())
        );
        let mut attempts = 0;
        assert_eq!(
            retry_unauthorized(
                "expired",
                |_| {
                    attempts += 1;
                    Err::<(), _>(Error::Reconnect)
                },
                |_| Err(Error::Reconnect),
            ),
            Err(Error::Reconnect)
        );
        assert_eq!(attempts, 1);
    }

    #[test]
    fn token_exchange_distinguishes_revocation_from_failures() {
        assert_eq!(
            parse_token_exchange(StatusCode::BAD_REQUEST, r#"{"code":"invalid_grant"}"#),
            Err(Error::Reconnect)
        );
        assert_eq!(
            parse_token_exchange(StatusCode::UNAUTHORIZED, r#"{"code":"invalid_client"}"#),
            Err(Error::Reconnect)
        );
        assert!(matches!(
            parse_token_exchange(StatusCode::TOO_MANY_REQUESTS, ""),
            Err(Error::Request(_))
        ));
        assert_eq!(
            parse_token_exchange(
                StatusCode::OK,
                r#"{"access_token":"new","refresh_token":"rotated"}"#
            ),
            Ok(("new".into(), "rotated".into()))
        );
    }

    #[test]
    fn task_status_uses_the_schema_group_instead_of_option_names() {
        let schema = json!({"properties": {
            "進み具合": {"id": "stat", "type": "status", "status": {
                "groups": [{"name":"To-do","option_ids":["open"]},
                           {"name":"Complete","option_ids":["finish", "archive"]}],
                "options": [{"id":"open","name":"Done"}, {"id":"finish","name":"提出"},
                            {"id":"archive","name":"保管"}]
            }},
            "タイトル": {"id": "title", "type": "title", "title": {}}
        }});
        let properties = parse_task_properties(&schema).unwrap();
        let [property] = properties.as_slice() else {
            panic!("expected one status property")
        };
        assert_eq!(property.name, "進み具合");
        assert_eq!(
            property.open_filter(),
            json!({"or": [
                {"property":"stat","status":{"is_empty":true}},
                {"property":"stat","status":{"does_not_equal":["提出", "保管"]}}
            ]})
        );
        assert_eq!(
            property.completion(),
            json!({"properties":{"stat":{"status":{"name":"提出"}}}})
        );
    }

    #[test]
    fn task_checkbox_candidates_keep_their_own_property_ids() {
        let schema = json!({"properties": {
            "確認": {"id": "check", "type": "checkbox", "checkbox": {}},
            "完了": {"id": "done", "type": "checkbox", "checkbox": {}},
            "状態": {"id": "unused", "type": "status", "status": {
                "groups": [{"name":"Complete","option_ids":[]}],
                "options": [{"id":"open","name":"Done"}]
            }}
        }});
        let properties = parse_task_properties(&schema).unwrap();
        assert_eq!(properties.len(), 2);
        let done = properties
            .iter()
            .find(|property| property.name == "完了")
            .unwrap();
        assert_eq!(
            done.open_filter(),
            json!({"property":"done","checkbox":{"equals":false}})
        );
        assert_eq!(
            done.completion(),
            json!({"properties":{"done":{"checkbox":true}}})
        );
    }
}
