//! Streamable HTTP と OAuth の公開ルート。デスクトップ側の承認 API はここから呼ばない。

use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::SystemTime;

use hisyocode_core::agent::Supervisor;
use serde_json::{json, Value};
use url::Url;

use crate::{
    http::{self, HttpRequest},
    mcp,
    mcp::mcp_auth::{self, AuthPage, AuthResult, Authorization, Fields, Handoff, Registration, Scope},
};

const RESOURCE_META: &str = "/.well-known/oauth-protected-resource/mcp";
const SERVER_META: &str = "/.well-known/oauth-authorization-server";

pub(crate) fn handles(path: &str) -> bool {
    matches!(
        path,
        "/mcp"
            | RESOURCE_META
            | "/.well-known/oauth-protected-resource"
            | SERVER_META
            | "/oauth/register"
            | "/oauth/authorize"
            | "/oauth/consent"
            | "/oauth/continue"
            | "/oauth/token"
            | "/oauth/revoke"
    )
}

pub(crate) fn serve(
    stream: &mut TcpStream,
    request: &HttpRequest,
    peer: IpAddr,
    auth: &Authorization,
    supervisor: Option<&Supervisor>,
    remotes: Option<&mcp::RemoteCall>,
    sidebar: Option<&crate::phone::phone_sidebar::PhoneSidebar>,
    clock: impl Fn() -> SystemTime,
    running: impl Fn() -> bool,
) {
    let https = auth.https_origin();
    let response = match stream
        .local_addr()
        .ok()
        .and_then(|addr| origin(request, addr, peer, https.as_deref()))
    {
        Some(origin) => route(request, &origin, auth, supervisor, remotes, sidebar, clock, running),
        None if matches!(
            request.path.as_str(),
            "/oauth/authorize" | "/oauth/consent" | "/oauth/continue"
        ) =>
        {
            Reply {
                status: 403,
                content_type: "text/html; charset=utf-8",
                body: concat!(
                    r#"<!doctype html><html lang="ja"><meta charset="utf-8">"#,
                    "<title>接続を許可できません</title>",
                    "<p>このページからは許可できません。hisyocode から開き直してください</p></html>"
                )
                .as_bytes()
                .to_vec(),
                headers: Vec::new(),
            }
        }
        None => Reply::json(403, json!({"error":"invalid_origin"})),
    };
    response.write(stream);
}

fn origin(
    request: &HttpRequest,
    addr: SocketAddr,
    peer: IpAddr,
    https: Option<&str>,
) -> Option<String> {
    let host = request.header("host")?;
    let local = format!("http://{addr}");
    let localhost = format!("http://localhost:{}", addr.port());
    let candidate = format!("http://{host}");
    let origin = if peer.is_loopback() && addr.ip().is_loopback() {
        https.filter(|origin| {
            origin.strip_prefix("https://").is_some_and(|configured| {
                configured.eq_ignore_ascii_case(host.strip_suffix(":443").unwrap_or(host))
            })
        })
    } else {
        None
    };
    let origin = origin.or_else(|| {
        (candidate == local || (addr.ip().is_loopback() && candidate == localhost))
            .then_some(candidate.as_str())
    })?;
    if request
        .header("origin")
        .is_some_and(|header| header != origin)
    {
        return None;
    }
    Some(origin.into())
}

fn route(
    req: &HttpRequest,
    origin: &str,
    auth: &Authorization,
    supervisor: Option<&Supervisor>,
    remotes: Option<&mcp::RemoteCall>,
    sidebar: Option<&crate::phone::phone_sidebar::PhoneSidebar>,
    clock: impl Fn() -> SystemTime,
    running: impl Fn() -> bool,
) -> Reply {
    let resource = format!("{origin}/mcp");
    let tls_or_loopback =
        Url::parse(origin).is_ok_and(|url| url.scheme() == "https" || mcp_auth::loopback(&url));
    let now = clock();
    if req.path == "/mcp" {
        if req.has_query {
            return Reply::json(400, json!({"error":"invalid_request"}));
        }
        let bearer = req.header("authorization").and_then(|value| {
            let (kind, token) = value.split_once(' ')?;
            kind.eq_ignore_ascii_case("bearer").then_some(token)
        });
        let (token, caller) = bearer.map_or((None, None), |bearer| {
            let (token, caller) = bearer.rsplit_once('.').map_or((bearer, None), |(token, caller)| (token, Some(caller)));
            (Some(token), caller)
        });
        let scope = match token.map(|token| auth.authenticate(token, &resource, now, true)) {
            Some(Ok(Some(scope))) => scope,
            Some(Err(error)) => return oauth_error(error),
            _ => {
                if token.is_some() {
                    hisyocode_core::dlog::err("mcp.auth", "トークンを照合できませんでした");
                }
                let challenge = if tls_or_loopback {
                    format!("Bearer resource_metadata=\"{origin}{RESOURCE_META}\"")
                } else {
                    "Bearer".into()
                };
                return Reply::json(401, json!({"error":"unauthorized"}))
                    .header("WWW-Authenticate", challenge);
            }
        };
        if req.method != "POST" {
            return Reply::json(405, json!({"error":"method_not_allowed"})).header("Allow", "POST");
        }
        if !content_type(req, "application/json") {
            return Reply::json(415, json!({"error":"unsupported_media_type"}));
        }
        if req.header("accept").is_some_and(|value| {
            !value.split(',').any(|item| {
                matches!(
                    item.split(';').next().map(str::trim),
                    Some("application/json" | "application/*" | "*/*")
                )
            })
        }) {
            return Reply::json(406, json!({"error":"not_acceptable"}));
        }
        let token = token.unwrap_or_default();
        let response = mcp::rpc(
            supervisor,
            &hisyocode_core::sys::home_dir(),
            scope,
            &req.body,
            remotes,
            crate::mcp::mcp_settings::Context { auth, sidebar, now },
            Some((
                req.header("mcp-protocol-version"),
                req.header("mcp-method"),
                req.header("mcp-name"),
            )),
            || {
                running()
                    && auth.authenticate(token, &resource, clock(), false).ok() == Some(Some(scope))
            },
            caller,
        );
        return response.map_or_else(
            || Reply::empty(202),
            |(status, body)| {
                let challenge = body
                    .pointer("/error/data/requiredScope")
                    .and_then(Value::as_str)
                    .map(|scope| {
                        let metadata = if tls_or_loopback {
                            format!(", resource_metadata=\"{origin}{RESOURCE_META}\"")
                        } else {
                            String::new()
                        };
                        format!("Bearer error=\"insufficient_scope\", scope=\"{scope}\"{metadata}")
                    });
                let reply = Reply::json(status, body);
                if let Some(challenge) = challenge {
                    reply.header("WWW-Authenticate", challenge)
                } else {
                    reply
                }
            },
        );
    }
    if !tls_or_loopback {
        return Reply::json(404, json!({"error":"https_required"}));
    }
    if req.body.len() > 16 * 1024 || req.query.as_ref().is_some_and(|q| q.len() > 16 * 1024) {
        return oauth_error("invalid_request");
    }
    if req.has_query && !matches!(req.path.as_str(), "/oauth/authorize" | "/oauth/continue") {
        return oauth_error("invalid_request");
    }
    oauth(req, origin, &resource, auth, now).unwrap_or_else(oauth_error)
}

fn oauth(
    req: &HttpRequest,
    issuer: &str,
    resource: &str,
    auth: &Authorization,
    now: SystemTime,
) -> AuthResult<Reply> {
    Ok(match (req.method.as_str(), req.path.as_str()) {
        ("GET", RESOURCE_META | "/.well-known/oauth-protected-resource") => Reply::json(
            200,
            json!({
                "resource":resource,"resource_name":"hisyocode","authorization_servers":[issuer],
                "bearer_methods_supported":["header"]
            }),
        ),
        ("GET", SERVER_META) => Reply::json(
            200,
            json!({
                "issuer":issuer,"authorization_endpoint":format!("{issuer}/oauth/authorize"),
                "token_endpoint":format!("{issuer}/oauth/token"),
                "registration_endpoint":format!("{issuer}/oauth/register"),
                "revocation_endpoint":format!("{issuer}/oauth/revoke"),
                "response_types_supported":["code"],"response_modes_supported":["query"],
                "authorization_response_iss_parameter_supported":true,
                "grant_types_supported":["authorization_code","refresh_token"],
                "token_endpoint_auth_methods_supported":["none"],"revocation_endpoint_auth_methods_supported":["none"],
                "code_challenge_methods_supported":["S256"],
                "scopes_supported":Scope::ALL.map(Scope::as_str)
            }),
        ),
        ("POST", "/oauth/register") => {
            if !content_type(req, "application/json") {
                return Err("invalid_client_metadata");
            }
            let info: Registration =
                serde_json::from_slice(&req.body).map_err(|_| "invalid_client_metadata")?;
            let id = auth.register(&info, issuer)?;
            Reply::json(
                201,
                json!({
                    "client_id":id,"client_name":info.client_name.trim(),"redirect_uris":info.redirect_uris,
                    "grant_types":["authorization_code","refresh_token"],"response_types":["code"],
                    "token_endpoint_auth_method":"none"
                }),
            )
        }
        ("GET", "/oauth/authorize") => consent_page(auth.authorize(&query(req)?, issuer, now)?),
        ("POST", "/oauth/consent") => {
            let fields = form(req)?;
            let id = mcp_auth::field(&fields, "request")?;
            let scope = if fields.get("action").is_some_and(|action| action == "deny") {
                None
            } else {
                Some(Scope::parse(mcp_auth::field(&fields, "scope")?).ok_or("invalid_scope")?)
            };
            auth.submit_consent(id, scope, resource, now)?;
            Reply::empty(303).header("Location", format!("/oauth/continue?request={id}"))
        }
        ("GET", "/oauth/continue") => {
            let fields = query(req)?;
            let id = mcp_auth::field(&fields, "request")?;
            match auth.handoff(id, resource, now)? {
                Handoff::Waiting { client_name } => {
                    let name = escape(&client_name);
                    let code = &id[..8];
                    page(
                        "hisyocode で承認",
                        "<meta http-equiv=\"refresh\" content=\"3\">",
                        &format!("<h1>hisyocode で承認</h1><p>hisyocode の画面で {name} の接続を承認してください。</p><p>確認コード <strong>{code}</strong>（hisyocode に出るコードと照合）</p>"),
                    )
                }
                Handoff::Redirect(location) => Reply::empty(302).header("Location", location),
            }
        }
        ("POST", "/oauth/token") => {
            Reply::json(200, json!(auth.token(&form(req)?, resource, now)?))
        }
        ("POST", "/oauth/revoke") => {
            auth.revoke_token(&form(req)?, resource)?;
            Reply::empty(200)
        }
        _ => return Err("invalid_request"),
    })
}

fn content_type(req: &HttpRequest, wanted: &str) -> bool {
    req.header("content-type")
        .and_then(|value| value.split(';').next())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case(wanted))
}

fn query(req: &HttpRequest) -> AuthResult<Fields> {
    fields(req.query.as_deref().unwrap_or_default().as_bytes())
}

fn form(req: &HttpRequest) -> AuthResult<Fields> {
    if !content_type(req, "application/x-www-form-urlencoded") {
        return Err("invalid_request");
    }
    fields(&req.body)
}

fn fields(raw: &[u8]) -> AuthResult<Fields> {
    let mut out = Fields::new();
    for (key, value) in url::form_urlencoded::parse(raw) {
        if out.insert(key.into_owned(), value.into_owned()).is_some() {
            return Err("invalid_request");
        }
    }
    Ok(out)
}

fn consent_page(info: AuthPage) -> Reply {
    let name = escape(&info.client_name);
    let redirect = escape(&info.redirect);
    let choices = Scope::ALL.into_iter().filter(|scope| *scope <= info.max_scope).map(|scope| {
        let value = scope.as_str();
        let label = scope.label();
        let detail = scope.description();
        let checked = if scope == Scope::Read { " checked" } else { "" };
        format!(r#"<div class="choice"><input type="radio" name="scope" id="{value}" value="{value}" aria-describedby="{value}-detail"{checked}><label for="{value}">{label}</label><small id="{value}-detail">{detail}</small></div>"#)
    }).collect::<String>();
    page(
        "hisyocode への接続",
        "",
        &format!(
            r#"
        <h1>hisyocode への接続</h1>
        <p><strong>{name}</strong> から接続の依頼。</p>
        <p class="detail">リダイレクト先 <code>{redirect}</code></p>
        <form action="/oauth/consent" method="post">
          <input type="hidden" name="request" value="{}">
          <fieldset><legend>許可する範囲</legend>{choices}</fieldset>
          <p>このあと hisyocode の画面で承認する。</p>
          <div class="actions"><button type="submit" name="action" value="allow">承認へ進む</button>
          <button type="submit" name="action" value="deny">拒否</button></div>
        </form>"#,
            info.id
        ),
    )
    // Preserve the form POST's Origin while keeping the authorize query out of Referer.
    .header("Referrer-Policy", "strict-origin")
}

fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

fn page(title: &str, head: &str, body: &str) -> Reply {
    Reply {
        status: 200,
        content_type: "text/html; charset=utf-8",
        body: format!(r#"<!doctype html>
<html lang="ja"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width, initial-scale=1"><meta name="color-scheme" content="light dark">
<title>{title}</title>{head}
<style>
:root {{
  color-scheme: light dark;
  --bg: #F9F9F7; --card: #FFFFFF; --rail: #F1F1EE; --log: #F3F3EF;
  --fg: #1D1F23; --muted: #4C5058; --line: #DCDCD6; --line-s: #70737C;
  --accent: #2B5B96; --on-accent: #FFFFFF;
  accent-color: var(--accent);
}}
@media (prefers-color-scheme: dark) {{
  :root {{
    --bg: #1B1C20; --card: #212328; --rail: #16171A; --log: #131417;
    --fg: #E8EAEE; --muted: #B6BAC4; --line: #2F323A; --line-s: #7D8290;
    --accent: #7FA8DC; --on-accent: #13171F;
  }}
}}
* {{ box-sizing: border-box }}
body {{
  max-inline-size: 36rem; margin: 3.5rem auto; padding: 0 1.25rem;
  background: var(--bg); color: var(--fg);
  font: 1rem/1.6 -apple-system, "Hiragino Sans", sans-serif;
}}
main {{
  background: var(--card); border: 1px solid var(--line-s); border-radius: 10px;
  padding: clamp(1.25rem, 4vw, 2rem);
}}
h1 {{ margin-block-start: 0; font-size: 1.45rem; letter-spacing: -.02em }}
p {{ color: var(--muted) }}
code {{
  font-family: ui-monospace, "Cascadia Mono", monospace; font-size: .88em;
  background: var(--log); border: 1px solid var(--line); border-radius: 3px; padding: .1em .35em;
}}
.detail {{ font-size: .875rem; color: var(--muted); overflow-wrap: anywhere }}
.choice {{
  padding: .7rem .8rem; margin-block: .4rem;
  border: 1px solid var(--line); border-radius: 6px; background: var(--rail);
}}
.choice label {{ font-weight: 600 }}
.choice small {{ display: block; margin-inline-start: 1.5rem; color: var(--muted) }}
.actions {{ display: flex; flex-wrap: wrap; gap: .6rem; margin-top: 1.25rem }}
button {{
  min-block-size: 2.75rem; padding: .5rem 1.15rem; font: inherit; font-weight: 650;
  border-radius: 5px; border: 1px solid var(--line-s); background: var(--card); color: var(--fg); cursor: pointer;
}}
button[name="action"][value="allow"], button[name="decision"][value="approve"] {{
  border-color: var(--accent); background: var(--accent); color: var(--on-accent);
}}
@media (forced-colors: active) {{
  main, .choice, button {{ border-color: CanvasText }}
}}
</style></head><body><main>{body}</main></body></html>"#).into_bytes(),
        headers: Vec::new(),
    }.header("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'")
}

struct Reply {
    status: u16,
    content_type: &'static str,
    body: Vec<u8>,
    headers: Vec<(&'static str, String)>,
}

impl Reply {
    fn json(status: u16, json: Value) -> Self {
        Self {
            status,
            content_type: "application/json",
            body: json.to_string().into_bytes(),
            headers: Vec::new(),
        }
    }

    fn empty(status: u16) -> Self {
        Self {
            status,
            content_type: "text/plain",
            body: Vec::new(),
            headers: Vec::new(),
        }
    }

    fn header(mut self, key: &'static str, value: impl Into<String>) -> Self {
        self.headers.push((key, value.into()));
        self
    }

    fn write(self, stream: &mut TcpStream) {
        let reason = match self.status {
            200 => "OK",
            201 => "Created",
            202 => "Accepted",
            302 => "Found",
            303 => "See Other",
            400 => "Bad Request",
            401 => "Unauthorized",
            403 => "Forbidden",
            404 => "Not Found",
            405 => "Method Not Allowed",
            406 => "Not Acceptable",
            415 => "Unsupported Media Type",
            503 => "Service Unavailable",
            _ => "Internal Server Error",
        };
        let mut headers = vec![
            ("Cache-Control", "no-store"),
            ("Pragma", "no-cache"),
            ("X-Content-Type-Options", "nosniff"),
        ];
        if !self
            .headers
            .iter()
            .any(|(key, _)| *key == "Referrer-Policy")
        {
            headers.push(("Referrer-Policy", "no-referrer"));
        }
        headers.extend(
            self.headers
                .iter()
                .map(|(key, value)| (*key, value.as_str())),
        );
        let _ = http::write_response_headers(
            stream,
            self.status,
            reason,
            self.content_type,
            &headers,
            &self.body,
        );
    }
}

fn oauth_error(error: &'static str) -> Reply {
    let status = match error {
        "server_error" => 500,
        "temporarily_unavailable" => 503,
        _ => 400,
    };
    Reply::json(status, json!({"error":error}))
}

#[cfg(test)]
mod tests;
