//! OAuth public-client flow for HTTP MCP servers.

use std::{io::Read, net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, ToSocketAddrs}, time::Duration};

use reqwest::blocking::{Client, RequestBuilder};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;
use url::{Host, Url};

use super::unix_now;
use crate::{oauth, ui_prefs::UiLanguage};

pub const CALLBACK: &str = "http://127.0.0.1:4785/callback";
pub(super) const CANCELED: &str = "MCP のログインを取り消しました";
pub(super) const REFRESH_ERROR: &str = "MCP の認証を更新できませんでした。もう一度ログインしてください";
pub(super) const CLIENT_REQUIRED: &str = "MCP のクライアント ID を設定してください";
pub(super) const DISCOVERY: &str = "MCP の OAuth 設定を見つけられませんでした";
pub(super) const LOGIN_ERROR: &str = "MCP にログインできませんでした";
pub(super) const CALLBACK_ERROR: &str = "MCP のログイン応答を確認できませんでした";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Token {
    pub access_token: String,
    refresh_token: Option<String>,
    expires_at: Option<u64>,
    resource: String,
    endpoint: String,
    client_id: String,
}

impl Token {
    pub(super) fn for_resource(&self, resource: &str) -> bool {
        super::same_url(&self.resource, resource)
    }

    pub fn expired(&self) -> bool {
        self.expires_at.is_some_and(|expiry| expiry <= unix_now())
    }
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    token_type: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
}

#[derive(Default, Deserialize)]
struct ProtectedResource {
    resource: String,
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Deserialize)]
struct Metadata {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    #[serde(default)]
    code_challenge_methods_supported: Vec<String>,
}

pub(super) fn resource_url(raw: &str) -> Result<Url, &'static str> {
    let url = Url::parse(raw).map_err(|_| DISCOVERY)?;
    if matches!(url.scheme(), "http" | "https") && url.host().is_some()
        && url.username().is_empty() && url.password().is_none() && url.fragment().is_none()
    {
        Ok(url)
    } else {
        Err(DISCOVERY)
    }
}

pub(super) fn endpoint(raw: &str) -> Result<Url, &'static str> {
    let url = resource_url(raw)?;
    if url.scheme() == "https" || (explicit_local(&url) && raw_loopback_host(raw)) {
        Ok(url)
    } else {
        Err(DISCOVERY)
    }
}

fn raw_loopback_host(raw: &str) -> bool {
    let Some((_, authority)) = raw.trim().split_once("://") else { return false };
    let host = authority.split(['/', '?', '#']).next().unwrap_or_default();
    if let Some(tail) = host.strip_prefix("[::1]") {
        return tail.is_empty() || tail.starts_with(':');
    }
    let host = host.split(':').next().unwrap_or_default();
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1"
}

fn explicit_local(url: &Url) -> bool {
    match url.host() {
        Some(Host::Ipv4(ip)) => ip == Ipv4Addr::LOCALHOST,
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        Some(Host::Domain(host)) => host == "localhost",
        None => false,
    }
}

fn public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !ip.is_private() && !ip.is_loopback() && !ip.is_link_local()
                && !ip.is_documentation() && a != 0 && a < 224
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 192 && b == 0 && c == 0)
                && !(a == 198 && matches!(b, 18 | 19))
        }
        IpAddr::V6(ip) => {
            let [a, b, ..] = ip.segments();
            // Exclude special-purpose, translation and tunneling ranges.
            (0x2000..0x4000).contains(&a)
                && !(a == 0x2001 && (b < 0x0200 || b == 0x0db8))
                && a != 0x2002 && a != 0x3fff
        }
    }
}

fn addresses(resource: &Url, url: &Url, explicit_authorize: Option<&Url>) -> Result<Vec<SocketAddr>, &'static str> {
    let local = explicit_local(resource) && explicit_local(url);
    if !local && url.scheme() != "https" {
        return Err(DISCOVERY);
    }
    let trusted_https = url.scheme() == "https"
        && (url.host() == resource.host() || explicit_authorize.is_some_and(|authorize| url.host() == authorize.host()));
    let port = url.port_or_known_default().ok_or(DISCOVERY)?;
    let addresses = match url.host().ok_or(DISCOVERY)? {
        Host::Ipv4(ip) => vec![SocketAddr::new(ip.into(), port)],
        Host::Ipv6(ip) => vec![SocketAddr::new(ip.into(), port)],
        Host::Domain(host) => (host, port).to_socket_addrs().map_err(|_| DISCOVERY)?.collect(),
    };
    if addresses.is_empty() || addresses.iter().any(|addr| {
        if local { !addr.ip().is_loopback() } else { !trusted_https && !public_ip(addr.ip()) }
    }) {
        return Err(DISCOVERY);
    }
    Ok(addresses)
}

fn client(resource: &Url, url: &Url, explicit_authorize: Option<&Url>) -> Result<Client, &'static str> {
    let addresses = addresses(resource, url, explicit_authorize)?;
    // Pin the checked DNS results and disable proxies and redirects.
    let mut builder = Client::builder().timeout(Duration::from_secs(10))
        .no_proxy().redirect(reqwest::redirect::Policy::none());
    if let Some(Host::Domain(host)) = url.host() {
        builder = builder.resolve_to_addrs(host, &addresses);
    }
    builder.build().map_err(|_| LOGIN_ERROR)
}

fn request<T: DeserializeOwned>(request: RequestBuilder, operation: &str) -> Option<T> {
    let _timer = crate::dlog::slow("mcp.oauth.http");
    let response = match request.send() {
        Ok(response) => response,
        Err(error) => {
            let reason = if error.is_timeout() { "timeout" } else { "transport" };
            crate::dlog::kv("mcp.oauth.http", &[("operation", operation), ("result", reason)]);
            return None;
        }
    };
    let status = response.status();
    crate::dlog::kv("mcp.oauth.http", &[("operation", operation), ("status", &status.to_string())]);
    if !status.is_success() {
        return None;
    }
    let mut bytes = Vec::new();
    response.take(256 * 1024 + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() > 256 * 1024 {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn well_known(url: &Url, name: &str, path: bool) -> Url {
    let suffix = if path { url.path().trim_end_matches('/') } else { "" };
    let mut result = url.clone();
    result.set_path(&format!("/.well-known/{name}{suffix}"));
    result.set_query(None);
    result
}

#[derive(Default)]
struct Challenge {
    metadata: Option<Url>,
    scope: Option<String>,
}

fn bearer_challenge(value: &str) -> Option<Challenge> {
    // Commas inside quoted auth-param values do not start another parameter.
    static PARTS: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"(?:[^,"\s]|[ \t]|"(?:[^"\\]|\\.)*")+"#).unwrap()
    });
    let mut bearer = false;
    let mut result = None;
    for part in PARTS.find_iter(value).map(|part| part.as_str().trim()) {
        let first = part.split(|c: char| c == '=' || c.is_ascii_whitespace()).next()?;
        let rest = part[first.len()..].trim_start();
        let parameter = if rest.starts_with('=') {
            part
        } else {
            bearer = first.eq_ignore_ascii_case("bearer");
            if bearer {
                result.get_or_insert_with(Challenge::default);
            }
            rest
        };
        if !bearer { continue }
        let Some((key, raw)) = parameter.split_once('=') else { continue };
        let raw = raw.trim();
        let value = if let Some(quoted) = raw.strip_prefix('"').and_then(|s| s.strip_suffix('"')) {
            let mut chars = quoted.chars();
            let mut value = String::new();
            while let Some(c) = chars.next() {
                value.push(if c == '\\' { chars.next()? } else { c });
            }
            value
        } else {
            raw.to_owned()
        };
        let result = result.as_mut()?;
        if key.trim().eq_ignore_ascii_case("resource_metadata") {
            result.metadata = endpoint(&value).ok();
        } else if key.trim().eq_ignore_ascii_case("scope") {
            result.scope = Some(value);
        }
    }
    result
}

fn protected_resource(resource: &Url, origin: &Url) -> (Option<ProtectedResource>, Option<String>) {
    let challenge = client(resource, resource, None).ok().and_then(|http| {
        let response = http.get(resource.clone()).header("Accept", "application/json, text/event-stream").send().ok()?;
        if response.status() != reqwest::StatusCode::UNAUTHORIZED { return None }
        response.headers().get_all(reqwest::header::WWW_AUTHENTICATE).iter()
            .filter_map(|header| bearer_challenge(header.to_str().ok()?))
            .reduce(|a, b| Challenge { metadata: a.metadata.or(b.metadata), scope: a.scope.or(b.scope) })
    }).unwrap_or_default();
    let specific = well_known(resource, "oauth-protected-resource", true);
    let base = well_known(resource, "oauth-protected-resource", false);
    let mut candidates = Vec::new();
    if let Some(advertised) = challenge.metadata {
        candidates.push(advertised);
    }
    for url in [specific, base.clone()] {
        if !candidates.contains(&url) {
            candidates.push(url);
        }
    }
    let metadata = candidates.into_iter().find_map(|url| {
        let http = client(resource, &url, None).ok()?;
        let at_root = url == base;
        let metadata: ProtectedResource = request(http.get(url), "resource_metadata")?;
        let id = endpoint(&metadata.resource).ok()?;
        ((&id == resource || (at_root && &id == origin))
            && !metadata.authorization_servers.is_empty()).then_some(metadata)
    });
    (metadata, challenge.scope)
}

fn discover(resource: &Url) -> Result<(Metadata, String), &'static str> {
    let mut origin = resource.clone();
    origin.set_path("/");
    origin.set_query(None);
    let (protected, challenge_scope) = protected_resource(resource, &origin);
    let (issuers, scopes) = match protected {
        Some(metadata) => (metadata.authorization_servers, metadata.scopes_supported),
        None => (vec![origin.to_string()], Vec::new()),
    };
    for raw in issuers {
        let Ok(issuer) = endpoint(&raw) else { continue };
        if issuer.query().is_some() { continue }
        let mut oidc = issuer.clone();
        oidc.set_path(&format!("{}/.well-known/openid-configuration", issuer.path().trim_end_matches('/')));
        let mut tried = Vec::new();
        for url in [well_known(&issuer, "oauth-authorization-server", true),
            well_known(&issuer, "openid-configuration", true), oidc]
        {
            if tried.contains(&url) { continue }
            tried.push(url.clone());
            let Ok(http) = client(resource, &url, None) else { continue };
            let Some(metadata) = request::<Metadata>(http.get(url), "authorization_metadata") else { continue };
            let reachable = |raw| endpoint(raw).and_then(|url| addresses(resource, &url, None)).is_ok();
            if endpoint(&metadata.issuer).ok().as_ref() == Some(&issuer)
                && metadata.code_challenge_methods_supported.iter().any(|method| method == "S256")
                && reachable(&metadata.authorization_endpoint)
                && reachable(&metadata.token_endpoint)
            {
                return Ok((metadata, challenge_scope.unwrap_or_else(|| scopes.join(" "))));
            }
        }
    }
    Err(DISCOVERY)
}

#[derive(Deserialize)]
struct RegisteredClient {
    client_id: String,
    token_endpoint_auth_method: Option<String>,
}

fn register(resource: &Url, url: &str, redirect: &str) -> Result<String, &'static str> {
    let body = json!({
        "client_name": "hisyocode",
        "redirect_uris": [redirect],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let url = endpoint(url)?;
    let registered: RegisteredClient = request(
        client(resource, &url, None)?.post(url).header("Content-Type", "application/json").body(body.to_string()),
        "register",
    ).ok_or(CLIENT_REQUIRED)?;
    if registered.client_id.is_empty()
        || registered.token_endpoint_auth_method.is_some_and(|method| method != "none")
    {
        return Err(CLIENT_REQUIRED);
    }
    Ok(registered.client_id)
}

fn exchange(
    token: &mut Token, explicit_authorize: Option<&Url>, fields: &[(&str, &str)], error: &'static str,
) -> Result<(), &'static str> {
    let body: String = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .append_pair("client_id", &token.client_id)
        .append_pair("resource", &token.resource)
        .finish();
    let resource = endpoint(&token.resource).map_err(|_| error)?;
    let url = endpoint(&token.endpoint).map_err(|_| error)?;
    let response: TokenResponse = request(
        client(&resource, &url, explicit_authorize).map_err(|_| error)?.post(url)
            .header("Content-Type", "application/x-www-form-urlencoded").body(body),
        "token",
    ).ok_or(error)?;
    if !response.token_type.eq_ignore_ascii_case("bearer") || response.access_token.is_empty()
        || reqwest::header::HeaderValue::from_str(&response.access_token).is_err()
    {
        return Err(error);
    }
    token.access_token = response.access_token;
    token.expires_at = response.expires_in.map(|seconds| unix_now().saturating_add(seconds));
    if let Some(refresh_token) = response.refresh_token {
        token.refresh_token = Some(refresh_token);
    }
    Ok(())
}

pub(super) fn login(
    url: &str, settings: &super::OAuthSettings, open_browser: impl FnOnce(&str) -> bool, language: UiLanguage,
    activate: impl FnOnce() -> Result<(), &'static str>,
) -> Result<Token, &'static str> {
    let _timer = crate::dlog::slow("mcp.oauth.login");
    let resource = endpoint(url)?;
    let (authorize, token_endpoint, registration, scopes) =
        match (settings.authorization_endpoint.is_empty(), settings.token_endpoint.is_empty()) {
            (true, true) => {
                let (metadata, scopes) = discover(&resource)?;
                (metadata.authorization_endpoint, metadata.token_endpoint, metadata.registration_endpoint, scopes)
            }
            (false, false) => (settings.authorization_endpoint.clone(), settings.token_endpoint.clone(), None, String::new()),
            _ => return Err(DISCOVERY),
        };
    let user_client = !settings.client_id.is_empty();
    let (listener, redirect) = if user_client {
        (TcpListener::bind(("127.0.0.1", 4785)).map_err(|_| CALLBACK_ERROR)?, CALLBACK.to_owned())
    } else {
        if registration.is_none() {
            return Err(CLIENT_REQUIRED);
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).map_err(|_| CALLBACK_ERROR)?;
        let redirect = format!("http://127.0.0.1:{}/callback", listener.local_addr().map_err(|_| CALLBACK_ERROR)?.port());
        (listener, redirect)
    };
    activate()?;
    let client_id = match registration {
        Some(url) if !user_client => register(&resource, &url, &redirect)?,
        _ => settings.client_id.clone(),
    };
    let (verifier, challenge) = oauth::pkce();
    let state = oauth::random_state();
    let mut authorize = endpoint(&authorize)?;
    let explicit_authorize = explicit_authorization(settings)?;
    addresses(&resource, &authorize, explicit_authorize.as_ref())?;
    addresses(&resource, &endpoint(&token_endpoint)?, explicit_authorize.as_ref())?;
    let scope = if settings.scope.is_empty() { scopes } else { settings.scope.clone() };
    authorize.query_pairs_mut().extend_pairs([
        ("response_type", "code"), ("client_id", &client_id), ("redirect_uri", &redirect),
        ("state", &state), ("code_challenge", &challenge), ("code_challenge_method", "S256"),
        ("resource", resource.as_str()),
    ]);
    if !scope.is_empty() {
        authorize.query_pairs_mut().append_pair("scope", &scope);
    }
    if !open_browser(authorize.as_str()) {
        return Err(LOGIN_ERROR);
    }
    let code = oauth::listen_mcp_code(listener, Duration::from_secs(180), &state, language)
        .map_err(|_| CALLBACK_ERROR)?;
    let mut token = Token {
        access_token: String::new(), refresh_token: None, expires_at: None,
        resource: resource.into(), endpoint: token_endpoint, client_id,
    };
    exchange(&mut token, explicit_authorize.as_ref(), &[
        ("grant_type", "authorization_code"), ("code", &code),
        ("redirect_uri", &redirect), ("code_verifier", &verifier),
    ], LOGIN_ERROR)?;
    Ok(token)
}

fn explicit_authorization(settings: &super::OAuthSettings) -> Result<Option<Url>, &'static str> {
    if settings.authorization_endpoint.is_empty() {
        Ok(None)
    } else {
        endpoint(&settings.authorization_endpoint).map(Some)
    }
}

pub(super) fn refresh(current: &Token, settings: &super::OAuthSettings) -> Result<Token, &'static str> {
    let explicit_authorize = explicit_authorization(settings).map_err(|_| REFRESH_ERROR)?;
    let mut token = current.clone();
    let refresh_token = current.refresh_token.as_deref().ok_or(REFRESH_ERROR)?;
    exchange(&mut token, explicit_authorize.as_ref(), &[("grant_type", "refresh_token"), ("refresh_token", refresh_token)], REFRESH_ERROR)?;
    Ok(token)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
    use sha2::{Digest, Sha256};
    use std::{
        collections::BTreeMap,
        fs,
        io::{BufRead, BufReader, Write},
        net::TcpStream,
        sync::{Arc, Mutex},
    };

    use crate::agent::location::Location;
    use crate::mcp_selection::{Provider, managed};

    fn payload(reader: &mut BufReader<&mut TcpStream>) -> String {
        let mut length = 0;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim();
            if line.is_empty() { break }
            if let Some((name, value)) = line.split_once(':') {
                if name.eq_ignore_ascii_case("content-length") {
                    length = value.trim().parse().unwrap();
                }
            }
        }
        let mut bytes = vec![0; length];
        reader.read_exact(&mut bytes).unwrap();
        String::from_utf8(bytes).unwrap()
    }

    fn fixture(challenge: Arc<Mutex<String>>, success: bool) -> (String, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let base = origin.clone();
        let server = std::thread::spawn(move || {
            for _ in 0..if success { 9 } else { 4 } {
                let (mut stream, _) = listener.accept().unwrap();
                stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let body = payload(&mut reader);
                let path = line.split_whitespace().nth(1).unwrap();
                let (status, headers, response) = match path {
                    "/mcp" => ("401 Unauthorized",
                        if success {
                            format!("WWW-Authenticate: Basic realm=\"legacy\", Bearer realm=\"mcp, remote\", resource_metadata=\"{base}/.well-known/oauth-protected-resource/mcp\", scope=\"tools:read\"\r\n")
                        } else { String::new() }, json!({})),
                    "/.well-known/oauth-protected-resource/mcp" if success =>
                        ("404 Not Found", String::new(), json!({})),
                    "/.well-known/oauth-protected-resource" if success => ("200 OK", String::new(), json!({
                        "resource": base,
                        "authorization_servers": [format!("{base}/issuer")],
                        "scopes_supported": ["tools:read", "tools:write"],
                    })),
                    "/.well-known/oauth-protected-resource/mcp" => ("200 OK", String::new(), json!({
                        "resource": format!("{base}/mcp"),
                        "authorization_servers": [format!("{base}/issuer")],
                        "scopes_supported": ["tools:read"],
                    })),
                    "/.well-known/oauth-authorization-server/issuer" | "/.well-known/openid-configuration/issuer" if success =>
                        ("404 Not Found", String::new(), json!({})),
                    "/.well-known/oauth-authorization-server/issuer" | "/issuer/.well-known/openid-configuration" => ("200 OK", String::new(), json!({
                        "issuer": format!("{base}/issuer"),
                        "authorization_endpoint": format!("{base}/authorize"),
                        "token_endpoint": format!("{base}/token"),
                        "registration_endpoint": format!("{base}/register"),
                        "code_challenge_methods_supported": ["S256"],
                    })),
                    "/register" => {
                        let body: serde_json::Value = serde_json::from_str(&body).unwrap();
                        assert_eq!(body["token_endpoint_auth_method"], "none");
                        assert!(body["redirect_uris"][0].as_str().unwrap().starts_with("http://127.0.0.1:"));
                        ("201 Created", String::new(), json!({"client_id": "fixture-public"}))
                    }
                    "/token" => {
                        let form: BTreeMap<_, _> = url::form_urlencoded::parse(body.as_bytes()).into_owned().collect();
                        assert_eq!(form["client_id"], "fixture-public");
                        assert_eq!(form["resource"], format!("{base}/mcp"));
                        if form["grant_type"] == "authorization_code" {
                            assert_eq!(form["code"], "verified+code");
                            assert!(form["redirect_uri"].ends_with("/callback"));
                            assert_eq!(
                                URL_SAFE_NO_PAD.encode(Sha256::digest(form["code_verifier"].as_bytes())),
                                *challenge.lock().unwrap()
                            );
                            ("200 OK", String::new(), json!({
                                "access_token": "sensitive-original", "token_type": "Bearer",
                                "refresh_token": "sensitive-refresh", "expires_in": 180,
                            }))
                        } else {
                            assert_eq!(form["grant_type"], "refresh_token");
                            assert!(form["refresh_token"] == "sensitive-refresh");
                            ("200 OK", String::new(), json!({
                                "access_token": "sensitive-renewed", "token_type": "bearer",
                                "refresh_token": "sensitive-rotated", "expires_in": 180,
                            }))
                        }
                    }
                    _ => panic!("unexpected fixture endpoint"),
                };
                let response = response.to_string();
                write!(stream, "HTTP/1.1 {status}\r\n{headers}Content-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
            }
        });
        (format!("{origin}/mcp"), server)
    }

    fn callback(authorize: &str, challenge: &Mutex<String>, valid: bool) -> bool {
        let url = Url::parse(authorize).unwrap();
        assert_eq!(url.path(), "/authorize");
        let form: BTreeMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(form["code_challenge_method"], "S256");
        assert_eq!(form["scope"], "tools:read");
        assert!(form["resource"].ends_with("/mcp"));
        *challenge.lock().unwrap() = form["code_challenge"].clone();
        let redirect = Url::parse(&form["redirect_uri"]).unwrap();
        let mut stream = TcpStream::connect(("127.0.0.1", redirect.port().unwrap())).unwrap();
        let state = if valid { &form["state"] } else { "wrong-state" };
        write!(stream, "GET /callback?code=verified%2Bcode&state={state} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n").unwrap();
        true
    }

    #[test]
    fn agent_mcp_oauth_discovery_pkce_refresh_and_logout() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let challenge = Arc::new(Mutex::new(String::new()));
        let (url, mock) = fixture(challenge.clone(), true);
        let server = managed::Server {
            name: "remote".into(), project: None, claude: true, codex: true,
            transport: managed::Transport::Http { url, oauth: managed::OAuthSettings::default() },
        };
        let created = managed::save(home, &Location::Native, None, server, managed::SecretEdits::default()).unwrap();
        assert_eq!(created.auth, managed::AuthState::Unauthenticated);
        let connected = managed::login(home, &created.id, |url| callback(url, &challenge, true), UiLanguage::En).unwrap();
        assert_eq!(connected.auth, managed::AuthState::Authenticated);
        for path in [".claude.json", ".codex/config.toml"] {
            let raw = fs::read_to_string(home.join(path)).unwrap();
            assert!(raw.contains("Authorization"));
            assert!(!raw.contains("sensitive-"));
        }
        assert!(fs::read_to_string(managed::store_path(home)).unwrap().contains("sensitive-original"));
        managed::update_auth(home, &created.id, |entry| {
            entry.credentials.auth.as_mut().unwrap().expires_at = Some(0);
            Ok(())
        }).unwrap();
        assert_eq!(managed::list(home, &Location::Native, None).unwrap()[0].auth, managed::AuthState::Expired);
        let snapshot = managed::read(home).unwrap().pop().unwrap();
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let refresh = || {
                barrier.wait();
                managed::refresh_snapshot(home, &snapshot).unwrap();
            };
            let a = scope.spawn(refresh);
            let b = scope.spawn(refresh);
            a.join().unwrap();
            b.join().unwrap();
        });
        let env = managed::launch_env(home, &Location::Native, home, Provider::Codex);
        assert_eq!(env.len(), 1);
        assert!(env[0].1 == "Bearer sensitive-renewed");
        mock.join().unwrap();
        let disconnected = managed::logout(home, &created.id).unwrap();
        assert_eq!(disconnected.auth, managed::AuthState::Unauthenticated);
        assert!(!fs::read_to_string(managed::store_path(home)).unwrap().contains("sensitive-"));
        assert!(!fs::read_to_string(home.join(".codex/config.toml")).unwrap().contains("Authorization"));
        assert!(managed::launch_env(home, &Location::Native, home, Provider::Codex).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn oauth_refresh_logout_and_remove_survive_linked_provider_configs() {
        use std::os::unix::fs::symlink;

        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let challenge = Arc::new(Mutex::new(String::new()));
        let (url, mock) = fixture(challenge.clone(), true);
        let server = managed::Server {
            name: "remote".into(), project: None, claude: true, codex: true,
            transport: managed::Transport::Http { url, oauth: managed::OAuthSettings::default() },
        };
        let secrets = managed::SecretEdits {
            set: BTreeMap::from([("X-Api-Key".into(), "header-secret".into())]),
            ..Default::default()
        };
        let created = managed::save(home, &Location::Native, None, server, secrets).unwrap();
        managed::login(home, &created.id, |url| callback(url, &challenge, true), UiLanguage::En).unwrap();

        let linked: Vec<_> = [(".claude.json", "shared-claude.json"), (".codex/config.toml", "shared-codex.toml")]
            .into_iter().map(|(original, shared)| {
                let original = home.join(original);
                let shared = home.join(shared);
                let bytes = fs::read(&original).unwrap();
                fs::rename(&original, &shared).unwrap();
                symlink(&shared, &original).unwrap();
                (original, shared, bytes)
            }).collect();

        managed::refresh(home, &created.id).unwrap();
        mock.join().unwrap();
        let stored = fs::read_to_string(managed::store_path(home)).unwrap();
        assert!(stored.contains("sensitive-rotated"));
        assert!(!stored.contains("sensitive-refresh"));
        assert!(managed::launch_env(home, &Location::Native, home, Provider::Codex).iter()
            .any(|(_, value)| value == "Bearer sensitive-renewed"));

        assert_eq!(managed::logout(home, &created.id).unwrap().auth, managed::AuthState::Unauthenticated);
        let stored = fs::read_to_string(managed::store_path(home)).unwrap();
        assert!(!stored.contains("sensitive-"));
        assert!(stored.contains("header-secret"));
        managed::remove(home, &created.id).unwrap();
        assert!(managed::list(home, &Location::Native, None).unwrap().is_empty());
        assert_eq!(fs::read_to_string(managed::store_path(home)).unwrap(), "{}");
        for (original, shared, bytes) in linked {
            assert_eq!(fs::read_link(original).unwrap(), shared);
            assert_eq!(fs::read(shared).unwrap(), bytes);
        }
    }

    #[test]
    fn agent_mcp_oauth_rejects_mismatched_state_without_exchanging_code() {
        let challenge = Arc::new(Mutex::new(String::new()));
        let (url, mock) = fixture(challenge.clone(), false);
        assert_eq!(
            login(&url, &super::super::OAuthSettings::default(), |url| callback(url, &challenge, false), UiLanguage::En, || Ok(())).err(),
            Some(CALLBACK_ERROR)
        );
        mock.join().unwrap();
    }

    #[test]
    fn https_allows_private_mcp_and_explicit_authorization_hosts() {
        for host in ["100.64.0.1", "10.2.3.4", "[fd00::30]"] {
            let resource = endpoint(&format!("https://{host}/mcp")).unwrap();
            let metadata = endpoint(&format!("https://{host}:8443/.well-known/oauth-protected-resource")).unwrap();
            assert!(client(&resource, &resource, None).is_ok());
            assert!(client(&resource, &metadata, None).is_ok());
        }
        let public = endpoint("https://8.8.8.8/mcp").unwrap();
        let authorize = endpoint("https://10.2.3.4/authorize").unwrap();
        let token = endpoint("https://10.2.3.4/token").unwrap();
        let other = endpoint("https://10.2.3.5/token").unwrap();
        assert!(client(&public, &token, Some(&authorize)).is_ok());
        assert!(client(&public, &other, Some(&authorize)).is_err());
    }

    #[test]
    fn public_discovery_rejects_non_public_dns_and_address_families() {
        let public = endpoint("https://8.8.8.8/mcp").unwrap();
        for raw in [
            "http://127.0.0.1:9/meta", "https://localhost:9/meta", "https://127.0.0.1:9/meta",
            "https://10.2.3.4/meta", "https://169.254.169.254/meta", "https://100.64.0.1/meta",
            "https://[::1]/meta", "https://[fd00::30]/meta", "https://[fe80::1]/meta",
            "https://[::ffff:127.0.0.1]/meta", "https://[64:ff9b::7f00:1]/meta",
        ] {
            let url = endpoint(raw).unwrap();
            assert!(client(&public, &url, None).is_err(), "{raw}");
        }
        assert!(addresses(&public, &endpoint("https://8.8.8.8/meta").unwrap(), None).is_ok());
        let local = endpoint("http://localhost:9/mcp").unwrap();
        assert!(addresses(&local, &endpoint("http://127.0.0.1:9/meta").unwrap(), None).is_ok());
        assert!(addresses(&local, &endpoint("https://10.0.0.4/meta").unwrap(), None).is_err());
    }

    #[test]
    fn discovery_http_client_does_not_follow_redirects() {
        let from = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let to = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        to.set_nonblocking(true).unwrap();
        let target = to.local_addr().unwrap();
        let origin = endpoint(&format!("http://{}", from.local_addr().unwrap())).unwrap();
        let thread = std::thread::spawn(move || {
            let (mut stream, _) = from.accept().unwrap();
            let _ = payload(&mut BufReader::new(&mut stream));
            write!(stream, "HTTP/1.1 302 Found\r\nLocation: http://{target}/metadata\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let response = client(&origin, &origin, None).unwrap().get(origin).send().unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::FOUND);
        assert_eq!(to.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        thread.join().unwrap();
    }

    #[test]
    fn bearer_challenge_scope_ignores_other_auth_schemes_and_quoted_commas() {
        let challenge = bearer_challenge(
            r#"Basic realm="local", Scope="basic", Bearer realm="a,b", scope="read write", resource_metadata="https://mcp.example/metadata?x=a,b""#,
        ).unwrap();
        assert_eq!(challenge.scope.as_deref(), Some("read write"));
        assert_eq!(challenge.metadata.unwrap().query(), Some("x=a,b"));
        assert!(bearer_challenge(r#"Basic realm="bearer", scope="wrong""#).is_none());
    }

    #[test]
    fn fixed_callback_bind_failure_does_not_replace_running_attempt() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let server = managed::Server {
            name: "fixed".into(), project: None, claude: false, codex: true,
            transport: managed::Transport::Http {
                url: "http://127.0.0.1:9/mcp".into(),
                oauth: managed::OAuthSettings {
                    client_id: "fixture-public".into(),
                    authorization_endpoint: "http://127.0.0.1:9/authorize".into(),
                    token_endpoint: "http://127.0.0.1:9/token".into(),
                    ..Default::default()
                },
            },
        };
        let created = managed::save(home, &Location::Native, None, server, managed::SecretEdits::default()).unwrap();
        let (active, started) = std::sync::mpsc::channel();
        let (release, finish) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let id = &created.id;
            let first = scope.spawn(move || managed::login(home, id, |_| {
                active.send(()).unwrap();
                finish.recv_timeout(Duration::from_secs(10)).unwrap();
                false
            }, UiLanguage::En));
            started.recv_timeout(Duration::from_secs(10)).unwrap();
            let attempt = || managed::read(home).unwrap().pop().unwrap().credentials.auth_attempt;
            let before = attempt();
            let second = managed::login(home, id, |_| panic!("second browser must not open"), UiLanguage::En);
            let after = attempt();
            release.send(()).unwrap();
            assert_eq!(second.err(), Some(CALLBACK_ERROR));
            assert!(before.is_some());
            assert_eq!(before, after);
            assert_eq!(first.join().unwrap().err(), Some(LOGIN_ERROR));
        });
    }

}
