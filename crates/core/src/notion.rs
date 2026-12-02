//! Notion authentication and API access shared by the desktop plugin and widgets.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use reqwest::{Method, Url};
use serde_json::{json, Value};

use crate::{dlog, oauth, widgets};

const API_ORIGIN: &str = "https://api.notion.com";
const API_VERSION: &str = "2022-06-28";

pub fn token() -> String {
    widgets::load_cfg().notion.trim().to_owned()
}

fn save_token(access: &str, refresh: &str) -> Result<(), String> {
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
    let basic = oauth::b64(&format!("{id}:{secret}"));
    let out = oauth::curl_post(
        &format!("{API_ORIGIN}/v1/oauth/token"),
        &[
            ("Authorization", &format!("Basic {basic}")),
            ("Content-Type", "application/json"),
        ],
        &body.to_string(),
    )?;
    let response: Value = serde_json::from_str(&out).unwrap_or_default();
    let access = response["access_token"].as_str().unwrap_or_default();
    if access.is_empty() {
        return Err(response["error_description"]
            .as_str()
            .or_else(|| response["error"].as_str())
            .unwrap_or("Notion のトークンが取れません")
            .into());
    }
    save_token(
        access,
        response["refresh_token"].as_str().unwrap_or_default(),
    )?;
    Ok("つながりました".into())
}

pub fn request(method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
    request_with_token(&token(), method, path, body, Duration::from_secs(12))
}

pub(crate) fn request_with_token(
    token: &str,
    method: &str,
    path: &str,
    body: Option<&Value>,
    timeout: Duration,
) -> Result<Value, String> {
    if token.is_empty() {
        return Err("Notion にログインして".into());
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
    let client = reqwest::blocking::Client::builder()
        .timeout(timeout)
        .build()
        .map_err(|err| err.without_url().to_string())?;
    let mut request = client
        .request(method.clone(), url)
        .bearer_auth(token)
        .header("Notion-Version", API_VERSION)
        .header("Content-Type", "application/json");
    if matches!(method, Method::POST | Method::PATCH) {
        request = request.body(body.map_or_else(|| "{}".into(), Value::to_string));
    }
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
        "notion.request",
        &[
            ("method", method.as_str()),
            ("status", &status),
            ("ms", &start.elapsed().as_millis().to_string()),
        ],
    );
    let raw = response
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.text())
        .map_err(|err| err.without_url().to_string())?;
    serde_json::from_str(&raw).map_err(|err| err.to_string())
}

#[derive(Debug, PartialEq, Eq)]
pub struct RecentPage {
    pub id: String,
    pub title: String,
    pub url: String,
    pub last_edited: String,
}

pub fn recent_pages(limit: usize) -> Result<Vec<RecentPage>, String> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let token = token();
    let pages = search_pages(limit, |body| {
        request_with_token(
            &token,
            "POST",
            "/v1/search",
            Some(body),
            Duration::from_secs(12),
        )
    })?;
    dlog::kv(
        "notion.recent_pages",
        &[
            ("limit", &limit.to_string()),
            ("count", &pages.len().to_string()),
        ],
    );
    Ok(pages)
}

fn search_pages(
    limit: usize,
    mut search: impl FnMut(&Value) -> Result<Value, String>,
) -> Result<Vec<RecentPage>, String> {
    let mut pages = Vec::new();
    let mut ids = HashSet::new();
    let mut cursors = HashSet::new();
    let mut body = json!({
        "sort": {"direction": "descending", "timestamp": "last_edited_time"},
        "filter": {"property": "object", "value": "page"},
    });
    while pages.len() < limit {
        body["page_size"] = json!((limit - pages.len()).min(100));
        let response = search(&body)?;
        pages.extend(parse_pages(&response)?.filter(|page| ids.insert(page.id.clone())));
        if pages.len() >= limit || response["has_more"] == false {
            break;
        }
        let Some(cursor) = response["next_cursor"]
            .as_str()
            .filter(|cursor| !cursor.is_empty())
        else {
            if response["has_more"] == true {
                return Err("Notion の検索結果を最後まで取得できません".into());
            }
            break;
        };
        if !cursors.insert(cursor.to_owned()) {
            return Err("Notion の検索結果を最後まで取得できません".into());
        }
        body["start_cursor"] = json!(cursor);
    }
    pages.truncate(limit);
    Ok(pages)
}

fn parse_pages(response: &Value) -> Result<impl Iterator<Item = RecentPage> + '_, String> {
    let pages = response["results"]
        .as_array()
        .ok_or("Notion の検索結果が不正")?;
    Ok(pages.iter().filter_map(|page| {
        if page["object"] != "page" || page["archived"] == true || page["in_trash"] == true {
            return None;
        }
        let id = page["id"].as_str().filter(|id| !id.trim().is_empty())?;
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
    }))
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
    page.pointer("/title/0/plain_text")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .into()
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
            {"object": "page", "id": "archived", "url": "https://notion.so/archived", "last_edited_time": "2026-11-30T02:00:00Z", "archived": true},
            {"object": "page", "id": "invalid-url", "url": "file:///tmp/page", "last_edited_time": "2026-11-30T02:00:00Z"},
            {"object": "page", "id": "b", "url": "https://notion.so/b", "last_edited_time": "2026-11-30T01:00:00Z"}
        ]});
        let parsed: Vec<_> = parse_pages(&response).unwrap().collect();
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
        assert_eq!(parse_pages(&json!({"results": []})).unwrap().count(), 0);
        assert!(parse_pages(&json!({})).is_err());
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
        let pages = search_pages(2, |body| {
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
                    Ok(json!({"results": [page("one"), page("two")], "has_more": false}))
                }
                _ => panic!("unexpected search"),
            }
        })
        .unwrap();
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
        let mut calls = 0;
        let result = search_pages(2, |_| {
            calls += 1;
            assert!(calls <= 2);
            Ok(json!({"results": [], "has_more": true, "next_cursor": "repeated"}))
        });
        assert_eq!(calls, 2);
        assert!(result.is_err());
    }
}
