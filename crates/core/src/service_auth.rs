//! Linear・Jira・Bitbucket・Gitea の OAuth。クライアント ID はユーザーが作ったアプリのものを保存する。
//! 他アプリの認証ファイルは読まない。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::oauth;

pub const REDIRECT: &str = "http://127.0.0.1:4784/callback";
pub const PORT: u16 = 4784;

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Service {
    Linear,
    Jira,
    Bitbucket,
    /// Gitea・Forgejo・Codeberg。インスタンスのホスト名ごとにアプリを作る。
    Gitea(String),
}

impl Default for Service {
    fn default() -> Self {
        Self::Linear
    }
}

impl Service {
    pub fn key(&self) -> String {
        match self {
            Self::Linear => "linear".into(),
            Self::Jira => "jira".into(),
            Self::Bitbucket => "bitbucket".into(),
            Self::Gitea(host) => format!("gitea:{}", host.to_ascii_lowercase()),
        }
    }

    pub fn label(&self) -> String {
        match self {
            Self::Linear => "Linear".into(),
            Self::Jira => "Jira".into(),
            Self::Bitbucket => "Bitbucket".into(),
            Self::Gitea(host) => host.clone(),
        }
    }

    /// クライアント ID を用意する手順。
    pub fn guide(&self) -> Vec<String> {
        let redirect = format!("リダイレクト URL に {REDIRECT} を入れる");
        match self {
            Self::Linear => vec![
                "Linear の Settings → API → OAuth applications で「New」を押す".into(),
                redirect,
                "作成後の Client ID と Client secret を下に入れる".into(),
            ],
            Self::Jira => vec![
                "developer.atlassian.com の Developer console で OAuth 2.0 (3LO) のアプリを作る".into(),
                "Permissions で Jira API に read:jira-work と write:jira-work を足す".into(),
                format!("Authorization の Callback URL に {REDIRECT} を入れる"),
                "Settings の Client ID と Secret を下に入れる".into(),
            ],
            Self::Bitbucket => vec![
                "Bitbucket の Workspace settings → OAuth consumers で「Add consumer」を押す".into(),
                format!("Callback URL に {REDIRECT} を入れる"),
                "権限に Pull requests・Issues・Repositories の Read を付ける".into(),
                "作成後の Key と Secret を下に入れる".into(),
            ],
            Self::Gitea(host) => vec![
                format!("{host} の Settings → Applications で OAuth2 アプリを作る"),
                format!("リダイレクト URI に {REDIRECT} を入れる（Confidential client のまま）"),
                "作成後の Client ID と Client secret を下に入れる".into(),
            ],
        }
    }

    fn authorize_url(&self, client: &str, state: &str, challenge: &str) -> String {
        let (client, redirect, state) = (oauth::urlenc(client), oauth::urlenc(REDIRECT), oauth::urlenc(state));
        match self {
            Self::Linear => format!(
                "https://linear.app/oauth/authorize?client_id={client}&redirect_uri={redirect}&response_type=code&scope=read,write&state={state}&code_challenge={challenge}&code_challenge_method=S256"
            ),
            Self::Jira => format!(
                "https://auth.atlassian.com/authorize?audience=api.atlassian.com&client_id={client}&scope={}&redirect_uri={redirect}&state={state}&response_type=code&prompt=consent",
                oauth::urlenc("read:jira-work write:jira-work offline_access")
            ),
            Self::Bitbucket => format!(
                "https://bitbucket.org/site/oauth2/authorize?client_id={client}&response_type=code&state={state}"
            ),
            Self::Gitea(host) => format!(
                "https://{host}/login/oauth/authorize?client_id={client}&redirect_uri={redirect}&response_type=code&state={state}&code_challenge={challenge}&code_challenge_method=S256"
            ),
        }
    }

    fn token_url(&self) -> String {
        match self {
            Self::Linear => "https://api.linear.app/oauth/token".into(),
            Self::Jira => "https://auth.atlassian.com/oauth/token".into(),
            Self::Bitbucket => "https://bitbucket.org/site/oauth2/access_token".into(),
            Self::Gitea(host) => format!("https://{host}/login/oauth/access_token"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Client {
    pub id: String,
    pub secret: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Token {
    pub access: String,
    #[serde(default)]
    pub refresh: String,
    /// 期限切れの時刻（epoch 秒）。0 は期限なし。
    #[serde(default)]
    pub expires_at: u64,
    /// サービスごとの追加情報。Jira は「cloud ID|サイトの URL」。
    #[serde(default)]
    pub extra: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    clients: BTreeMap<String, Client>,
    #[serde(default)]
    tokens: BTreeMap<String, Token>,
}

fn store_path() -> PathBuf {
    crate::sys::home_dir().join(".hisyocode/service_oauth.json")
}

fn load(path: &Path) -> Store {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn save(path: &Path, store: &Store) -> Result<(), String> {
    let dir = path.parent().ok_or("設定の保存先がありません")?;
    crate::events::ensure_dir(dir).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec_pretty(store).map_err(|error| error.to_string())?;
    crate::events::save_atomic(dir, path, &bytes).map_err(|error| error.to_string())
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

pub fn client(service: &Service) -> Option<Client> {
    load(&store_path()).clients.remove(&service.key()).filter(|client| !client.id.is_empty())
}

pub fn save_client(service: &Service, id: &str, secret: &str) -> Result<(), String> {
    let (id, secret) = (id.trim(), secret.trim());
    if id.is_empty() || secret.is_empty() {
        return Err("クライアント ID とシークレットが必要です".into());
    }
    let path = store_path();
    let mut store = load(&path);
    store.clients.insert(service.key(), Client { id: id.into(), secret: secret.into() });
    save(&path, &store)
}

pub fn connected(service: &Service) -> bool {
    load(&store_path()).tokens.get(&service.key()).is_some_and(|token| !token.access.is_empty())
}

pub fn disconnect(service: &Service) -> Result<(), String> {
    let path = store_path();
    let mut store = load(&path);
    store.tokens.remove(&service.key());
    save(&path, &store)
}

fn form(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(key, value)| format!("{key}={}", oauth::urlenc(value)))
        .collect::<Vec<_>>()
        .join("&")
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    error: Option<String>,
}

fn parse_token(raw: &str, previous_refresh: &str, now: u64) -> Result<Token, String> {
    let response: TokenResponse = serde_json::from_str(raw).map_err(|_| "ログインの応答を読めません".to_owned())?;
    let access = response.access_token.filter(|token| !token.is_empty()).ok_or_else(|| {
        response.error.map_or_else(|| "ログインできませんでした".to_owned(), |error| format!("ログインできませんでした（{error}）"))
    })?;
    Ok(Token {
        access,
        refresh: response.refresh_token.filter(|token| !token.is_empty()).unwrap_or_else(|| previous_refresh.to_owned()),
        expires_at: response.expires_in.map_or(0, |seconds| now + seconds),
        extra: String::new(),
    })
}

fn token_request(service: &Service, client: &Client, grant: &[(&str, &str)]) -> Result<String, String> {
    let http = reqwest::blocking::Client::builder()
        .timeout(TIMEOUT)
        .build()
        .map_err(|error| error.to_string())?;
    let request = http.post(service.token_url()).header("Accept", "application/json");
    let request = match service {
        Service::Bitbucket => request
            .basic_auth(&client.id, Some(&client.secret))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form(grant)),
        Service::Jira => {
            let mut body = serde_json::Map::new();
            body.insert("client_id".into(), client.id.clone().into());
            body.insert("client_secret".into(), client.secret.clone().into());
            for (key, value) in grant {
                body.insert((*key).into(), (*value).into());
            }
            request.header("Content-Type", "application/json").body(serde_json::Value::Object(body).to_string())
        }
        _ => {
            let mut fields = vec![("client_id", client.id.as_str()), ("client_secret", client.secret.as_str())];
            fields.extend_from_slice(grant);
            request.header("Content-Type", "application/x-www-form-urlencoded").body(form(&fields))
        }
    };
    request.send().and_then(|response| response.text()).map_err(|error| error.to_string())
}

/// ブラウザで許可を受け、トークンを保存する。やめるときは先に `oauth::reset_listen` を呼ぶ。
pub fn login(service: &Service) -> Result<(), String> {
    let client = client(service).ok_or("クライアント ID が未設定です")?;
    if oauth::listen_canceled() {
        return Err("やめました".into());
    }
    let state = oauth::random_state();
    let (verifier, challenge) = oauth::pkce();
    crate::sys::open_url(&service.authorize_url(&client.id, &state, &challenge))?;
    let code = oauth::listen_code_with_state(PORT, Duration::from_secs(180), Some(&state))?;
    let raw = token_request(
        service,
        &client,
        &[
            ("grant_type", "authorization_code"),
            ("code", &code),
            ("redirect_uri", REDIRECT),
            ("code_verifier", &verifier),
        ],
    )?;
    let mut token = parse_token(&raw, "", now_secs())?;
    if *service == Service::Jira {
        token.extra = jira_cloud_id(&token.access)?;
    }
    let path = store_path();
    let mut store = load(&path);
    store.tokens.insert(service.key(), token);
    save(&path, &store)
}

fn jira_cloud_id(access: &str) -> Result<String, String> {
    #[derive(Deserialize)]
    struct Site {
        id: String,
        url: String,
    }
    let http = reqwest::blocking::Client::builder().timeout(TIMEOUT).build().map_err(|error| error.to_string())?;
    let raw = http
        .get("https://api.atlassian.com/oauth/token/accessible-resources")
        .bearer_auth(access)
        .header("Accept", "application/json")
        .send()
        .and_then(|response| response.text())
        .map_err(|error| error.to_string())?;
    serde_json::from_str::<Vec<Site>>(&raw)
        .ok()
        .and_then(|sites| sites.into_iter().next())
        .map(|site| format!("{}|{}", site.id, site.url.trim_end_matches('/')))
        .ok_or_else(|| "Jira のサイトが見つかりません".into())
}

/// 有効なアクセストークン。期限が近ければ更新トークンで取り直す。
pub fn token(service: &Service) -> Result<Token, String> {
    let path = store_path();
    let mut store = load(&path);
    let key = service.key();
    let current = store.tokens.get(&key).cloned().filter(|token| !token.access.is_empty()).ok_or("NEED_LOGIN")?;
    if current.expires_at == 0 || now_secs() + 60 < current.expires_at {
        return Ok(current);
    }
    let client = store.clients.get(&key).cloned().ok_or("NEED_LOGIN")?;
    if current.refresh.is_empty() {
        return Err("NEED_LOGIN".into());
    }
    let raw = token_request(service, &client, &[("grant_type", "refresh_token"), ("refresh_token", &current.refresh)])?;
    let mut fresh = parse_token(&raw, &current.refresh, now_secs()).map_err(|_| "NEED_LOGIN".to_owned())?;
    fresh.extra = current.extra;
    store.tokens.insert(key, fresh.clone());
    save(&path, &store)?;
    Ok(fresh)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_urls_carry_state_and_redirect() {
        let url = Service::Linear.authorize_url("cid", "st", "ch");
        assert!(url.starts_with("https://linear.app/oauth/authorize?client_id=cid"));
        assert!(url.contains("redirect_uri=http%3A%2F%2F127.0.0.1%3A4784%2Fcallback"));
        assert!(url.contains("state=st") && url.contains("code_challenge=ch"));
        let gitea = Service::Gitea("git.example.com".into()).authorize_url("cid", "st", "ch");
        assert!(gitea.starts_with("https://git.example.com/login/oauth/authorize?"));
        assert!(Service::Jira.authorize_url("cid", "st", "ch").contains("audience=api.atlassian.com"));
        assert!(!Service::Bitbucket.authorize_url("cid", "st", "ch").contains("code_challenge"));
    }

    #[test]
    fn token_response_keeps_old_refresh_and_reports_errors() {
        let token = parse_token(r#"{"access_token":"a","expires_in":3600}"#, "old", 100).unwrap();
        assert_eq!((token.access.as_str(), token.refresh.as_str(), token.expires_at), ("a", "old", 3700));
        let error = parse_token(r#"{"error":"invalid_grant"}"#, "", 0).unwrap_err();
        assert!(error.contains("invalid_grant"));
    }

    #[test]
    fn store_round_trips_clients_and_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(".hisyocode/service_oauth.json");
        let mut store = Store::default();
        store.clients.insert(Service::Jira.key(), Client { id: "i".into(), secret: "s".into() });
        store.tokens.insert(Service::Jira.key(), Token { access: "t".into(), ..Token::default() });
        save(&path, &store).unwrap();
        let loaded = load(&path);
        assert_eq!(loaded.clients["jira"].id, "i");
        assert_eq!(loaded.tokens["jira"].access, "t");
        assert_eq!(Service::Gitea("Git.Example.com".into()).key(), "gitea:git.example.com");
    }
}
