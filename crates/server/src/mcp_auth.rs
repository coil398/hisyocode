//! MCP のクライアント登録、認可、トークン。デスクトップだけが最終承認と発行を行う。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::{Host, Url};

const SIGN_IN_TTL: u64 = 30 * 24 * 60 * 60;
const ACCESS_TTL: u64 = 60 * 60;
const PENDING_TTL: u64 = 10 * 60;
const CODE_TTL: u64 = 60;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    #[default]
    Read,
    Supervised,
    Full,
}

impl Scope {
    pub const ALL: [Self; 3] = [Self::Read, Self::Supervised, Self::Full];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Supervised => "supervised",
            Self::Full => "full",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Read => "読み取り",
            Self::Supervised => "操作（承認は手動）",
            Self::Full => "すべて許可",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Read => "ワークスペースや会話を見る",
            Self::Supervised => "スレッドの開始・送信・停止ができる（操作の承認はアプリで手動対応）",
            Self::Full => "承認方法の指定、操作の承認、質問への回答まで自動で行える",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|scope| scope.as_str() == text)
    }
}

#[derive(Clone)]
pub struct Authorization {
    inner: Arc<Mutex<Inner>>,
}

struct Inner {
    path: Option<PathBuf>,
    db: Option<Connection>,
    https_origin: Option<String>,
    pending: BTreeMap<String, Pending>,
    codes: BTreeMap<String, Code>,
}

#[derive(Clone)]
pub struct PendingApproval {
    pub id: String,
    pub client_name: String,
    pub redirect_uri: String,
    pub scope: Scope,
}

impl PendingApproval {
    pub fn display_code(&self) -> &str {
        &self.id[..8]
    }
}

#[derive(Clone)]
pub struct Grant {
    pub id: String,
    pub client_name: String,
    pub scope: Scope,
    pub last_used: Option<u64>,
    pub oauth: bool,
}

#[derive(Deserialize, Serialize)]
pub(crate) struct Registration {
    #[serde(default = "default_name")]
    pub client_name: String,
    pub redirect_uris: Vec<String>,
    #[serde(default = "public_client")]
    pub token_endpoint_auth_method: String,
    #[serde(default)]
    pub grant_types: Option<Vec<String>>,
    #[serde(default)]
    pub response_types: Option<Vec<String>>,
}

fn default_name() -> String {
    "MCP クライアント".into()
}
fn public_client() -> String {
    "none".into()
}

pub(crate) type Fields = BTreeMap<String, String>;

struct Pending {
    intent: Intent,
    client_name: String,
    expires: u64,
    phase: Phase,
}

struct Intent {
    client: String,
    redirect: String,
    challenge: String,
    state: Option<String>,
    resource: String,
    issuer: String,
    max_scope: Scope,
}

#[derive(Clone, Copy)]
enum Phase {
    Browser,
    Desktop(Scope),
    Allowed(Scope),
    Denied,
}

struct Code {
    intent: Intent,
    client_name: String,
    scope: Scope,
    expires: u64,
}

pub(crate) struct AuthPage {
    pub id: String,
    pub client_name: String,
    pub redirect: String,
    pub max_scope: Scope,
}

#[derive(Serialize)]
pub(crate) struct Tokens {
    access_token: String,
    token_type: &'static str,
    refresh_token: String,
    expires_in: u64,
    scope: &'static str,
}

pub(crate) enum Handoff {
    Waiting { client_name: String },
    Redirect(String),
}

pub(crate) type AuthResult<T> = Result<T, &'static str>;
const STORAGE: &str = "server_error";
const INVALID: &str = "invalid_request";
const INVALID_GRANT: &str = "invalid_grant";

impl Authorization {
    pub fn persisted(home: &Path) -> Self {
        Self::new(Some(home.join(".hisyocode").join("mcp-auth.sqlite3")))
    }

    pub fn memory() -> Self {
        Self::new(None)
    }

    fn new(path: Option<PathBuf>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                path,
                db: None,
                https_origin: None,
                pending: BTreeMap::new(),
                codes: BTreeMap::new(),
            })),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn set_https_origin(&self, origin: Option<String>) {
        self.lock().https_origin = origin;
    }

    pub(crate) fn https_origin(&self) -> Option<String> {
        self.lock().https_origin.clone()
    }

    pub fn pending(&self, now: SystemTime) -> Vec<PendingApproval> {
        let mut inner = self.lock();
        inner.prune(now_s(now));
        inner
            .pending
            .iter()
            .filter_map(|(id, pending)| match pending.phase {
                Phase::Desktop(scope) => Some(PendingApproval {
                    id: id.clone(),
                    client_name: pending.client_name.clone(),
                    redirect_uri: pending.intent.redirect.clone(),
                    scope,
                }),
                _ => None,
            })
            .collect()
    }

    /// Only the trusted desktop holds this API. There is no HTTP route for it.
    pub fn decide(&self, id: &str, allow: bool, now: SystemTime) -> AuthResult<()> {
        let mut inner = self.lock();
        inner.prune(now_s(now));
        let pending = inner
            .pending
            .get_mut(id)
            .ok_or("リクエストの期限切れ")?;
        let Phase::Desktop(scope) = pending.phase else {
            return Err("ブラウザの確認が必要");
        };
        pending.phase = if allow {
            Phase::Allowed(scope)
        } else {
            Phase::Denied
        };
        hisyocode_core::dlog::kv(
            "mcp.approval",
            &[
                ("allowed", if allow { "true" } else { "false" }),
                ("scope", scope.as_str()),
            ],
        );
        Ok(())
    }

    pub fn clear_pending(&self) {
        let mut inner = self.lock();
        inner.pending.clear();
        inner.codes.clear();
    }

    pub fn grants(&self, now: SystemTime) -> AuthResult<Vec<Grant>> {
        let mut inner = self.lock();
        let db = inner.db()?;
        let mut stmt = db
            .prepare(
                "SELECT id, name, scope, last_used, client IS NOT NULL
            FROM grants WHERE expires > ?1 ORDER BY COALESCE(last_used, created) DESC",
            )
            .map_err(db_error)?;
        let grants = stmt
            .query_map([now_s(now)], |row| {
                let scope: String = row.get(2)?;
                Ok(Grant {
                    id: row.get(0)?,
                    client_name: row.get(1)?,
                    scope: Scope::parse(&scope).ok_or(rusqlite::Error::InvalidQuery)?,
                    last_used: row.get(3)?,
                    oauth: row.get(4)?,
                })
            })
            .map_err(db_error)?;
        grants.collect::<Result<_, _>>().map_err(db_error)
    }

    pub fn issue_bearer(&self, name: &str, scope: Scope, now: SystemTime) -> AuthResult<String> {
        valid_name(name)?;
        let token = format!("hym_{}", secret());
        let now = now_s(now);
        self.lock()
            .db()?
            .execute(
                "INSERT INTO grants (id, name, scope, created, expires, access, access_expires)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5)",
                params![
                    uuid::Uuid::new_v4().to_string(),
                    name.trim(),
                    scope.as_str(),
                    now,
                    now + SIGN_IN_TTL,
                    hash(&token)
                ],
            )
            .map_err(db_error)?;
        Ok(token)
    }

    /// 発行済みのトークンがまだ有効なら期限を延ばす。取り消し済みや期限切れなら `false`。
    pub fn renew_bearer(&self, token: &str, scope: Scope, now: SystemTime) -> AuthResult<bool> {
        let now = now_s(now);
        let renewed = self.lock().db()?.execute(
            "UPDATE grants SET expires = ?1, access_expires = ?1
             WHERE access = ?2 AND scope = ?3 AND access_expires > ?4 AND expires > ?4",
            params![now + SIGN_IN_TTL, hash(token), scope.as_str(), now],
        ).map_err(db_error)?;
        Ok(renewed == 1)
    }

    pub fn revoke(&self, id: &str) -> AuthResult<()> {
        self.lock()
            .db()?
            .execute("DELETE FROM grants WHERE id = ?1", [id])
            .map_err(db_error)?;
        Ok(())
    }

    /// Change only an existing, unexpired client grant. Does not issue new tokens.
    /// The MCP settings route requires a full-access caller.
    pub(crate) fn set_grant_scope(
        &self,
        id: &str,
        scope: Scope,
        now: SystemTime,
    ) -> AuthResult<bool> {
        let updated = self.lock().db()?.execute(
            "UPDATE grants SET scope = ?1 WHERE id = ?2 AND expires > ?3",
            params![scope.as_str(), id, now_s(now)],
        ).map_err(db_error)?;
        Ok(updated == 1)
    }

    pub(crate) fn authenticate(
        &self,
        token: &str,
        resource: &str,
        now: SystemTime,
        record: bool,
    ) -> AuthResult<Option<Scope>> {
        if !token.starts_with("hym_") || token.len() != 47 {
            return Ok(None);
        }
        let now = now_s(now);
        let digest = hash(token);
        let mut inner = self.lock();
        let db = inner.db()?;
        let scope: Option<String> = db
            .query_row(
                "SELECT scope FROM grants WHERE access = ?1 AND (resource = ?2 OR resource IS NULL)
             AND access_expires > ?3 AND expires > ?3",
                params![digest, resource, now],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_error)?;
        if record && scope.is_some() {
            db.execute(
                "UPDATE grants SET last_used = ?1 WHERE access = ?2 AND last_used IS NOT ?1",
                params![now, digest],
            )
            .map_err(db_error)?;
        }
        Ok(scope.as_deref().and_then(Scope::parse))
    }

    pub(crate) fn register(&self, info: &Registration, issuer: &str) -> AuthResult<String> {
        valid_name(&info.client_name)?;
        if info.token_endpoint_auth_method != "none"
            || info.redirect_uris.is_empty()
            || info.redirect_uris.len() > 10
            || info.redirect_uris.iter().any(|uri| !valid_redirect(uri))
            || info.grant_types.as_ref().is_some_and(|types| {
                !types.iter().any(|ty| ty == "authorization_code")
                    || types
                        .iter()
                        .any(|ty| !matches!(ty.as_str(), "authorization_code" | "refresh_token"))
            })
            || info
                .response_types
                .as_ref()
                .is_some_and(|types| types != &["code"])
        {
            return Err("invalid_client_metadata");
        }
        let id = uuid::Uuid::new_v4().to_string();
        let uris = serde_json::to_string(&info.redirect_uris).map_err(|_| INVALID)?;
        self.lock()
            .db()?
            .execute(
                "INSERT INTO clients (id, name, redirects, issuer) VALUES (?1, ?2, ?3, ?4)",
                params![id, info.client_name.trim(), uris, issuer],
            )
            .map_err(db_error)?;
        Ok(id)
    }

    pub(crate) fn authorize(
        &self,
        fields: &Fields,
        issuer: &str,
        now: SystemTime,
    ) -> AuthResult<AuthPage> {
        let mut inner = self.lock();
        let now = now_s(now);
        let client = field(fields, "client_id")?;
        let redirect = field(fields, "redirect_uri")?;
        let challenge = field(fields, "code_challenge")?;
        if field(fields, "response_type")? != "code"
            || field(fields, "code_challenge_method")? != "S256"
            || challenge.len() != 43
            || URL_SAFE_NO_PAD
                .decode(challenge)
                .map_or(true, |v| v.len() != 32)
        {
            return Err(INVALID);
        }
        let resource = format!("{issuer}/mcp");
        check_resource(fields, &resource)?;
        let max_scope = match fields.get("scope") {
            Some(scope) => {
                let requested: Vec<_> = scope
                    .split_whitespace()
                    .filter(|s| *s != "offline_access")
                    .collect();
                if requested.iter().any(|s| Scope::parse(s).is_none()) {
                    return Err("invalid_scope");
                }
                requested
                    .into_iter()
                    .filter_map(Scope::parse)
                    .max()
                    .unwrap_or(Scope::Full)
            }
            None => Scope::Full,
        };
        inner.prune(now);
        if inner.pending.len() + inner.codes.len() >= 128 {
            return Err("temporarily_unavailable");
        }
        let (name, redirects): (String, String) = inner
            .db()?
            .query_row(
                "SELECT name, redirects FROM clients WHERE id = ?1 AND issuer = ?2",
                params![client, issuer],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(db_error)?
            .ok_or("invalid_client")?;
        let redirects: Vec<String> = serde_json::from_str(&redirects).map_err(|_| STORAGE)?;
        if !redirects.iter().any(|registered| registered == redirect) {
            return Err(INVALID);
        }
        let id = secret();
        inner.pending.insert(
            id.clone(),
            Pending {
                client_name: name.clone(),
                expires: now + PENDING_TTL,
                phase: Phase::Browser,
                intent: Intent {
                    client: client.into(),
                    redirect: redirect.into(),
                    challenge: challenge.into(),
                    state: fields.get("state").cloned(),
                    resource,
                    issuer: issuer.into(),
                    max_scope,
                },
            },
        );
        Ok(AuthPage {
            id,
            client_name: name,
            redirect: redirect.into(),
            max_scope,
        })
    }

    pub(crate) fn submit_consent(
        &self,
        id: &str,
        scope: Option<Scope>,
        resource: &str,
        now: SystemTime,
    ) -> AuthResult<()> {
        let mut inner = self.lock();
        inner.prune(now_s(now));
        let pending = inner
            .pending
            .get_mut(id)
            .filter(|p| p.intent.resource == resource)
            .ok_or(INVALID)?;
        if !matches!(pending.phase, Phase::Browser) {
            return Err(INVALID);
        }
        if scope.is_some_and(|scope| scope > pending.intent.max_scope) {
            return Err("invalid_scope");
        }
        pending.phase = scope.map_or(Phase::Denied, Phase::Desktop);
        Ok(())
    }

    pub(crate) fn handoff(&self, id: &str, resource: &str, now: SystemTime) -> AuthResult<Handoff> {
        let mut inner = self.lock();
        let now = now_s(now);
        inner.prune(now);
        let pending = inner
            .pending
            .get(id)
            .filter(|p| p.intent.resource == resource)
            .ok_or(INVALID)?;
        match pending.phase {
            Phase::Browser => Err(INVALID),
            Phase::Desktop(_) => Ok(Handoff::Waiting {
                client_name: pending.client_name.clone(),
            }),
            phase => {
                let pending = inner.pending.remove(id).ok_or(INVALID)?;
                let mut redirect = Url::parse(&pending.intent.redirect).map_err(|_| INVALID)?;
                redirect
                    .query_pairs_mut()
                    .append_pair("iss", &pending.intent.issuer);
                if let Some(state) = &pending.intent.state {
                    redirect.query_pairs_mut().append_pair("state", state);
                }
                if let Phase::Allowed(scope) = phase {
                    let raw = secret();
                    redirect.query_pairs_mut().append_pair("code", &raw);
                    inner.codes.insert(
                        hash(&raw),
                        Code {
                            intent: pending.intent,
                            client_name: pending.client_name,
                            scope,
                            expires: now + CODE_TTL,
                        },
                    );
                } else {
                    redirect
                        .query_pairs_mut()
                        .append_pair("error", "access_denied");
                }
                Ok(Handoff::Redirect(redirect.into()))
            }
        }
    }

    pub(crate) fn token(
        &self,
        fields: &Fields,
        resource: &str,
        now: SystemTime,
    ) -> AuthResult<Tokens> {
        check_resource(fields, resource)?;
        let mut inner = self.lock();
        let now = now_s(now);
        inner.prune(now);
        let client = field(fields, "client_id")?;
        match field(fields, "grant_type")? {
            "authorization_code" => {
                let digest = hash(field(fields, "code")?);
                let code = inner.codes.get(&digest).ok_or(INVALID_GRANT)?;
                let verifier = field(fields, "code_verifier")?;
                if code.intent.client != client
                    || code.intent.resource != resource
                    || code.intent.redirect != field(fields, "redirect_uri")?
                    || !(43..=128).contains(&verifier.len())
                    || !verifier
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
                    || hash(verifier) != code.intent.challenge
                {
                    return Err(INVALID_GRANT);
                }
                let code = inner.codes.remove(&digest).ok_or(INVALID_GRANT)?;
                let tokens = token_pair(code.scope, ACCESS_TTL);
                inner.db()?.execute(
                    "INSERT INTO grants (id, client, name, scope, resource, created, expires, access, access_expires, refresh)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![uuid::Uuid::new_v4().to_string(), client, code.client_name, tokens.scope, resource,
                        now, now + SIGN_IN_TTL, hash(&tokens.access_token), now + ACCESS_TTL, hash(&tokens.refresh_token)],
                ).map_err(db_error)?;
                Ok(tokens)
            }
            "refresh_token" => {
                let digest = hash(field(fields, "refresh_token")?);
                let tx = inner.db()?.transaction().map_err(db_error)?;
                let (id, scope, expires): (String, String, u64) = tx.query_row(
                    "SELECT id, scope, expires FROM grants WHERE refresh = ?1 AND client = ?2 AND resource = ?3 AND expires > ?4",
                    params![digest, client, resource, now], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                ).optional().map_err(db_error)?.ok_or(INVALID_GRANT)?;
                let current = Scope::parse(&scope).ok_or(STORAGE)?;
                let scope = match fields.get("scope") {
                    Some(scope) => Scope::parse(scope)
                        .filter(|scope| *scope <= current)
                        .ok_or("invalid_scope")?,
                    None => current,
                };
                let tokens = token_pair(scope, (expires - now).min(ACCESS_TTL));
                tx.execute("UPDATE grants SET access = ?1, access_expires = ?2, refresh = ?3, scope = ?4 WHERE id = ?5",
                    params![hash(&tokens.access_token), now + tokens.expires_in, hash(&tokens.refresh_token), tokens.scope, id],
                ).map_err(db_error)?;
                tx.commit().map_err(db_error)?;
                Ok(tokens)
            }
            _ => Err("unsupported_grant_type"),
        }
    }

    pub(crate) fn revoke_token(&self, fields: &Fields, resource: &str) -> AuthResult<()> {
        let token = hash(field(fields, "token")?);
        let client = field(fields, "client_id")?;
        self.lock().db()?.execute(
            "DELETE FROM grants WHERE client = ?1 AND resource = ?2 AND (access = ?3 OR refresh = ?3)",
            params![client, resource, token],
        ).map_err(db_error)?;
        Ok(())
    }
}

impl Inner {
    fn prune(&mut self, now: u64) {
        self.pending.retain(|_, p| p.expires > now);
        self.codes.retain(|_, code| code.expires > now);
    }

    fn db(&mut self) -> AuthResult<&mut Connection> {
        if self.db.is_none() {
            let db = if let Some(path) = &self.path {
                let parent = path.parent().ok_or(STORAGE)?;
                std::fs::create_dir_all(parent).map_err(|_| STORAGE)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    match std::fs::OpenOptions::new()
                        .mode(0o600)
                        .write(true)
                        .create_new(true)
                        .open(path)
                    {
                        Ok(_) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
                        Err(_) => return Err(STORAGE),
                    }
                }
                let conn = Connection::open(path).map_err(db_error)?;
                conn.execute_batch("PRAGMA busy_timeout = 5000; PRAGMA journal_mode = WAL;")
                    .map_err(db_error)?;
                conn
            } else {
                let conn = Connection::open_in_memory().map_err(db_error)?;
                conn.busy_timeout(std::time::Duration::from_millis(5000))
                    .map_err(db_error)?;
                conn
            };
            db.execute_batch(
                "CREATE TABLE IF NOT EXISTS clients (
                   id TEXT PRIMARY KEY, name TEXT NOT NULL, redirects TEXT NOT NULL, issuer TEXT NOT NULL
                 );
                 CREATE TABLE IF NOT EXISTS grants (
                   id TEXT PRIMARY KEY, client TEXT, name TEXT NOT NULL, scope TEXT NOT NULL,
                   resource TEXT, created INTEGER NOT NULL, expires INTEGER NOT NULL, last_used INTEGER,
                   access TEXT NOT NULL UNIQUE, access_expires INTEGER NOT NULL, refresh TEXT UNIQUE
                 );"
            ).map_err(db_error)?;
            self.db = Some(db);
        }
        self.db.as_mut().ok_or(STORAGE)
    }
}

pub(crate) fn field<'a>(fields: &'a Fields, name: &str) -> AuthResult<&'a str> {
    fields
        .get(name)
        .map(String::as_str)
        .filter(|v| !v.is_empty())
        .ok_or(INVALID)
}

fn check_resource(fields: &Fields, resource: &str) -> AuthResult<()> {
    if fields.get("resource").is_some_and(|v| v != resource) {
        return Err("invalid_target");
    }
    Ok(())
}

fn token_pair(scope: Scope, expires_in: u64) -> Tokens {
    Tokens {
        access_token: format!("hym_{}", secret()),
        refresh_token: format!("hyr_{}", secret()),
        token_type: "Bearer",
        expires_in,
        scope: scope.as_str(),
    }
}

fn secret() -> String {
    let mut bytes = [0; 32];
    crate::pairing::read_entropy(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn hash(value: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(value.as_bytes()))
}

fn valid_name(name: &str) -> AuthResult<()> {
    if name.trim().is_empty() || name.chars().count() > 80 || name.chars().any(char::is_control) {
        return Err("invalid_client_metadata");
    }
    Ok(())
}

fn valid_redirect(text: &str) -> bool {
    if text.len() > 2048
        || text
            .bytes()
            .any(|byte| byte.is_ascii_control() || byte.is_ascii_whitespace())
    {
        return false;
    }
    let Ok(url) = Url::parse(text) else {
        return false;
    };
    url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && !url
            .query_pairs()
            .any(|(k, _)| matches!(k.as_ref(), "state" | "code" | "error" | "iss"))
        && (url.scheme() == "https" || (url.scheme() == "http" && loopback(&url)))
}

pub(crate) fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(Host::Domain("localhost")) => true,
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

fn now_s(now: SystemTime) -> u64 {
    now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

fn db_error(error: rusqlite::Error) -> &'static str {
    hisyocode_core::dlog::kv(
        "mcp.storage",
        &[(
            "error",
            &error
                .sqlite_error_code()
                .map_or_else(|| "query".into(), |code| format!("{code:?}")),
        )],
    );
    STORAGE
}
