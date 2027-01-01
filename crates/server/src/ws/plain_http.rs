use super::*;

fn web_origin(request: &HttpRequest) -> Option<bool> {
    crate::phone::phone_web::secure_origin(
        request.header("origin"), request.header("host"), request.header("sec-fetch-site"),
    )
}

pub(super) fn handle_plain_http<I, B>(
    stream: &mut TcpStream,
    peer: IpAddr,
    shared: &Shared<I, B>,
    request: &HttpRequest,
    stop: &AtomicBool,
) where
    I: Issuer,
    B: Backend + 'static,
{
    if request.has_query {
        let _ = http::write_response(stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#);
        return;
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/phone") => {
            let browser = web_origin(request).and_then(|secure| {
                Some((crate::phone::phone_web::token(request.header("cookie")?)?, DeviceKind::Web, secure))
            });
            let (token, kind, secure_web) = request.header("authorization")
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(|token| (token, DeviceKind::App, false))
                .or(browser)
                .unwrap_or(("", DeviceKind::App, false));
            let response = phone_response(shared, token, &request.body, kind, secure_web);
            let status = if response.error.as_deref() == Some(UNAUTHORIZED) { 401 } else { 200 };
            if let Ok(body) = serde_json::to_vec(&response) {
                let mut headers = vec![("Cache-Control", "no-store"), ("X-Content-Type-Options", "nosniff")];
                if kind == DeviceKind::Web && response.body.is_some()
                    && serde_json::from_slice::<RpcRequest>(&request.body).is_ok_and(|rpc| rpc.method == "phone.revoke")
                {
                    headers.push(("Set-Cookie", if secure_web {
                        "hisyocode_web=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0; Secure"
                    } else {
                        "hisyocode_web=; Path=/; HttpOnly; SameSite=Strict; Max-Age=0"
                    }));
                }
                let _ = http::write_text_response(stream, request.accepts_gzip(), status,
                    if status == 401 { UNAUTHORIZED } else { "ok" }, JSON, &headers, &body);
            }
        }
        ("POST", "/phone/secure") => handle_phone_secure(stream, shared, request),
        ("POST", "/rpc") => handle_http_rpc(stream, shared, request, stop),
        ("POST", crate::link_identity::PATH) => {
            let proof = serde_json::from_slice::<crate::link_identity::Challenge>(&request.body)
                .ok()
                .and_then(|challenge| challenge.prove(&links_for_listener(shared)?))
                .and_then(|proof| serde_json::to_vec(&proof).ok());
            if let Some(proof) = proof {
                let _ = http::write_response_headers(stream, 200, "ok", JSON, &[("Cache-Control", "no-store")], &proof);
            } else {
                let _ = http::write_response(stream, 404, "not found", JSON, br#"{"error":"not found"}"#);
            }
        }
        ("GET", PAIR_PATH) => handle_http_pair(stream, peer, shared, request, None),
        ("POST", PAIR_PATH) if request.header(SCOPE_HEADER) == Some("phone") => {
            if let Some(secure) = web_origin(request) {
                handle_http_pair(stream, peer, shared, request, Some(secure));
            } else {
                let _ = http::write_response(stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
            }
        }
        ("GET", path) if path.starts_with("/phone/image/") || path.starts_with("/phone/thumbnail/") => {
            let allowed = request.header("cookie").and_then(crate::phone::phone_web::token)
                .and_then(|token| phone_device(shared.phone_home.as_deref(), token, DeviceKind::Web))
                .is_some();
            let headers = [
                ("Cache-Control", "private, no-store"),
                ("X-Content-Type-Options", "nosniff"),
                ("Cross-Origin-Resource-Policy", "same-origin"),
            ];
            if !allowed {
                let _ = http::write_response_headers(stream, 401, UNAUTHORIZED, JSON, &headers, br#"{"error":"unauthorized"}"#);
            } else {
                let thumbnail = path.starts_with("/phone/thumbnail/");
                let id = path.rsplit('/').next().unwrap_or("");
                let prefix = if thumbnail { "/phone/thumbnail/" } else { "/phone/image/" };
                if let Some((format, bytes)) = path.strip_prefix(prefix).filter(|rest| *rest == id)
                    .and_then(|id| shared.phone_images.load(id, thumbnail))
                {
                    let _ = http::write_response_headers(stream, 200, "ok", format.mime(), &headers, &bytes);
                } else {
                    let _ = http::write_response_headers(stream, 404, "not found", JSON, &headers, br#"{"error":"not found"}"#);
                }
            }
        }
        ("GET", path) if crate::phone::phone_web::serve(
            stream, path, request.accepts_gzip(),
            shared.phone_sidebar.as_ref().and_then(|sidebar| sidebar.https_origin()).as_deref(),
        ) => {}
        _ => {
            let _ = http::write_response(stream, 404, "not found", JSON, br#"{"error":"not found"}"#);
        }
    }
}

/// Tell a page opened over HTTP where the HTTPS address is.
/// With `move`, a paired phone also gets a code that carries its pairing over.
fn handle_phone_secure<I, B>(stream: &mut TcpStream, shared: &Shared<I, B>, request: &HttpRequest) {
    let headers = [("Cache-Control", "no-store"), ("X-Content-Type-Options", "nosniff")];
    if web_origin(request) != Some(false) {
        let _ = http::write_response_headers(stream, 401, UNAUTHORIZED, JSON, &headers, br#"{"error":"unauthorized"}"#);
        return;
    }
    let origin = shared.phone_sidebar.as_ref().and_then(|sidebar| sidebar.https_origin());
    let moving = serde_json::from_slice::<serde_json::Value>(&request.body)
        .is_ok_and(|body| body["move"].as_bool() == Some(true));
    let code = origin.as_ref().filter(|_| moving).and_then(|_| {
        let token = crate::phone::phone_web::token(request.header("cookie")?)?;
        let device_id = phone_device(shared.phone_home.as_deref(), token, DeviceKind::Web)?;
        let code = OsIssuer.code();
        let text = std::str::from_utf8(code.as_bytes()).ok()?.to_owned();
        let now = Instant::now();
        let mut moves = lock(&shared.phone_moves);
        moves.retain(|pending| pending.expires > now && pending.device_id != device_id);
        moves.push(PhoneMove { code, device_id, expires: now + PHONE_INVITE_TTL });
        Some(text)
    });
    let body = serde_json::json!({ "origin": origin, "code": code }).to_string();
    let _ = http::write_response_headers(stream, 200, "ok", JSON, &headers, body.as_bytes());
}

fn claim_phone_move(moves: &Mutex<Vec<PhoneMove>>, code: &PairingCode) -> Option<String> {
    let mut moves = lock(moves);
    let at = moves.iter().position(|pending| &pending.code == code)?;
    let pending = moves.swap_remove(at);
    (pending.expires > Instant::now()).then_some(pending.device_id)
}

fn handle_http_pair<I, B>(
    stream: &mut TcpStream,
    peer: IpAddr,
    shared: &Shared<I, B>,
    request: &HttpRequest,
    browser_secure: Option<bool>,
) where I: Issuer {
    let requested_scope = request.header(SCOPE_HEADER).unwrap_or("");
    let linking = requested_scope == "link";
    let phone = requested_scope == "phone";
    let scope = if linking || phone { Some(TokenScope::Write) } else { TokenScope::parse(requested_scope) };
    let Some(scope) = scope else {
        let _ = http::write_response(stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#);
        return;
    };
    let link_name = if linking {
        match request.header(LINK_NAME_HEADER).map(str::trim).filter(|name| !name.is_empty() && name.chars().count() <= 64) {
            Some(name) => Some(name.to_string()),
            None => { let _ = http::write_response(stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#); return; }
        }
    } else { None };
    let code = request.header(PAIR_HEADER).and_then(PairingCode::parse);
    let name = if phone {
        request.header("x-hisyocode-device-name")
            .and_then(|name| url::form_urlencoded::parse(name.as_bytes()).next())
            .map(|(name, _)| name.into_owned())
            .filter(|name| !name.trim().is_empty() && name.chars().count() <= 64 && !name.chars().any(char::is_control))
    } else { link_name };
    let (now, action) = {
        let mut state = lock(&shared.pair);
        let now = (shared.clock)();
        let action = if state.pair_fails.is_blocked(peer, now) {
            Err(StatusCode::TOO_MANY_REQUESTS)
        } else if let Some(code) = code {
            let moved = if browser_secure == Some(true) { claim_phone_move(&shared.phone_moves, &code) } else { None };
            let action = if let (Some(home), Some(device_id)) = (shared.phone_home.as_deref(), moved) {
                Ok(PairAction::Move(home, device_id))
            } else if phone {
                match (shared.phone_home.as_deref(), name) {
                    (Some(home), Some(name)) => claim_phone(&mut state.pairing, &shared.phone_invite, &code, now)
                        .map(|invite| PairAction::Phone(home, name, invite)),
                    _ => Err(StatusCode::BAD_REQUEST),
                }
            } else if let Some(name) = name {
                let presented = std::str::from_utf8(code.as_bytes()).unwrap_or("");
                if state.pairing.redeem(&code, now).is_ok()
                    || state.pairing.inspect_ticket(presented, now) == Ok(TokenScope::Write)
                {
                    Ok(PairAction::Link(name))
                } else {
                    Err(StatusCode::UNAUTHORIZED)
                }
            } else {
                state.pairing.redeem_access(&code, now, scope, ACCESS_TTL).map(PairAction::Access)
                    .map_err(|_| StatusCode::UNAUTHORIZED)
            };
            if matches!(action, Err(StatusCode::UNAUTHORIZED)) {
                state.pair_fails.record(peer, now);
            }
            action
        } else {
            Err(StatusCode::UNAUTHORIZED)
        };
        (now, action)
    };
    match action {
        Ok(action @ (PairAction::Phone(..) | PairAction::Move(..))) => {
            let kind = if browser_secure.is_some() { DeviceKind::Web } else { DeviceKind::App };
            let computer_name = hisyocode_core::sys::host_name();
            let (paired, invite) = match action {
                PairAction::Phone(home, name, invite) => (crate::phone::phone_auth::issue(home, name, computer_name, kind), invite),
                PairAction::Move(home, device_id) => (crate::phone::phone_auth::reissue(home, &device_id, computer_name), None),
                _ => unreachable!(),
            };
            if let Some(invite) = invite {
                *lock(&invite.status) = if paired.is_ok() { InviteStatus::Paired } else { InviteStatus::Open };
            }
            match paired {
                Ok(paired) => {
                    if let Some(secure) = browser_secure {
                        let cookie = crate::phone::phone_web::cookie(&paired.token, secure);
                        let body = serde_json::json!({
                            "deviceId": paired.device_id, "computerName": paired.computer_name,
                        });
                        let _ = http::write_response_headers(stream, 200, "ok", JSON,
                            &[("Cache-Control", "no-store"), ("Set-Cookie", &cookie)], body.to_string().as_bytes());
                    } else if let Ok(body) = serde_json::to_vec(&paired) {
                        let _ = http::write_response_headers(stream, 200, "ok", JSON,
                            &[("Cache-Control", "no-store")], &body);
                    }
                }
                Err(error) => {
                    hisyocode_core::dlog::err("phone.pair", &error);
                    let _ = http::write_response(stream, 500, "internal server error", JSON, br#"{"error":"pairing unavailable"}"#);
                }
            }
        }
        Ok(PairAction::Link(name)) => match hisyocode_core::text::links::issue(&name) {
            Ok((_id, token)) => {
                let body = serde_json::json!({"ticket":token,"scope":"link"});
                if let Ok(body) = serde_json::to_vec(&body) { let _ = http::write_response(stream, 200, "ok", JSON, &body); }
            }
            Err(_) => { let _ = http::write_response(stream, 500, "internal server error", JSON, br#"{"error":"link unavailable"}"#); }
        },
        Ok(PairAction::Access(ticket)) => {
            let expires_at_ms = now
                .checked_add(ACCESS_TTL)
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(0);
            let body = serde_json::json!({
                "ticket": ticket.as_wire(),
                "scope": scope.as_str(),
                "expiresAtMs": expires_at_ms,
            });
            let _ = http::write_response(stream, 200, "ok", JSON, body.to_string().as_bytes());
        }
        Err(status) => {
            let reason = match status {
                StatusCode::TOO_MANY_REQUESTS => TOO_MANY,
                StatusCode::BAD_REQUEST => BAD_REQUEST,
                _ => UNAUTHORIZED,
            };
            let body = serde_json::json!({ "error": reason });
            let _ = http::write_response(stream, status.as_u16(), reason, JSON, body.to_string().as_bytes());
        }
    }
}

/// The paired-PC transport uses its own credential and RPC endpoint.
fn handle_http_rpc<I, B: Backend + 'static>(
    stream: &mut TcpStream, shared: &Shared<I, B>, request: &HttpRequest, stop: &AtomicBool,
) {
    let Some(link_id) = linked_id(shared, request) else {
        let _ = http::write_response(stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        return;
    };
    let Ok(request) = serde_json::from_slice::<RpcRequest>(&request.body) else {
        let _ = http::write_response(stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#);
        return;
    };
    let response = if request.method == "mcp.call" {
        let output = match shared.supervisor.as_ref() {
            Some(supervisor) => crate::mcp::call_linked(supervisor, &hisyocode_core::sys::home_dir(), request.body,
                || !stop.load(Ordering::Relaxed) && linked_id_active(shared, &link_id), shared.phone_sidebar.as_ref()),
            None => Err("スレッドに接続できません".into()),
        };
        match output {
            Ok(body) => crate::json_ok(request.id, body),
            Err(error) => crate::fail(request.id, error),
        }
    } else if request.method == "app.update" {
        update_linked_app(shared, request.id)
    } else if request.method == crate::DESKTOP_SHUTDOWN_WHEN_IDLE {
        shared.request_desktop_shutdown(request.id, Some(&link_id))
    } else if request.method == crate::SUPERVISOR_CALL {
        supervisor_rpc(shared, request, &link_id)
    } else if request.method == "agent.delegate" {
        delegate_rpc(shared.supervisor.as_ref(), request)
    } else if request.method == "agent.projectGit" {
        crate::rpc::agent_rpc::linked_git(shared.supervisor.as_ref(), request)
    } else if crate::rpc::lsp_rpc::is_lsp_method(&request.method) {
        dispatch_lsp(shared, request)
    } else {
        call_loopback(shared, request)
    };
    if let Ok(body) = serde_json::to_vec(&response) {
        let _ = http::write_response(stream, 200, "OK", JSON, &body);
    }
}

pub(super) fn supervisor_rpc<I, B>(shared: &Shared<I, B>, request: RpcRequest, link_id: &str) -> RpcResponse {
    use hisyocode_core::agent::supervisor_rpc::SupervisorCall;

    let Some(link) = &shared.desktop_link else {
        return crate::fail(request.id, "desktop background only");
    };
    if link.id != link_id {
        return crate::fail(request.id, UNAUTHORIZED);
    }
    let Some(supervisor) = shared.supervisor.as_ref() else {
        return crate::fail(request.id, BACKEND_UNAVAILABLE);
    };
    let _timer = hisyocode_core::dlog::slow_op("supervisor.call", request.body["op"].as_str().unwrap_or_default());
    let Ok(call) = serde_json::from_value::<SupervisorCall>(request.body) else {
        hisyocode_core::dlog::err("supervisor.call", "invalid request body");
        return crate::fail(request.id, "invalid supervisor call");
    };
    match call.apply(supervisor) {
        Ok(body) => crate::json_ok(request.id, body),
        Err(_) => {
            hisyocode_core::dlog::err("supervisor.call", "response encoding failed");
            crate::fail(request.id, "cannot encode supervisor response")
        }
    }
}

pub(super) struct WsGrant {
    pub(super) scope: TokenScope,
    pub(super) link_id: Option<String>,
}

pub(super) fn authorize<I: Issuer, B>(
    shared: &Shared<I, B>,
    peer: IpAddr,
    handed: &RefCell<Option<Ticket>>,
    grant: &RefCell<Option<WsGrant>>,
    (http_request, request): (&HttpRequest, &Request),
    response: Response,
) -> Result<Response, ErrorResponse> {
    if request.uri().query().is_some() {
        return Err(reject(StatusCode::BAD_REQUEST, BAD_REQUEST));
    }
    if request.uri().path() == PAIR_PATH {
        return authorize_pair(shared, peer, handed, request, response);
    }
    if linked_signature(http_request).is_some() {
        let link_id = linked_id(shared, http_request).ok_or_else(|| reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED))?;
        *grant.borrow_mut() = Some(WsGrant { scope: TokenScope::Write, link_id: Some(link_id) });
        return Ok(response);
    }
    let presented = match bearer(request) {
        Some(presented) => presented,
        None => return Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED)),
    };
    let mut pair = lock(&shared.pair);
    let now = (shared.clock)();
    match pair.pairing.consume_ticket(presented, now) {
        Ok(scope) => {
            *grant.borrow_mut() = Some(WsGrant { scope, link_id: None });
            Ok(response)
        }
        Err(_) => Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED)),
    }
}

fn authorize_pair<I: Issuer, B>(
    shared: &Shared<I, B>,
    peer: IpAddr,
    handed: &RefCell<Option<Ticket>>,
    request: &Request,
    response: Response,
) -> Result<Response, ErrorResponse> {
    let mut pair = lock(&shared.pair);
    let now = (shared.clock)();
    if pair.pair_fails.is_blocked(peer, now) {
        return Err(reject(StatusCode::TOO_MANY_REQUESTS, TOO_MANY));
    }
    let Some(code) = pairing_code_header(request) else {
        return Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED));
    };
    match pair.pairing.redeem(&code, now) {
        Ok(ticket) => {
            *handed.borrow_mut() = Some(ticket);
            Ok(response)
        }
        Err(_) => {
            pair.pair_fails.record(peer, now);
            Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED))
        }
    }
}

fn pairing_code_header(request: &Request) -> Option<PairingCode> {
    let value = request.headers().get(PAIR_HEADER)?;
    let text = value.to_str().ok()?;
    PairingCode::parse(text)
}

pub(super) fn finish_pair<S: Read + Write>(socket: &mut WebSocket<S>, ticket: &Ticket) {
    let text = match serde_json::to_string(&serde_json::json!({ "ticket": ticket.as_wire() })) {
        Ok(text) => text,
        Err(_) => return,
    };
    if socket.send(Message::text(text)).is_err() {
        return;
    }
    let _ = socket.send(Message::Close(None));
}
