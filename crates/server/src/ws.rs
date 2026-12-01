use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime};

use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::header::AUTHORIZATION;
use tungstenite::http::StatusCode;
use tungstenite::{accept_hdr, Message, WebSocket};

use crate::backend::Backend;
use crate::http::{self, HttpRequest};
use crate::pairing::{Issuer, Pairing, PairingCode, RedeemError, Ticket, TokenScope};
use crate::{Loopback, RpcRequest, RpcResponse};

const TICKET_TTL: Duration = Duration::from_secs(30);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const ACCEPT_WAIT: Duration = Duration::from_millis(200);
const UNAUTHORIZED: &str = "unauthorized";
const BAD_REQUEST: &str = "bad request";
const TOO_MANY: &str = "too many attempts";
const REFUSED_ADDRESS: &str = "refused address";
const BIND_FAILED: &str = "bind failed";
const PAIR_PATH: &str = "/pair";
const PAIR_HEADER: &str = "x-hisyocode-pairing-code";
const SCOPE_HEADER: &str = "x-hisyocode-token-scope";
const LINK_NAME_HEADER: &str = "x-hisyocode-link-name";
const ACCESS_TTL: Duration = Duration::from_secs(12 * 60 * 60);
const JSON: &str = "application/json";

/// Rejected `/pair` redeems per source address.
/// Five failed redeems inside 60 seconds make the next `/pair` from that
/// address HTTP 429 until 60 seconds after the first failure in the window.
/// Expired rows are dropped. The table keeps at most 1024 addresses and drops
/// the oldest past that. A successful redeem does not change the table.
const PAIR_FAIL_LIMIT: u8 = 5;
const PAIR_FAIL_WINDOW: Duration = Duration::from_secs(60);
const PAIR_FAIL_CAP: usize = 1024;

struct FailWindow {
    started: SystemTime,
    count: u8,
}

#[derive(Default)]
struct PairFails {
    by_ip: HashMap<IpAddr, FailWindow>,
    order: VecDeque<IpAddr>,
}

impl PairFails {
    fn is_blocked(&mut self, ip: IpAddr, now: SystemTime) -> bool {
        self.prune(now);
        match self.by_ip.get(&ip) {
            Some(window) => window.count >= PAIR_FAIL_LIMIT,
            None => false,
        }
    }

    fn record(&mut self, ip: IpAddr, now: SystemTime) {
        self.prune(now);
        if let Some(window) = self.by_ip.get_mut(&ip) {
            window.count = window.count.saturating_add(1);
            return;
        }
        while self.by_ip.len() >= PAIR_FAIL_CAP {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            self.by_ip.remove(&oldest);
        }
        self.by_ip.insert(
            ip,
            FailWindow {
                started: now,
                count: 1,
            },
        );
        self.order.push_back(ip);
    }

    fn prune(&mut self, now: SystemTime) {
        self.by_ip.retain(|_, window| match now.duration_since(window.started) {
            Ok(age) => age < PAIR_FAIL_WINDOW,
            Err(_) => true,
        });
        self.order.retain(|ip| self.by_ip.contains_key(ip));
    }
}

struct Shared<I, B> {
    pairing: Pairing<I>,
    loopback: Loopback<B>,
    clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    pair_fails: PairFails,
    mcp_auth: crate::mcp_auth::Authorization,
}

/// Loopback or LAN WebSocket transport. The upgrade ticket is the
/// `Authorization: Bearer` header and nothing in the URL.
/// `GET /pair` reads `X-Hisyocode-Pairing-Code`, sends one ticket text frame, then closes.
pub struct Server<I, B> {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared<I, B>>>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: Option<JoinHandle<()>>,
}

impl<I, B> Server<I, B> {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    #[cfg(test)]
    pub(crate) fn with_backend<R>(&self, f: impl FnOnce(&mut B) -> R) -> R {
        f(lock(&self.shared).loopback.backend_mut())
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = TcpStream::connect_timeout(&self.local_addr, ACCEPT_WAIT);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
        let handles = lock(&self.conns).drain(..).collect::<Vec<_>>();
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl<I, B> Server<I, B>
where
    I: Issuer + Send + 'static,
    B: Backend + 'static,
{
    pub fn bind(
        addr: SocketAddr,
        issuer: I,
        backend: B,
        clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    ) -> Result<Self, &'static str> {
        Self::bind_with_mcp(addr, issuer, backend, clock, crate::mcp_auth::Authorization::memory())
    }

    pub fn bind_with_mcp(
        addr: SocketAddr,
        issuer: I,
        backend: B,
        clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
        mcp_auth: crate::mcp_auth::Authorization,
    ) -> Result<Self, &'static str> {
        if !address_allowed(addr) {
            return Err(REFUSED_ADDRESS);
        }
        let listener = match TcpListener::bind(addr) {
            Ok(listener) => listener,
            Err(_) => return Err(BIND_FAILED),
        };
        let local_addr = match listener.local_addr() {
            Ok(local_addr) => local_addr,
            Err(_) => return Err(BIND_FAILED),
        };
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(Shared {
            pairing: Pairing::new(issuer, TICKET_TTL),
            loopback: Loopback::new(backend),
            clock,
            pair_fails: PairFails::default(),
            mcp_auth,
        }));
        let conns = Arc::new(Mutex::new(Vec::new()));
        let accept = thread::spawn({
            let stop = Arc::clone(&stop);
            let shared = Arc::clone(&shared);
            let conns = Arc::clone(&conns);
            move || accept_loop(listener, stop, shared, conns)
        });
        Ok(Self {
            local_addr,
            stop,
            shared,
            conns,
            accept: Some(accept),
        })
    }

    pub fn issue_code(&self, ttl: Duration) -> PairingCode {
        let mut shared = lock(&self.shared);
        let now = (shared.clock)();
        shared.pairing.issue(now, ttl)
    }

    pub fn redeem(&self, code: &PairingCode) -> Result<Ticket, RedeemError> {
        let mut shared = lock(&self.shared);
        let now = (shared.clock)();
        shared.pairing.redeem(code, now)
    }

    /// relay の初回ペア用。`/pair` と同じコード表を使用済みにする。
    pub fn claim_relay_code(&self, code: &PairingCode) -> Result<(), RedeemError> {
        let mut shared = lock(&self.shared);
        let now = (shared.clock)();
        shared.pairing.claim_for_relay(code, now)
    }

    pub fn relay_claimer(&self) -> RelayClaimer<I, B> {
        RelayClaimer {
            shared: Arc::clone(&self.shared),
        }
    }
}

pub struct RelayClaimer<I, B> {
    shared: Arc<Mutex<Shared<I, B>>>,
}

impl<I, B> Clone for RelayClaimer<I, B> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
        }
    }
}

impl<I: Issuer, B> RelayClaimer<I, B> {
    pub fn check_open(&self, code: &PairingCode) -> Result<(), RedeemError> {
        let shared = lock(&self.shared);
        let now = (shared.clock)();
        shared.pairing.check_open(code, now)
    }

    pub fn claim(&self, code: &PairingCode) -> Result<(), RedeemError> {
        let mut shared = lock(&self.shared);
        let now = (shared.clock)();
        shared.pairing.claim_for_relay(code, now)
    }
}

impl<I, B> Drop for Server<I, B> {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn address_allowed(addr: SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(ip) => ip.is_loopback() || is_rfc1918(ip) || is_v4_link_local(ip) || is_tailnet(ip),
        IpAddr::V6(ip) => ip.is_loopback(),
    }
}

fn is_rfc1918(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 10 || (a == 172 && (16..32).contains(&b)) || (a == 192 && b == 168)
}

fn is_v4_link_local(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 169 && b == 254
}

fn is_tailnet(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    a == 100 && (64..=127).contains(&b)
}

fn accept_loop<I, B>(
    listener: TcpListener,
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared<I, B>>>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
) where
    I: Issuer + Send + 'static,
    B: Backend + 'static,
{
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        match listener.accept() {
            Ok((stream, peer)) => {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
                    || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
                {
                    continue;
                }
                let shared = Arc::clone(&shared);
                let peer = peer.ip();
                let stop = Arc::clone(&stop);
                let handle = thread::spawn(move || session(stream, peer, shared, &stop));
                let mut running = lock(&conns);
                running.retain(|conn| !conn.is_finished());
                running.push(handle);
            }
            Err(err) => match err.kind() {
                ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut => continue,
                _ => break,
            },
        }
    }
}

fn session<I, B>(stream: TcpStream, peer: IpAddr, shared: Arc<Mutex<Shared<I, B>>>, stop: &AtomicBool)
where
    I: Issuer,
    B: Backend,
{
    let mut stream = stream;
    let request = match http::read_request(&mut stream) {
        Ok(request) => request,
        Err(_) => return,
    };
    if crate::mcp_http::handles(&request.path) {
        let (auth, supervisor, remotes, clock) = {
            let shared = lock(&shared);
            (shared.mcp_auth.clone(),
                shared.loopback.backend.supervisor().map(|supervisor| supervisor.handle()),
                shared.loopback.backend.mcp_remotes(), Arc::clone(&shared.clock))
        };
        crate::mcp_http::serve(&mut stream, &request, peer, &auth,
            supervisor.as_ref(), remotes.as_ref(), || clock(), || !stop.load(Ordering::Relaxed));
        return;
    }
    if !request.is_websocket_upgrade() {
        handle_plain_http(&mut stream, peer, &shared, &request, stop);
        return;
    }
    if request.path == crate::port_tunnel::PATH {
        handle_dev_port(stream, &shared, request, stop);
        return;
    }
    if request.path == crate::terminal_tunnel::PATH {
        handle_terminal(stream, request, stop);
        return;
    }
    let shared_for_auth = Arc::clone(&shared);
    let handed = RefCell::new(None);
    let token_scope = RefCell::new(None);
    let replay = ReplayStream::new(request.raw, stream);
    let mut socket = match accept_hdr(
        replay,
        |request: &Request, response: Response| -> Result<Response, ErrorResponse> {
            authorize(&shared_for_auth, peer, &handed, &token_scope, request, response)
        },
    ) {
        Ok(socket) => socket,
        Err(_) => return,
    };
    if let Some(ticket) = handed.borrow_mut().take() {
        finish_pair(&mut socket, &ticket);
        return;
    }
    loop {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                let scope = token_scope.borrow().unwrap_or(TokenScope::Read);
                if !send_response(&mut socket, &on_text(text.as_str(), &shared, scope)) {
                    break;
                }
            }
            Ok(Message::Ping(payload)) => {
                if socket.send(Message::Pong(payload)).is_err() {
                    break;
                }
            }
            Ok(Message::Pong(_)) => {}
            Ok(Message::Close(_)) => break,
            Ok(_) => {
                if !send_response(&mut socket, &crate::invalid_request()) {
                    break;
                }
            }
            Err(tungstenite::Error::Io(ref err))
                if matches!(
                    err.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => break,
        }
    }
}

fn linked_token(request: &HttpRequest) -> Option<&str> {
    let token = request.header("authorization")?.strip_prefix("Bearer ")?;
    hisyocode_core::links::verify(token).ok().flatten().map(|_| token)
}

fn handle_terminal(mut stream: TcpStream, request: HttpRequest, stop: &AtomicBool) {
    let Some(token) = linked_token(&request).map(str::to_owned) else {
        let _ = http::write_response(&mut stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        return;
    };
    let socket = accept_hdr(ReplayStream::new(request.raw, stream), |_: &Request, response| Ok(response));
    if let Ok(socket) = socket {
        let _span = hisyocode_core::dlog::slow("project_terminal.stream");
        let result = crate::terminal_tunnel::serve(socket, |stream| crate::port_tunnel::prepare_tcp(&stream.inner),
            || !stop.load(Ordering::Relaxed), || hisyocode_core::links::verify(&token).ok().flatten().is_some());
        if let Err(error) = result {
            hisyocode_core::dlog::err("project_terminal.stream", &error);
        }
    }
}

fn handle_dev_port<I, B: Backend>(
    mut stream: TcpStream, shared: &Mutex<Shared<I, B>>, request: HttpRequest, stop: &AtomicBool,
) {
    use crate::port_tunnel;
    use hisyocode_core::{agent::ThreadId, terminal::ProjectDirectory};

    if linked_token(&request).is_none() {
        let _ = http::write_response(&mut stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        return;
    }
    let args = request.header(port_tunnel::THREAD_HEADER).zip(
        request.header(port_tunnel::PORT_HEADER).and_then(|port| port.parse::<u16>().ok()),
    );
    let Some((thread, port)) = args.filter(|(_, port)| !request.has_query && *port != 0) else {
        let _ = http::write_response(&mut stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#);
        return;
    };
    let meta = lock(shared).loopback.backend.supervisor()
        .and_then(|sup| sup.start_meta(&ThreadId(thread.into())));
    let dial = || {
        let (_, params, _) = meta.ok_or("スレッドが見つからない")?;
        let project = ProjectDirectory::new(&params.cwd, params.location)?;
        let ip = crate::agent_rpc::project_listeners(&project)?.remove(&port)
            .ok_or("ポートが見つからない")?;
        port_tunnel::connect_target(&project.location, SocketAddr::new(ip, port))
            .map_err(|error| error.to_string())
    };
    let target = match dial() {
        Ok(target) => target,
        Err(error) => {
            hisyocode_core::dlog::err("dev_port.connect", &format!("thread={thread} port={port} {error}"));
            let _ = http::write_response(&mut stream, 404, "not found", JSON, br#"{"error":"port unavailable"}"#);
            return;
        }
    };
    let _span = hisyocode_core::dlog::slow("dev_port.forward");
    let thread = thread.to_owned();
    let socket = accept_hdr(ReplayStream::new(request.raw, stream), |_: &Request, response| Ok(response));
    if let Ok(socket) = socket {
        let result = port_tunnel::prepare_tcp(&socket.get_ref().inner)
            .and_then(|()| port_tunnel::forward(socket, target, || !stop.load(Ordering::Relaxed)));
        if let Err(error) = result {
            hisyocode_core::dlog::err("dev_port.forward", &format!("thread={thread} port={port} {error}"));
        }
    }
}

struct ReplayStream {
    prefix: std::io::Cursor<Vec<u8>>,
    inner: TcpStream,
}

impl ReplayStream {
    fn new(prefix: Vec<u8>, inner: TcpStream) -> Self {
        Self {
            prefix: std::io::Cursor::new(prefix),
            inner,
        }
    }
}

impl Read for ReplayStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self.prefix.read(buf) {
            Ok(0) => self.inner.read(buf),
            other => other,
        }
    }
}

impl Write for ReplayStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.inner.write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

fn handle_plain_http<I, B>(
    stream: &mut TcpStream,
    peer: IpAddr,
    shared: &Mutex<Shared<I, B>>,
    request: &HttpRequest,
    stop: &AtomicBool,
) where
    I: Issuer,
    B: Backend,
{
    if request.has_query {
        let _ = http::write_response(stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#);
        return;
    }
    match (request.method.as_str(), request.path.as_str()) {
        ("POST", "/rpc") => handle_http_rpc(stream, shared, request, stop),
        ("GET", PAIR_PATH) => handle_http_pair(stream, peer, shared, request),
        _ => {
            let _ = http::write_response(stream, 404, "not found", JSON, br#"{"error":"not found"}"#);
        }
    }
}

fn handle_http_pair<I, B>(
    stream: &mut TcpStream,
    peer: IpAddr,
    shared: &Mutex<Shared<I, B>>,
    request: &HttpRequest,
) where
    I: Issuer,
    B: Backend,
{
    let requested_scope = request.header(SCOPE_HEADER).unwrap_or("");
    let linking = requested_scope == "link";
    let scope = if linking { Some(TokenScope::Write) } else { TokenScope::parse(requested_scope) };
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
    let mut shared = lock(shared);
    let now = (shared.clock)();
    if shared.pair_fails.is_blocked(peer, now) {
        let _ = http::write_response(stream, 429, TOO_MANY, JSON, br#"{"error":"too many attempts"}"#);
        return;
    }
    let Some(code) = request
        .header(PAIR_HEADER)
        .and_then(PairingCode::parse)
    else {
        let _ = http::write_response(stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        return;
    };
    if let Some(name) = link_name.as_deref() {
        let presented = std::str::from_utf8(code.as_bytes()).unwrap_or("");
        let paired = shared.pairing.redeem(&code, now).is_ok()
            || shared.pairing.inspect_ticket(presented, now) == Ok(TokenScope::Write);
        if !paired {
            shared.pair_fails.record(peer, now);
            let _ = http::write_response(stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
            return;
        }
        match hisyocode_core::links::issue(name) {
            Ok((_id, token)) => {
                let body = serde_json::json!({"ticket":token,"scope":"link"});
                if let Ok(body) = serde_json::to_vec(&body) { let _ = http::write_response(stream, 200, "ok", JSON, &body); }
            }
            Err(_) => { let _ = http::write_response(stream, 500, "internal server error", JSON, br#"{"error":"link unavailable"}"#); }
        }
        return;
    }
    match shared.pairing.redeem_access(&code, now, scope, ACCESS_TTL) {
        Ok(ticket) => {
            let expires_at_ms = now
                .checked_add(ACCESS_TTL)
                .and_then(|at| at.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
                .unwrap_or(0);
            let body = match serde_json::to_vec(&serde_json::json!({
                "ticket": ticket.as_wire(),
                "scope": scope.as_str(),
                "expiresAtMs": expires_at_ms,
            })) {
                Ok(body) => body,
                Err(_) => {
                    let _ = http::write_response(stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#);
                    return;
                }
            };
            let _ = http::write_response(stream, 200, "ok", JSON, &body);
        }
        Err(_) => {
            shared.pair_fails.record(peer, now);
            let _ = http::write_response(stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        }
    }
}



/// The paired-PC transport uses its own credential and RPC endpoint.
fn handle_http_rpc<I: Issuer, B: Backend>(
    stream: &mut TcpStream, shared: &Mutex<Shared<I, B>>, request: &HttpRequest, stop: &AtomicBool,
) {
    let Some(token) = linked_token(request) else {
        let _ = http::write_response(stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        return;
    };
    let Ok(request) = serde_json::from_slice::<RpcRequest>(&request.body) else {
        let _ = http::write_response(stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#);
        return;
    };
    let response = if request.method == "mcp.call" {
        let supervisor = lock(shared).loopback.backend.supervisor().map(|supervisor| supervisor.handle());
        let output = match supervisor.as_ref() {
            Some(supervisor) => crate::mcp::call_linked(supervisor, &hisyocode_core::sys::home_dir(), request.body,
                || !stop.load(Ordering::Relaxed) && hisyocode_core::links::verify(token).ok().flatten().is_some()),
            None => Err("スレッドに接続できない".into()),
        };
        match output {
            Ok(body) => crate::json_ok(request.id, body),
            Err(error) => crate::fail(request.id, error),
        }
    } else if request.method == "agent.projectGit" {
        let supervisor = lock(shared).loopback.backend.supervisor().map(|supervisor| supervisor.handle());
        crate::agent_rpc::linked_git(supervisor.as_ref(), request)
    } else {
        lock(shared).loopback.call(request)
    };
    if let Ok(body) = serde_json::to_vec(&response) {
        let _ = http::write_response(stream, 200, "OK", JSON, &body);
    }
}

fn authorize<'req, I: Issuer, B>(
    shared: &Mutex<Shared<I, B>>,
    peer: IpAddr,
    handed: &RefCell<Option<Ticket>>,
    token_scope: &RefCell<Option<TokenScope>>,
    request: &'req Request,
    response: Response,
) -> Result<Response, ErrorResponse> {
    if request.uri().query().is_some() {
        return Err(reject(StatusCode::BAD_REQUEST, BAD_REQUEST));
    }
    if request.uri().path() == PAIR_PATH {
        return authorize_pair(shared, peer, handed, request, response);
    }
    let presented = match bearer(request) {
        Some(presented) => presented,
        None => return Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED)),
    };
    let mut shared = lock(shared);
    let now = (shared.clock)();
    match shared.pairing.consume_ticket(presented, now) {
        Ok(scope) => {
            *token_scope.borrow_mut() = Some(scope);
            Ok(response)
        }
        Err(_) => Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED)),
    }
}

fn authorize_pair<I: Issuer, B>(
    shared: &Mutex<Shared<I, B>>,
    peer: IpAddr,
    handed: &RefCell<Option<Ticket>>,
    request: &Request,
    response: Response,
) -> Result<Response, ErrorResponse> {
    let mut shared = lock(shared);
    let now = (shared.clock)();
    if shared.pair_fails.is_blocked(peer, now) {
        return Err(reject(StatusCode::TOO_MANY_REQUESTS, TOO_MANY));
    }
    let Some(code) = pairing_code_header(request) else {
        return Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED));
    };
    match shared.pairing.redeem(&code, now) {
        Ok(ticket) => {
            *handed.borrow_mut() = Some(ticket);
            Ok(response)
        }
        Err(_) => {
            shared.pair_fails.record(peer, now);
            Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED))
        }
    }
}

fn pairing_code_header(request: &Request) -> Option<PairingCode> {
    let value = request.headers().get(PAIR_HEADER)?;
    let text = value.to_str().ok()?;
    PairingCode::parse(text)
}

fn finish_pair<S: Read + Write>(socket: &mut WebSocket<S>, ticket: &Ticket) {
    let text = match serde_json::to_string(&serde_json::json!({ "ticket": ticket.as_wire() })) {
        Ok(text) => text,
        Err(_) => return,
    };
    if socket.send(Message::text(text)).is_err() {
        return;
    }
    let _ = socket.send(Message::Close(None));
}

fn bearer(request: &Request) -> Option<&str> {
    let value = request.headers().get(AUTHORIZATION)?;
    let text = value.to_str().ok()?;
    let token = text.strip_prefix("Bearer ")?;
    if token.is_empty() { None } else { Some(token) }
}

fn reject(status: StatusCode, body: &'static str) -> ErrorResponse {
    let mut response = ErrorResponse::new(Some(body.to_string()));
    *response.status_mut() = status;
    response
}

fn write_method(method: &str) -> bool {
    matches!(
        method,
        "send"
            | "permit.decide"
            | "threads.pin"
            | "threads.unpin"
            | "threads.rename"
            | "threads.settle"
            | "threads.unsettle"
            | "threads.snooze"
            | "threads.wake"
            | "threads.archive"
            | "threads.unarchive"
            | "threads.delete"
            | "threads.autoSettle"
            | "threads.undo"
            | "agent.start"
            | "agent.delegate"
            | "agent.resume"
            | "agent.send"
            | "agent.sendPrompt"
            | "agent.setPermissionMode"
            | "agent.answerInput"
            | "agent.setGoal"
            | "agent.compact"
            | "agent.revert"
            | "agent.setName"
            | "agent.clear"
            | "agent.approve"
            | "agent.stop"
            | "agent.interrupt"
            | "queue.enqueue"
            | "queue.edit"
            | "queue.remove"
            | "queue.moveUp"
            | "queue.moveDown"
            | "queue.sendNow"
            | "queue.hold"
            | "queue.resume"
            | "queue.holdAll"
            | "pending.enqueue"
            | "pending.flush"
            | "workspace.worktree"
            | "workspace.scratch"
            | "workspace.remove"
    )
}

fn on_text<I, B: Backend>(
    text: &str,
    shared: &Mutex<Shared<I, B>>,
    scope: TokenScope,
) -> RpcResponse {
    let request = match serde_json::from_str::<RpcRequest>(text) {
        Ok(request) => request,
        Err(_) => return crate::invalid_request(),
    };
    if write_method(&request.method) && !scope.allows_write() {
        return RpcResponse {
            id: request.id,
            body: None,
            error: Some("read only".into()),
        };
    }
    lock(shared).loopback.call(request)
}

fn send_response<S: Read + Write>(socket: &mut WebSocket<S>, response: &RpcResponse) -> bool {
    let encoded = match serde_json::to_string(response) {
        Ok(encoded) => encoded,
        Err(_) => return false,
    };
    socket.send(Message::text(encoded)).is_ok()
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{fixture_session, MemoryBackend};
    use crate::pairing::OsIssuer;
    use std::io::{Read, Write};
    use hisyocode_core::permit::DecideReq;
    use hisyocode_core::send::SendReq;
    use hisyocode_core::session::{AgentKind, Session, SessionId};
    use std::sync::atomic::AtomicU64;
    use tungstenite::client::IntoClientRequest;
    use tungstenite::http::header::HeaderValue;
    use tungstenite::HandshakeError;

    fn started() -> (Server<OsIssuer, MemoryBackend>, Arc<AtomicU64>) {
        started_with(MemoryBackend::new())
    }

    fn started_with(
        backend: MemoryBackend,
    ) -> (Server<OsIssuer, MemoryBackend>, Arc<AtomicU64>) {
        let secs = Arc::new(AtomicU64::new(1_700_000_000));
        let clock_secs = Arc::clone(&secs);
        let clock: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(move || {
            SystemTime::UNIX_EPOCH + Duration::from_secs(clock_secs.load(Ordering::SeqCst))
        });
        let server = match Server::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            OsIssuer,
            backend,
            clock,
        ) {
            Ok(server) => server,
            Err(_) => panic!("mismatch"),
        };
        (server, secs)
    }

    fn ticket_for(server: &Server<OsIssuer, MemoryBackend>) -> Ticket {
        let code = server.issue_code(Duration::from_secs(120));
        match server.redeem(&code) {
            Ok(ticket) => ticket,
            Err(_) => panic!("mismatch"),
        }
    }

    fn read_ticket_for(server: &Server<OsIssuer, MemoryBackend>) -> Ticket {
        let mut shared = lock(&server.shared);
        let now = (shared.clock)();
        shared.pairing.one_shot_ticket_for_test(now, TokenScope::Read)
    }

    fn bearer_header(ticket: &Ticket) -> HeaderValue {
        let mut text = String::from("Bearer ");
        text.push_str(ticket.as_wire());
        let mut value = match HeaderValue::from_str(&text) {
            Ok(value) => value,
            Err(_) => panic!("mismatch"),
        };
        value.set_sensitive(true);
        value
    }

    fn header_value(text: &str) -> HeaderValue {
        let mut value = match HeaderValue::from_str(text) {
            Ok(value) => value,
            Err(_) => panic!("mismatch"),
        };
        value.set_sensitive(true);
        value
    }

    fn code_text(code: &PairingCode) -> &str {
        match std::str::from_utf8(code.as_bytes()) {
            Ok(text) if !text.is_empty() => text,
            _ => panic!("mismatch"),
        }
    }

    fn pair_header(code: &PairingCode) -> HeaderValue {
        header_value(code_text(code))
    }

    fn dial(
        port: u16,
        path: &str,
        bearer: Option<HeaderValue>,
    ) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
        match dial_with(port, path, bearer, None) {
            Ok((socket, _)) => Ok(socket),
            Err(err) => Err(err),
        }
    }

    fn dial_with(
        port: u16,
        path: &str,
        bearer: Option<HeaderValue>,
        pairing: Option<HeaderValue>,
    ) -> Result<
        (
            WebSocket<TcpStream>,
            tungstenite::handshake::client::Response,
        ),
        tungstenite::Error,
    > {
        let url = format!("ws://127.0.0.1:{port}{path}");
        let mut request = match url.into_client_request() {
            Ok(request) => request,
            Err(_) => panic!("mismatch"),
        };
        if let Some(bearer) = bearer {
            request.headers_mut().insert(AUTHORIZATION, bearer);
        }
        if let Some(pairing) = pairing {
            request.headers_mut().insert(PAIR_HEADER, pairing);
        }
        let stream = match TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))) {
            Ok(stream) => stream,
            Err(_) => panic!("mismatch"),
        };
        if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
            || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
        {
            panic!("mismatch");
        }
        match tungstenite::client::client(request, stream) {
            Ok((socket, response)) => Ok((socket, response)),
            Err(HandshakeError::Failure(err)) => Err(err),
            Err(HandshakeError::Interrupted(_)) => panic!("mismatch"),
        }
    }

    fn dial_pair(
        port: u16,
        path: &str,
        code: Option<&str>,
    ) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
        let pairing = code.map(header_value);
        match dial_with(port, path, None, pairing) {
            Ok((socket, _)) => Ok(socket),
            Err(err) => Err(err),
        }
    }

    fn expect_reject(
        result: Result<WebSocket<TcpStream>, tungstenite::Error>,
        status: u16,
        body: &str,
        secret: Option<&str>,
    ) {
        let response = match result {
            Err(tungstenite::Error::Http(response)) => response,
            _ => panic!("mismatch"),
        };
        if response.status().as_u16() != status {
            panic!("mismatch");
        }
        {
            let got = match response.body() {
                Some(got) => got.as_slice(),
                None => panic!("mismatch"),
            };
            if got != body.as_bytes() {
                panic!("mismatch");
            }
            if let Some(secret) = secret {
                if secret.is_empty()
                    || got.windows(secret.len()).any(|window| window == secret.as_bytes())
                {
                    panic!("mismatch");
                }
            }
        }
        if let Some(secret) = secret {
            let rendered = format!("{response:?}");
            if rendered
                .as_bytes()
                .windows(secret.len())
                .any(|window| window == secret.as_bytes())
            {
                panic!("mismatch");
            }
        }
    }

    fn rejects_secret(rendered: &str, secret: &str) {
        if secret.is_empty()
            || rendered
                .as_bytes()
                .windows(secret.len())
                .any(|window| window == secret.as_bytes())
        {
            panic!("mismatch");
        }
    }

    fn take_pair(socket: &mut WebSocket<TcpStream>, code: &PairingCode) -> Ticket {
        let text = match socket.read() {
            Ok(Message::Text(text)) => text.as_str().to_string(),
            _ => panic!("mismatch"),
        };
        let parsed: serde_json::Value = match serde_json::from_str(&text) {
            Ok(value) => value,
            Err(_) => panic!("mismatch"),
        };
        let wire = match parsed.get("ticket").and_then(|item| item.as_str()) {
            Some(wire) if !wire.is_empty() => wire.to_string(),
            _ => panic!("mismatch"),
        };
        if parsed.as_object().map(|map| map.len()) != Some(1) {
            panic!("mismatch");
        }
        let again = match serde_json::to_string(&parsed) {
            Ok(again) => again,
            Err(_) => panic!("mismatch"),
        };
        if text != again {
            panic!("mismatch");
        }
        rejects_secret(&text, code_text(code));
        match socket.read() {
            Ok(Message::Close(_)) => {}
            _ => panic!("mismatch"),
        }
        let ticket = Ticket::from_text(wire);
        rejects_secret(&format!("{ticket:?}"), ticket.as_wire());
        rejects_secret(&format!("{ticket}"), ticket.as_wire());
        rejects_secret(&format!("{code:?}"), code_text(code));
        rejects_secret(&format!("{code}"), code_text(code));
        ticket
    }

    fn send_text(socket: &mut WebSocket<TcpStream>, text: &str) {
        if socket.send(Message::text(text)).is_err() {
            panic!("mismatch");
        }
    }

    fn read_response(socket: &mut WebSocket<TcpStream>) -> RpcResponse {
        match socket.read() {
            Ok(Message::Text(text)) => match serde_json::from_str(text.as_str()) {
                Ok(response) => response,
                Err(_) => panic!("mismatch"),
            },
            _ => panic!("mismatch"),
        }
    }

    fn frame(id: &str, method: &str, body: serde_json::Value) -> String {
        match serde_json::to_string(&serde_json::json!({
            "id": id,
            "method": method,
            "body": body,
        })) {
            Ok(text) => text,
            Err(_) => panic!("mismatch"),
        }
    }

    fn json_of(value: &impl serde::Serialize) -> serde_json::Value {
        match serde_json::to_value(value) {
            Ok(value) => value,
            Err(_) => panic!("mismatch"),
        }
    }

    fn sessions_of(response: &RpcResponse) -> Vec<Session> {
        match &response.body {
            Some(body) => match serde_json::from_value(body.clone()) {
                Ok(sessions) => sessions,
                Err(_) => panic!("mismatch"),
            },
            None => panic!("mismatch"),
        }
    }

    #[test]
    fn upgrade_lists_seeded_session_and_queues_send() {
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
        let (server, _) = started_with(backend);
        let ticket = ticket_for(&server);
        let mut socket = match dial(server.local_addr().port(), "/", Some(bearer_header(&ticket)))
        {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        send_text(
            &mut socket,
            r#"{"id":"list-1","method":"sessions.list","body":null}"#,
        );
        let listed = read_response(&mut socket);
        assert_eq!(listed.id, "list-1");
        assert_eq!(listed.error, None);
        let sessions = sessions_of(&listed);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, SessionId("s1".to_string()));
        assert_eq!(sessions[0].title.as_deref(), Some("Alpha"));
        assert_eq!(sessions[0].agent, AgentKind::Codex);
        let send_req = SendReq {
            runtime: "codex".to_string(),
            session_id: "s1".to_string(),
            cwd: "/work".to_string(),
            text: "hello".to_string(),
            mode: "queue".to_string(),
            client_id: String::new(),
        };
        send_text(
            &mut socket,
            &frame("send-1", "send", json_of(&send_req)),
        );
        let queued = read_response(&mut socket);
        assert_eq!(queued.id, "send-1");
        assert_eq!(queued.error, None);
        assert_eq!(
            queued.body,
            Some(serde_json::Value::String("queued".to_string()))
        );
    }

    #[test]
    fn read_scope_lists_and_rejects_send() {
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
        let (server, _) = started_with(backend);
        let ticket = read_ticket_for(&server);
        let mut socket = match dial(server.local_addr().port(), "/", Some(bearer_header(&ticket))) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        send_text(
            &mut socket,
            r#"{"id":"list-1","method":"sessions.list","body":null}"#,
        );
        let listed = read_response(&mut socket);
        assert_eq!(listed.id, "list-1");
        assert_eq!(listed.error, None);

        let send_req = SendReq {
            runtime: "codex".to_string(),
            session_id: "s1".to_string(),
            cwd: "/work".to_string(),
            text: "hello".to_string(),
            mode: "queue".to_string(),
            client_id: String::new(),
        };
        send_text(&mut socket, &frame("send-1", "send", json_of(&send_req)));
        let refused = read_response(&mut socket);
        assert_eq!(refused.id, "send-1");
        assert_eq!(refused.body, None);
        assert_eq!(refused.error.as_deref(), Some("read only"));
    }

    #[test]
    fn client_delegates_list_send_and_decide() {
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
        backend.insert_session(fixture_session("s2", "Beta", AgentKind::Claude));
        backend.set_send_result(Ok("from-memory".to_string()));
        backend.set_decide_result(Ok("from-decide".to_string()));
        let (server, _) = started_with(backend);
        let ticket = ticket_for(&server);
        let mut socket = match dial(server.local_addr().port(), "/", Some(bearer_header(&ticket)))
        {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };

        send_text(
            &mut socket,
            r#"{"id":"list-1","method":"sessions.list","body":null}"#,
        );
        let listed = read_response(&mut socket);
        assert_eq!(listed.id, "list-1");
        assert_eq!(listed.error, None);
        let sessions = sessions_of(&listed);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].id, SessionId("s1".to_string()));
        assert_eq!(sessions[0].title.as_deref(), Some("Alpha"));
        assert_eq!(sessions[0].agent, AgentKind::Codex);
        assert_eq!(sessions[1].id, SessionId("s2".to_string()));
        assert_eq!(sessions[1].title.as_deref(), Some("Beta"));
        assert_eq!(sessions[1].agent, AgentKind::Claude);

        let send_req = SendReq {
            runtime: "codex".to_string(),
            session_id: "s1".to_string(),
            cwd: "/work".to_string(),
            text: "hello".to_string(),
            mode: "queue".to_string(),
            client_id: "c1".to_string(),
        };
        send_text(
            &mut socket,
            &frame("send-1", "send", json_of(&send_req)),
        );
        let sent = read_response(&mut socket);
        assert_eq!(sent.id, "send-1");
        assert_eq!(sent.error, None);
        assert_eq!(
            sent.body,
            Some(serde_json::Value::String("from-memory".to_string()))
        );
        server.with_backend(|backend| {
            let recorded = backend.recorded_sends();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].runtime, "codex");
            assert_eq!(recorded[0].session_id, "s1");
            assert_eq!(recorded[0].cwd, "/work");
            assert_eq!(recorded[0].text, "hello");
            assert_eq!(recorded[0].mode, "queue");
            assert_eq!(recorded[0].client_id, "c1");
        });

        server.with_backend(|backend| backend.set_send_result(Err("backend-down".to_string())));
        send_text(
            &mut socket,
            &frame("send-2", "send", json_of(&send_req)),
        );
        let failed = read_response(&mut socket);
        assert_eq!(failed.id, "send-2");
        assert_eq!(failed.body, None);
        assert_eq!(failed.error.as_deref(), Some("backend-down"));

        let decide_req = DecideReq {
            runtime: "claude".to_string(),
            session_id: "s2".to_string(),
            cwd: "/work".to_string(),
            action: "deny".to_string(),
            call_id: "call-9".to_string(),
        };
        send_text(
            &mut socket,
            &frame("decide-1", "permit.decide", json_of(&decide_req)),
        );
        let decided = read_response(&mut socket);
        assert_eq!(decided.id, "decide-1");
        assert_eq!(decided.error, None);
        assert_eq!(
            decided.body,
            Some(serde_json::Value::String("from-decide".to_string()))
        );
        server.with_backend(|backend| {
            let recorded = backend.recorded_decides();
            assert_eq!(recorded.len(), 1);
            assert_eq!(recorded[0].runtime, "claude");
            assert_eq!(recorded[0].session_id, "s2");
            assert_eq!(recorded[0].cwd, "/work");
            assert_eq!(recorded[0].action, "deny");
            assert_eq!(recorded[0].call_id, "call-9");
        });

        let sends_before = server.with_backend(|backend| backend.recorded_sends().len());
        let decides_before = server.with_backend(|backend| backend.recorded_decides().len());
        send_text(
            &mut socket,
            &frame(
                "send-bad",
                "send",
                serde_json::json!({"sessionId": "s1", "text": "hello"}),
            ),
        );
        let bad_send = read_response(&mut socket);
        assert_eq!(bad_send.id, "send-bad");
        assert_eq!(bad_send.body, None);
        assert_eq!(bad_send.error.as_deref(), Some("invalid send"));
        send_text(
            &mut socket,
            &frame("decide-bad", "permit.decide", serde_json::json!(1)),
        );
        let bad_decide = read_response(&mut socket);
        assert_eq!(bad_decide.id, "decide-bad");
        assert_eq!(bad_decide.body, None);
        assert_eq!(bad_decide.error.as_deref(), Some("invalid decide"));
        server.with_backend(|backend| {
            assert_eq!(backend.recorded_sends().len(), sends_before);
            assert_eq!(backend.recorded_decides().len(), decides_before);
        });
    }

    #[test]
    fn second_upgrade_with_same_ticket_is_unauthorized() {
        let (server, _) = started();
        let ticket = ticket_for(&server);
        let port = server.local_addr().port();
        let socket = match dial(port, "/", Some(bearer_header(&ticket))) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        drop(socket);
        expect_reject(
            dial(port, "/", Some(bearer_header(&ticket))),
            401,
            UNAUTHORIZED,
            Some(ticket.as_wire()),
        );
    }

    #[test]
    fn expired_ticket_is_unauthorized_before_use() {
        let (server, secs) = started();
        let ticket = ticket_for(&server);
        secs.fetch_add(TICKET_TTL.as_secs() + 1, Ordering::SeqCst);
        expect_reject(
            dial(
                server.local_addr().port(),
                "/",
                Some(bearer_header(&ticket)),
            ),
            401,
            UNAUTHORIZED,
            Some(ticket.as_wire()),
        );
    }

    #[test]
    fn missing_and_unknown_bearer_are_unauthorized() {
        let (server, _) = started();
        let port = server.local_addr().port();
        expect_reject(dial(port, "/", None), 401, UNAUTHORIZED, None);
        let mut unknown = match HeaderValue::from_str("Bearer nope") {
            Ok(value) => value,
            Err(_) => panic!("mismatch"),
        };
        unknown.set_sensitive(true);
        expect_reject(
            dial(port, "/", Some(unknown)),
            401,
            UNAUTHORIZED,
            Some("nope"),
        );
    }

    #[test]
    fn query_string_is_rejected_and_ticket_stays_usable() {
        let (server, _) = started();
        let ticket = ticket_for(&server);
        let port = server.local_addr().port();
        expect_reject(
            dial(port, "/?k=x", Some(bearer_header(&ticket))),
            400,
            BAD_REQUEST,
            Some(ticket.as_wire()),
        );
        let mut socket = match dial(port, "/", Some(bearer_header(&ticket))) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        send_text(
            &mut socket,
            r#"{"id":"list-q","method":"sessions.list","body":null}"#,
        );
        let response = read_response(&mut socket);
        assert_eq!(response.id, "list-q");
        assert_eq!(response.error, None);
    }

    #[test]
    fn bind_refuses_unspecified_and_public_and_accepts_loopback() {
        let clock: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(SystemTime::now);
        match Server::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            OsIssuer,
            MemoryBackend::new(),
            Arc::clone(&clock),
        ) {
            Err(err) => assert_eq!(err, REFUSED_ADDRESS),
            Ok(_) => panic!("mismatch"),
        }
        match Server::bind(
            SocketAddr::from(([8, 8, 8, 8], 0)),
            OsIssuer,
            MemoryBackend::new(),
            Arc::clone(&clock),
        ) {
            Err(err) => assert_eq!(err, REFUSED_ADDRESS),
            Ok(_) => panic!("mismatch"),
        }
        match Server::bind(
            SocketAddr::from((std::net::Ipv6Addr::UNSPECIFIED, 0)),
            OsIssuer,
            MemoryBackend::new(),
            Arc::clone(&clock),
        ) {
            Err(err) => assert_eq!(err, REFUSED_ADDRESS),
            Ok(_) => panic!("mismatch"),
        }
        let server = match Server::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            OsIssuer,
            MemoryBackend::new(),
            clock,
        ) {
            Ok(server) => server,
            Err(_) => panic!("mismatch"),
        };
        assert!(server.local_addr().ip().is_loopback());
        assert_ne!(server.local_addr().port(), 0);
    }

    #[test]
    fn invalid_json_frame_returns_fixed_error() {
        let (server, _) = started();
        let ticket = ticket_for(&server);
        let mut socket = match dial(
            server.local_addr().port(),
            "/",
            Some(bearer_header(&ticket)),
        ) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        send_text(&mut socket, "not-json");
        let response = read_response(&mut socket);
        assert_eq!(response.id, "");
        assert_eq!(response.body, None);
        assert_eq!(response.error.as_deref(), Some("invalid request"));
    }

    #[test]
    fn pair_header_yields_ticket_that_upgrades_once() {
        let (server, _) = started();
        let code = server.issue_code(Duration::from_secs(120));
        let port = server.local_addr().port();
        let (mut paired, upgrade) = match dial_with(port, PAIR_PATH, None, Some(pair_header(&code)))
        {
            Ok(opened) => opened,
            Err(_) => panic!("mismatch"),
        };
        let upgrade_debug = format!("{upgrade:?}");
        rejects_secret(&upgrade_debug, code_text(&code));
        let ticket = take_pair(&mut paired, &code);
        rejects_secret(&upgrade_debug, ticket.as_wire());
        drop(paired);
        let socket = match dial(port, "/", Some(bearer_header(&ticket))) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        drop(socket);
        expect_reject(
            dial(port, "/", Some(bearer_header(&ticket))),
            401,
            UNAUTHORIZED,
            Some(ticket.as_wire()),
        );
    }

    #[test]
    fn pair_rejects_wrong_missing_and_query() {
        let (server, _) = started();
        let code = server.issue_code(Duration::from_secs(120));
        let port = server.local_addr().port();
        let wrong = "not-a-valid-pairing-code";
        expect_reject(
            dial_pair(port, PAIR_PATH, Some(wrong)),
            401,
            UNAUTHORIZED,
            Some(wrong),
        );
        expect_reject(dial_pair(port, PAIR_PATH, None), 401, UNAUTHORIZED, None);
        expect_reject(
            dial_pair(port, PAIR_PATH, Some("")),
            401,
            UNAUTHORIZED,
            None,
        );
        let mut query = String::from("/pair?code=");
        query.push_str(code_text(&code));
        expect_reject(
            dial_pair(port, &query, None),
            400,
            BAD_REQUEST,
            Some(code_text(&code)),
        );
        let mut paired = match dial_pair(port, PAIR_PATH, Some(code_text(&code))) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let _ticket = take_pair(&mut paired, &code);
    }

    #[test]
    fn pair_rejects_used_and_expired_code() {
        let (server, _) = started();
        let code = server.issue_code(Duration::from_secs(120));
        let port = server.local_addr().port();
        let mut paired = match dial_pair(port, PAIR_PATH, Some(code_text(&code))) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let _ticket = take_pair(&mut paired, &code);
        drop(paired);
        expect_reject(
            dial_pair(port, PAIR_PATH, Some(code_text(&code))),
            401,
            UNAUTHORIZED,
            Some(code_text(&code)),
        );

        let (server, secs) = started();
        let code = server.issue_code(Duration::from_secs(30));
        secs.fetch_add(31, Ordering::SeqCst);
        expect_reject(
            dial_pair(
                server.local_addr().port(),
                PAIR_PATH,
                Some(code_text(&code)),
            ),
            401,
            UNAUTHORIZED,
            Some(code_text(&code)),
        );
    }

    #[test]
    fn pair_throttle_blocks_until_window_passes() {
        let (server, secs) = started();
        let port = server.local_addr().port();
        let wrong = "not-a-valid-pairing-code";
        for _ in 0..PAIR_FAIL_LIMIT {
            expect_reject(
                dial_pair(port, PAIR_PATH, Some(wrong)),
                401,
                UNAUTHORIZED,
                Some(wrong),
            );
        }
        let code = server.issue_code(Duration::from_secs(120));
        expect_reject(
            dial_pair(port, PAIR_PATH, Some(code_text(&code))),
            429,
            TOO_MANY,
            Some(code_text(&code)),
        );
        secs.fetch_add(PAIR_FAIL_WINDOW.as_secs() + 1, Ordering::SeqCst);
        let mut paired = match dial_pair(port, PAIR_PATH, Some(code_text(&code))) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let ticket = take_pair(&mut paired, &code);
        let socket = match dial(port, "/", Some(bearer_header(&ticket))) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        drop(socket);
    }

    #[test]
    fn pair_responses_do_not_debug_secrets() {
        let (server, _) = started();
        let code = server.issue_code(Duration::from_secs(120));
        let port = server.local_addr().port();
        let wrong = "not-a-valid-pairing-code";
        let failed = dial_pair(port, PAIR_PATH, Some(wrong));
        let rendered = match &failed {
            Err(err) => format!("{err:?}{err}"),
            Ok(_) => panic!("mismatch"),
        };
        rejects_secret(&rendered, wrong);
        expect_reject(failed, 401, UNAUTHORIZED, Some(wrong));

        let (mut paired, upgrade) = match dial_with(port, PAIR_PATH, None, Some(pair_header(&code)))
        {
            Ok(opened) => opened,
            Err(_) => panic!("mismatch"),
        };
        let upgrade_debug = format!("{upgrade:?}");
        let ticket = take_pair(&mut paired, &code);
        rejects_secret(&upgrade_debug, code_text(&code));
        rejects_secret(&upgrade_debug, ticket.as_wire());
        rejects_secret(&format!("{code:?}{code}"), code_text(&code));
        rejects_secret(&format!("{ticket:?}{ticket}"), ticket.as_wire());
    }


    fn http_exchange(port: u16, raw: &str) -> (u16, Vec<u8>) {
        let mut stream = match TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))) {
            Ok(stream) => stream,
            Err(_) => panic!("mismatch"),
        };
        if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
            || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
        {
            panic!("mismatch");
        }
        if stream.write_all(raw.as_bytes()).is_err() || stream.flush().is_err() {
            panic!("mismatch");
        }
        let mut buf = Vec::new();
        match stream.read_to_end(&mut buf) {
            Ok(_) => {}
            Err(err) if err.kind() == ErrorKind::WouldBlock || err.kind() == ErrorKind::TimedOut => {}
            Err(_) => panic!("mismatch"),
        }
        let split = match buf.windows(4).position(|window| window == b"\r\n\r\n") {
            Some(split) => split,
            None => panic!("mismatch: {buf:?}"),
        };
        let head = std::str::from_utf8(&buf[..split]).unwrap_or_else(|_| panic!("mismatch"));
        let status: u16 = match head.split_whitespace().nth(1) {
            Some(status) => status.parse().unwrap_or_else(|_| panic!("mismatch")),
            None => panic!("mismatch"),
        };
        (status, buf[split + 4..].to_vec())
    }

    fn http_pair(port: u16, code: &PairingCode, scope: &str) -> (u16, serde_json::Value) {
        let raw = format!(
            "GET /pair HTTP/1.1\r\nHost: 127.0.0.1\r\n{PAIR_HEADER}: {}\r\n{SCOPE_HEADER}: {scope}\r\n\r\n",
            code_text(code)
        );
        let (status, body) = http_exchange(port, &raw);
        let value: serde_json::Value = match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => panic!("mismatch status={status} body={}", String::from_utf8_lossy(&body)),
        };
        (status, value)
    }

    fn http_mcp(port: u16, ticket: &str, rpc: &str) -> (u16, serde_json::Value) {
        let raw = format!(
            "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {ticket}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{rpc}",
            rpc.len()
        );
        let (status, body) = http_exchange(port, &raw);
        if status == 202 && body.is_empty() {
            return (status, serde_json::Value::Null);
        }
        let value: serde_json::Value = match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => panic!("mismatch status={status} body={}", String::from_utf8_lossy(&body)),
        };
        (status, value)
    }

    #[test]
    fn http_pair_requires_explicit_scope() {
        let (server, _) = started();
        let port = server.local_addr().port();
        let code = server.issue_code(Duration::from_secs(120));
        let raw = format!(
            "GET /pair HTTP/1.1\r\nHost: 127.0.0.1\r\n{PAIR_HEADER}: {}\r\n\r\n",
            code_text(&code)
        );
        let (status, body) = http_exchange(port, &raw);
        assert_eq!(status, 400);
        assert_eq!(body, br#"{"error":"bad request"}"#);
    }

    #[test]
    fn http_mcp_read_token_lists_and_rejects_write() {
        use crate::mcp_auth::Scope;
        let (server, _) = started();
        let port = server.local_addr().port();
        let shared = lock(&server.shared);
        let ticket = shared.mcp_auth.issue_bearer("test", Scope::Read, (shared.clock)()).unwrap();
        drop(shared);
        let (status, listed) = http_mcp(port, &ticket, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        assert_eq!(status, 200);
        assert_eq!(listed["result"]["tools"].as_array().unwrap().len(), 5);
        let (status, denied) = http_mcp(port, &ticket,
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"hisyocode_thread_send","arguments":{}}}"#);
        assert_eq!(status, 200);
        assert_eq!(denied["result"]["isError"], true);
    }

    #[test]
    fn http_ticket_cannot_upgrade_websocket_and_ws_ticket_cannot_call_mcp() {
        let (server, _) = started();
        let port = server.local_addr().port();
        let code = server.issue_code(Duration::from_secs(120));
        let (status, pair) = http_pair(port, &code, "write");
        assert_eq!(status, 200);
        let http_ticket = pair["ticket"].as_str().expect("ticket").to_string();
        let header = match HeaderValue::from_str(&format!("Bearer {http_ticket}")) {
            Ok(header) => header,
            Err(_) => panic!("mismatch"),
        };
        expect_reject(dial(port, "/", Some(header)), 401, UNAUTHORIZED, Some(&http_ticket));

        let ws_ticket = ticket_for(&server);
        let (status, body) = http_mcp(
            port,
            ws_ticket.as_wire(),
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
        );
        assert_eq!(status, 401);
        assert_eq!(body, serde_json::json!({"error":"unauthorized"}));
    }

    #[test]
    fn http_mcp_rejects_query_and_get() {
        let (server, _) = started();
        let port = server.local_addr().port();
        let shared = lock(&server.shared);
        let token = shared.mcp_auth.issue_bearer("test", crate::mcp_auth::Scope::Read, (shared.clock)()).unwrap();
        drop(shared);
        let get = |path| http_exchange(port, &format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
        )).0;
        assert_eq!(get("/mcp?k=1"), 400);
        assert_eq!(get("/mcp"), 405);
    }

    #[test]
    fn tailnet_addresses_are_allowed() {
        assert!(address_allowed(SocketAddr::from(([100, 64, 0, 1], 17475))));
        assert!(address_allowed(SocketAddr::from(([100, 127, 255, 254], 17475))));
        assert!(!address_allowed(SocketAddr::from(([100, 63, 0, 1], 17475))));
        assert!(!address_allowed(SocketAddr::from(([100, 128, 0, 1], 17475))));
    }

    #[test]
    fn linked_project_git_reads_and_switches_the_host_checkout() {
        use hisyocode_core::agent::Supervisor;
        use hisyocode_core::project_git::{PatchUpdate, Refresh, UntrackedPatch};
        use serde_json::{json, Value};

        let _home = crate::backend::IsolatedHome::new();
        let repo = hisyocode_core::sys::home_dir().join("checkout");
        let cwd = repo.join("work");
        std::fs::create_dir_all(&cwd).unwrap();
        let git = |args: &[&str]| {
            let output = hisyocode_core::sys::cmd("git").current_dir(&repo).args(args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            String::from_utf8(output.stdout).unwrap().trim().to_owned()
        };
        git(&["init", "-b", "main"]);
        let tracked = repo.join("tracked.txt");
        std::fs::write(&tracked, "original\n").unwrap();
        git(&["add", "tracked.txt"]);
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.invalid", "commit", "-m", "initial"]);
        std::fs::write(&tracked, "staged\n").unwrap();
        git(&["add", "tracked.txt"]);
        std::fs::write(&tracked, "staged\nunstaged\n").unwrap();
        std::fs::write(cwd.join("new.txt"), "new\n").unwrap();

        let (_, token) = hisyocode_core::links::issue("git test").unwrap();
        let (server, _) = started_with(MemoryBackend::with_supervisor(Supervisor::new(Vec::new())));
        let port = server.local_addr().port();
        let project = crate::agent_rpc::RemoteDirectory { cwd: cwd.clone(), location: Default::default() };
        let exchange = |token: &str, mut body: Value| {
            body["project"] = json!(project);
            let rpc = json!({"id": "git", "method": "agent.projectGit", "body": body}).to_string();
            http_exchange(port, &format!(
                "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{rpc}",
                rpc.len()
            ))
        };
        let call = |body| {
            let (status, response) = exchange(&token, body);
            assert_eq!(status, 200);
            serde_json::from_slice::<RpcResponse>(&response).unwrap()
        };
        let refresh = json!({"op": "refresh", "diff": true, "patches": []});
        assert_eq!(exchange("invalid-token", refresh.clone()).0, 401);
        let state: Refresh = serde_json::from_value(call(refresh).body.unwrap()).unwrap();
        assert_eq!(state.branches.current.as_deref(), Some("main"));
        assert_eq!(state.branches.changed, 2);
        let diff = state.diff.unwrap().unwrap();
        let file = diff.files.iter().find(|file| !file.untracked).unwrap();
        assert_eq!((file.added, file.removed), (2, 1));
        assert!(file.hunks.iter().flat_map(|hunk| &hunk.lines).any(|line| line.text == "unstaged"));
        let path = &diff.files.iter().find(|file| file.untracked).unwrap().path;
        let patch: UntrackedPatch = serde_json::from_value(call(json!({"op": "patch", "path": path})).body.unwrap()).unwrap();
        assert_eq!(patch.result.unwrap().added, 1);
        assert!(call(json!({"op": "patch", "path": "../outside"})).error.is_some());
        std::fs::write(cwd.join("new.txt"), "edited\nnew\n").unwrap();
        let state: Refresh = serde_json::from_value(call(json!({
            "op": "refresh", "diff": true, "patches": [{"path": path, "open": true, "version": patch.version}],
        })).body.unwrap()).unwrap();
        let mut updates = state.diff.unwrap().unwrap().patches.into_iter();
        let Some(PatchUpdate::Loaded(patch)) = updates.next() else { panic!("open patch not refreshed") };
        assert_eq!(patch.result.unwrap().added, 2);

        assert_eq!(call(json!({"op": "switch", "name": "feature", "create": true})).error, None);
        assert_eq!(git(&["branch", "--show-current"]), "feature");
        assert_eq!(call(json!({"op": "switch", "name": "main", "create": false})).error, None);
        assert_eq!(git(&["branch", "--show-current"]), "main");
        assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "staged\nunstaged\n");
    }

    #[cfg(unix)]
    #[test]
    fn linked_project_terminal_streams_pty_and_closes_the_shell() {
        use hisyocode_core::terminal::ShellIo;
        use crate::terminal_tunnel::{RemoteShell, PATH};

        let _home = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        // Opening a shell in the isolated home must not launch zsh's first-run menu.
        std::fs::write(home.join(".zshrc"), "").unwrap();
        let cwd = home.join("remote cwd");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        let (_, token) = hisyocode_core::links::issue("terminal test").unwrap();
        let (server, _) = started();
        let addr = server.local_addr();
        expect_reject(dial(addr.port(), PATH, None), 401, r#"{"error":"unauthorized"}"#, None);
        let open = || {
            let tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            tcp.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
            let project = crate::agent_rpc::RemoteDirectory { cwd: cwd.clone(), location: Default::default() };
            let (shell, title) = RemoteShell::connect(tcp, &addr.to_string(), &token, &project).unwrap();
            assert!(!title.is_empty());
            crate::port_tunnel::prepare_tcp(shell.stream()).unwrap();
            shell
        };
        let mut shell = open();
        shell.resize(101, 37).unwrap();
        shell.write(b"pwd; stty size; sh -c 'echo shell_pid=$PPID'\r").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        let pid = loop {
            output.extend(shell.read().unwrap());
            let text = String::from_utf8_lossy(&output);
            let lines = text.split("\r\n");
            if let Some(pid) = lines.clone().find_map(|line| line.strip_prefix("shell_pid="))
                .and_then(|pid| pid.parse::<u32>().ok())
            {
                assert!(lines.clone().any(|line| line == "37 101"), "{text:?}");
                assert!(lines.clone().any(|line| line == cwd.to_string_lossy()), "{text:?}");
                break pid.to_string();
            }
            assert!(std::time::Instant::now() < deadline, "{text:?}");
        };
        shell.close().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while hisyocode_core::sys::cmd("kill").args(["-0", &pid]).output().unwrap().status.success() {
            assert!(std::time::Instant::now() < deadline, "remote shell still running");
            thread::sleep(Duration::from_millis(15));
        }

        let mut shell = open();
        shell.write(b"echo terminal-finished; exit\r").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut output = Vec::new();
        loop {
            match shell.read() {
                Ok(bytes) => output.extend(bytes),
                Err(error) => {
                    assert_eq!(error, "端末を終了しました");
                    let output = String::from_utf8_lossy(&output);
                    assert!(output.split("\r\n").any(|line| line == "terminal-finished"), "{output:?}");
                    break;
                }
            }
            assert!(std::time::Instant::now() < deadline);
        }

        let mut shell = open();
        drop(server);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Err(error) = shell.read() {
                assert_eq!(error, "接続が切れました");
                break;
            }
            assert!(std::time::Instant::now() < deadline);
        }
    }

    #[test]
    fn http_link_token_survives_server_restart_and_revoke_on_rpc() {
        let _home = crate::backend::IsolatedHome::new();
        let supervisor = hisyocode_core::agent::Supervisor::new(vec![Arc::new(hisyocode_core::agent::FakeAdapter::new(hisyocode_core::agent::FakeScript::new("remote-link-test")))]);
        let (server, _) = started_with(MemoryBackend::with_supervisor(supervisor));
        let port = server.local_addr().port();
        let code = server.issue_code(Duration::from_secs(120));
        let raw = format!("GET /pair HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n{PAIR_HEADER}: {}\r\n{SCOPE_HEADER}: link\r\n{LINK_NAME_HEADER}: laptop A\r\nConnection: close\r\n\r\n", code_text(&code));
        let (status, body) = http_exchange(port, &raw);
        assert_eq!(status, 200);
        let paired: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(paired["scope"], "link");
        assert!(paired.get("expiresAtMs").is_none());
        let token = paired["ticket"].as_str().unwrap().to_string();
        drop(server);

        let supervisor = hisyocode_core::agent::Supervisor::new(vec![Arc::new(hisyocode_core::agent::FakeAdapter::new(hisyocode_core::agent::FakeScript::new("remote-link-test")))]);
        let (restarted, _) = started_with(MemoryBackend::with_supervisor(supervisor));
        let port = restarted.local_addr().port();
        let rpc = r#"{"id":"1","method":"agent.list","body":{}}"#;
        let call = |path| http_exchange(port, &format!(
            "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{rpc}",
            rpc.len()
        ));
        let (status, listed) = call("/rpc");
        assert_eq!(status, 200);
        let response: RpcResponse = serde_json::from_slice(&listed).unwrap();
        assert_eq!(response.body, Some(serde_json::json!([])));
        let relay_tool = |scope: &str| {
            let body = serde_json::json!({"id":"2","method":"mcp.call","body":{"scope":scope,
                "tool":"thread_launch","arguments":{"folder":hisyocode_core::sys::home_dir(),
                "provider":"fake","prompt":"fake QA action"}}}).to_string();
            let (status, response) = http_exchange(port, &format!(
                "POST /rpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}", body.len()
            ));
            assert_eq!(status, 200);
            serde_json::from_slice::<RpcResponse>(&response).unwrap()
        };
        assert!(relay_tool("read").error.is_some());
        let started = relay_tool("supervised").body.unwrap();
        assert!(started["thread_id"].as_str().unwrap().starts_with("h-"));
        assert_eq!(call("/mcp").0, 401);
        let link = hisyocode_core::links::list().unwrap().into_iter().find(|row| row.name == "laptop A").unwrap();
        hisyocode_core::links::revoke(&link.id).unwrap();
        assert_eq!(call("/rpc").0, 401);
    }
}
