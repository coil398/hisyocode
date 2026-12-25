use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime};

use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::header::AUTHORIZATION;
use tungstenite::http::StatusCode;
use tungstenite::{accept_hdr, Message, WebSocket};

use crate::backend::Backend;
use crate::http::{self, HttpRequest};
use crate::link_identity::{UsedNonces, AUTH_SCHEME};
use crate::pairing::{Issuer, OsIssuer, Pairing, PairingCode, RedeemError, Ticket, TokenScope};
use crate::phone_auth::DeviceKind;
use crate::phone_rpc::Phone;
use crate::{Loopback, RpcRequest, RpcResponse};

const TICKET_TTL: Duration = Duration::from_secs(30);
const PHONE_INVITE_TTL: Duration = Duration::from_secs(120);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const ACCEPT_WAIT: Duration = Duration::from_millis(200);
const PHONE_LIST_WAIT: Duration = Duration::from_millis(250);
const PHONE_READ_WAIT: Duration = Duration::from_secs(3);
const PHONE_WRITE_WAIT: Duration = Duration::from_secs(8);
const PHONE_LIST_LOADING: &str = "スレッド一覧を読み込み中";
const BACKEND_BUSY: &str = "PC が処理中です";
const BACKEND_UNAVAILABLE: &str = "PC に接続できません";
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
pub(crate) const PAIR_FAIL_LIMIT: u8 = 5;
const PAIR_FAIL_WINDOW: Duration = Duration::from_secs(60);
const PAIR_FAIL_CAP: usize = 1024;

struct FailWindow {
    started: SystemTime,
    count: u8,
}

#[derive(Default)]
pub(crate) struct PairFails {
    by_ip: HashMap<IpAddr, FailWindow>,
    order: VecDeque<IpAddr>,
    in_flight: HashMap<IpAddr, u8>,
}

impl PairFails {
    pub(crate) fn is_blocked(&mut self, ip: IpAddr, now: SystemTime) -> bool {
        self.prune(now);
        match self.by_ip.get(&ip) {
            Some(window) => window.count >= PAIR_FAIL_LIMIT,
            None => false,
        }
    }

    pub(crate) fn record(&mut self, ip: IpAddr, now: SystemTime) {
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

    pub(crate) fn reserve(&mut self, ip: IpAddr, now: SystemTime) -> bool {
        self.prune(now);
        let count = self.by_ip.get(&ip).map_or(0, |window| window.count);
        let in_flight = self.in_flight.get(&ip).copied().unwrap_or_default();
        if count.saturating_add(in_flight) >= PAIR_FAIL_LIMIT {
            return false;
        }
        self.in_flight.insert(ip, in_flight + 1);
        true
    }

    pub(crate) fn release(&mut self, ip: IpAddr) {
        if let Some(count) = self.in_flight.get_mut(&ip) {
            *count -= 1;
            if *count == 0 {
                self.in_flight.remove(&ip);
            }
        }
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
    pair: Mutex<PairState<I>>,
    guest_fails: Mutex<PairFails>,
    link_nonces: UsedNonces,
    desktop_link: Option<hisyocode_core::links::Link>,
    desktop_work: Arc<Mutex<DesktopWork>>,
    automation_rate: Mutex<crate::automation_http::IngressRate>,
    rpc: mpsc::SyncSender<Job<B>>,
    phone_list: Arc<(Mutex<PhoneList>, Condvar)>,
    phone_sidebar: Option<crate::phone_sidebar::PhoneSidebar>,
    phone_home: Option<PathBuf>,
    phone_images: crate::phone_images::PhoneImages,
    supervisor: Option<hisyocode_core::agent::Supervisor>,
    remotes: Option<crate::mcp::RemoteCall>,
    clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    mcp_auth: crate::mcp_auth::Authorization,
    phone_invite: PhoneInviteSlot,
    phone_moves: Mutex<Vec<PhoneMove>>,
}

/// A paired phone moving from the HTTP address to the HTTPS one. The code works once.
struct PhoneMove {
    code: PairingCode,
    device_id: String,
    expires: Instant,
}

#[derive(Default)]
struct DesktopWork {
    requests: usize,
    shutdown_requested: bool,
}

struct DesktopRequest(Arc<Mutex<DesktopWork>>);

impl Drop for DesktopRequest {
    fn drop(&mut self) {
        lock(&self.0).requests -= 1;
    }
}

struct PairState<I> {
    pairing: Pairing<I>,
    pair_fails: PairFails,
}

// The worker owns the backend and all mutable phone state. Session walks, git
// and provider calls run here without a lock around the backend.
type Job<B> = Box<dyn FnOnce(&mut Loopback<B>, &mut Phone) + Send>;

#[derive(Default)]
struct PhoneList {
    response: Option<Arc<RpcResponse>>,
    refreshing: bool,
}

impl<I, B> Shared<I, B> {
    fn desktop_request(&self, stop: &AtomicBool) -> Result<Option<DesktopRequest>, ()> {
        if self.desktop_link.is_none() {
            return Ok(None);
        }
        let mut work = lock(&self.desktop_work);
        if stop.load(Ordering::SeqCst) {
            return Err(());
        }
        work.requests += 1;
        Ok(Some(DesktopRequest(Arc::clone(&self.desktop_work))))
    }

    fn request_desktop_shutdown(&self, id: String, link_id: Option<&str>) -> RpcResponse {
        let Some(link) = &self.desktop_link else {
            return crate::fail(id, "desktop background only");
        };
        if link_id != Some(link.id.as_str()) {
            return crate::fail(id, UNAUTHORIZED);
        }
        let mut work = lock(&self.desktop_work);
        if !work.shutdown_requested {
            hisyocode_core::dlog::kv("desktop_background.shutdown_requested", &[]);
            work.shutdown_requested = true;
        }
        crate::json_ok(id, serde_json::json!({"ok": true}))
    }

    fn call<R: Send + 'static>(
        &self,
        work: impl FnOnce(&mut Loopback<B>, &mut Phone) -> R + Send + 'static,
    ) -> Option<R> {
        let (reply, result) = mpsc::channel();
        self.rpc.send(Box::new(move |backend, phone| {
            let _ = reply.send(work(backend, phone));
        })).ok()?;
        result.recv().ok()
    }
}

type PhoneInviteSlot = Arc<Mutex<Option<PhoneInvite>>>;

#[derive(Default, PartialEq, Eq)]
enum InviteStatus {
    #[default]
    Open,
    Enrolling,
    Paired,
}

#[derive(Clone)]
pub struct PhoneInvite {
    code: PairingCode,
    expires: Instant,
    status: Arc<Mutex<InviteStatus>>,
}

impl PhoneInvite {
    pub fn url(&self, origin: &str) -> String {
        let code = std::str::from_utf8(self.code.as_bytes()).expect("OS pairing code");
        format!("{origin}/#k={code}")
    }

    pub fn expired(&self, now: std::time::Instant) -> bool {
        now >= self.expires
    }

    pub fn paired(&self) -> bool {
        *lock(&self.status) == InviteStatus::Paired
    }
}

/// Loopback or LAN WebSocket transport. Credentials are sent in the Authorization header.
/// `GET /pair` reads `X-Hisyocode-Pairing-Code`, sends one ticket text frame, then closes.
pub struct Server<I, B> {
    local_addr: SocketAddr,
    stop: Arc<AtomicBool>,
    shared: Arc<Shared<I, B>>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
    listeners: Vec<(SocketAddr, JoinHandle<()>)>,
    worker: Option<JoinHandle<()>>,
    phone_invite: PhoneInviteSlot,
}

impl<I, B> Server<I, B> {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub(crate) fn stop_desktop_when_idle(&self) -> bool {
        if self.shared.desktop_link.is_none() {
            return false;
        }
        let work = lock(&self.shared.desktop_work);
        if !work.shutdown_requested || work.requests != 0
            || self.shared.supervisor.as_ref().is_some_and(|sup| sup.has_active_work())
        {
            return false;
        }
        // Commit the transport shutdown while no accepted request is in flight.
        self.stop.store(true, Ordering::SeqCst);
        true
    }

    #[cfg(test)]
    pub(crate) fn with_backend<R: Send + 'static>(
        &self,
        f: impl FnOnce(&mut B) -> R + Send + 'static,
    ) -> R {
        self.shared.call(|loopback, _| f(loopback.backend_mut())).unwrap()
    }

    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        for (addr, handle) in self.listeners.drain(..) {
            let _ = TcpStream::connect_timeout(&addr, ACCEPT_WAIT);
            let _ = handle.join();
        }
        let handles = lock(&self.conns).drain(..).collect::<Vec<_>>();
        for handle in handles {
            let _ = handle.join();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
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
        Self::bind_with_links(addr, issuer, backend, clock, mcp_auth, None)
    }

    pub fn bind_with_links(
        addr: SocketAddr, issuer: I, backend: B,
        clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
        mcp_auth: crate::mcp_auth::Authorization,
        desktop_link: Option<hisyocode_core::links::Link>,
    ) -> Result<Self, &'static str> {
        if !address_allowed(addr) || (desktop_link.is_some() && !addr.ip().is_loopback()) {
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
        let phone_invite = PhoneInviteSlot::default();
        let (rpc, jobs) = mpsc::sync_channel::<Job<B>>(1);
        if desktop_link.is_some() {
            if let Some(supervisor) = backend.supervisor() {
                supervisor.enable_subscription_journal();
            }
        }
        let shared = Arc::new(Shared {
            pair: Mutex::new(PairState {
                pairing: Pairing::new(issuer, TICKET_TTL),
                pair_fails: PairFails::default(),
            }),
            guest_fails: Mutex::default(),
            link_nonces: UsedNonces::default(),
            desktop_link,
            desktop_work: Arc::default(),
            automation_rate: Mutex::default(),
            rpc,
            phone_list: Arc::default(),
            phone_sidebar: backend.phone_sidebar(),
            phone_home: backend.phone_home(),
            phone_images: crate::phone_images::PhoneImages::default(),
            supervisor: backend.supervisor().map(|supervisor| supervisor.handle()),
            remotes: backend.mcp_remotes(),
            clock,
            mcp_auth,
            phone_invite: phone_invite.clone(),
            phone_moves: Mutex::default(),
        });
        let worker = thread::spawn({
            let stop = stop.clone();
            let images = shared.phone_images.clone();
            move || {
                let mut phone = Phone::load(backend.phone_home().as_deref());
                phone.images = images;
                let mut loopback = Loopback::new(backend);
                while !stop.load(Ordering::Relaxed) {
                    match jobs.recv_timeout(ACCEPT_WAIT) {
                        Ok(job) => job(&mut loopback, &mut phone),
                        Err(mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            }
        });
        let mut server = Self {
            local_addr,
            stop,
            shared,
            conns: Arc::default(),
            listeners: Vec::new(),
            worker: Some(worker),
            phone_invite,
        };
        server.listen(listener, local_addr);
        Ok(server)
    }

    fn listen(&mut self, listener: TcpListener, addr: SocketAddr) {
        let stop = self.stop.clone();
        let shared = self.shared.clone();
        let conns = self.conns.clone();
        let accept = thread::spawn(move || accept_loop(listener, stop, shared, conns));
        self.listeners.push((addr, accept));
    }

    pub(crate) fn listen_on_loopback(&mut self) -> std::io::Result<()> {
        let addr = SocketAddr::from(([127, 0, 0, 1], self.local_addr.port()));
        if self.local_addr != addr {
            self.listen(TcpListener::bind(addr)?, addr);
        }
        Ok(())
    }

    pub fn has_v4_loopback(&self) -> bool {
        self.listeners.iter().any(|(addr, _)| addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST))
    }

    pub fn issue_code(&self, ttl: Duration) -> PairingCode {
        lock(&self.shared.pair).pairing.issue((self.shared.clock)(), ttl)
    }

    pub fn redeem(&self, code: &PairingCode) -> Result<Ticket, RedeemError> {
        lock(&self.shared.pair).pairing.redeem(code, (self.shared.clock)())
    }

    pub(crate) fn phone_tick(&self) -> (Vec<crate::phone_push::Notice>, crate::phone_push::ActivityStates) {
        let Ok(_request) = self.shared.desktop_request(&self.stop) else {
            return Default::default();
        };
        self.shared.call(|loopback, phone| {
            let notices = phone.tick(&mut loopback.backend);
            (notices, std::mem::take(&mut phone.activities))
        }).unwrap_or_default()
    }

    pub fn relay_claimer(&self) -> RelayClaimer<I, B> {
        RelayClaimer {
            shared: Arc::clone(&self.shared),
            phone_invite: self.phone_invite.clone(),
        }
    }
}

pub struct RelayClaimer<I, B> {
    shared: Arc<Shared<I, B>>,
    phone_invite: PhoneInviteSlot,
}

impl<I, B> Clone for RelayClaimer<I, B> {
    fn clone(&self) -> Self {
        Self {
            shared: Arc::clone(&self.shared),
            phone_invite: self.phone_invite.clone(),
        }
    }
}

impl<I: Issuer, B> RelayClaimer<I, B> {
    pub fn issue_phone_invite(&self) -> PhoneInvite {
        let invite = PhoneInvite {
            code: OsIssuer.code(),
            expires: Instant::now() + PHONE_INVITE_TTL,
            status: Arc::default(),
        };
        *lock(&self.phone_invite) = Some(invite.clone());
        invite
    }

    pub fn issue_share_ticket(&self) -> String {
        let mut pair = lock(&self.shared.pair);
        let now = (self.shared.clock)();
        let code = pair.pairing.issue(now, TICKET_TTL);
        pair.pairing.redeem_access(&code, now, TokenScope::Write, ACCESS_TTL)
            .expect("new code").as_wire().to_owned()
    }

    pub fn check_open(&self, code: &PairingCode) -> Result<(), RedeemError> {
        lock(&self.shared.pair).pairing.check_open(code, (self.shared.clock)())
    }

    pub fn claim(&self, code: &PairingCode) -> Result<(), RedeemError> {
        lock(&self.shared.pair).pairing.claim_for_relay(code, (self.shared.clock)())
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
    shared: Arc<Shared<I, B>>,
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

fn session<I, B>(stream: TcpStream, peer: IpAddr, shared: Arc<Shared<I, B>>, stop: &AtomicBool)
where
    I: Issuer,
    B: Backend + 'static,
{
    let mut stream = stream;
    let mut request = match http::read_request(&mut stream) {
        Ok(request) => request,
        Err(crate::automation_http::TOO_LARGE) => {
            let _ = http::write_response(&mut stream, 413, "Payload Too Large", "application/json", b"{}");
            return;
        }
        Err(_) => return,
    };
    // Keep the guard through the HTTP response, including direct RPCs on this connection.
    let Ok(request_guard) = shared.desktop_request(stop) else { return };
    if crate::automation_http::handles(&request.path) {
        crate::automation_http::serve(&mut stream, &request, shared.phone_home.as_deref(),
            &shared.automation_rate, crate::guest_web::rate_limit_peer(peer, &request), (shared.clock)());
        return;
    }
    if crate::guest_web::handles(&request.path) {
        crate::guest_web::serve(&mut stream, &request, shared.phone_home.as_deref(),
            crate::guest_web::rate_limit_peer(peer, &request), &shared.guest_fails, || (shared.clock)(), |link| {
                shared.call(move |loopback, _| crate::guest_web::thread(&loopback.backend, &link))
                    .ok_or_else(|| BACKEND_UNAVAILABLE.to_owned())?
            });
        return;
    }
    let protected = request.is_websocket_upgrade() || request.path == PAIR_PATH
        || request.path == "/rpc" || request.path.starts_with("/phone")
        || crate::mcp_http::handles(&request.path);
    if protected {
        use hisyocode_core::guest_links::is_guest_credential;
        let guest_cookie = request.header("cookie").is_some_and(|cookies| {
            cookies.split(';').filter_map(|cookie| cookie.trim().split_once('='))
                .any(|(_, token)| is_guest_credential(token))
        });
        let bearer = request.header("authorization")
            .and_then(|value| value.split_once(' '))
            .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
            .map(|(_, token)| token);
        let guest_bearer = bearer.is_some_and(is_guest_credential);
        if guest_cookie || guest_bearer {
            crate::guest_web::unauthorized(&mut stream);
            return;
        }
    }
    if crate::mcp_http::handles(&request.path) {
        crate::mcp_http::serve(&mut stream, &request, peer, &shared.mcp_auth,
            shared.supervisor.as_ref(), shared.remotes.as_ref(), shared.phone_sidebar.as_ref(), || (shared.clock)(), || !stop.load(Ordering::Relaxed));
        return;
    }
    if !request.is_websocket_upgrade() {
        handle_plain_http(&mut stream, peer, &shared, &request, stop);
        return;
    }
    drop(request_guard);
    if request.path == crate::port_tunnel::PATH {
        handle_dev_port(stream, &shared, request, stop);
        return;
    }
    if request.path == crate::terminal_tunnel::PATH {
        handle_terminal(stream, &shared, request, stop);
        return;
    }
    let shared_for_auth = Arc::clone(&shared);
    let handed = RefCell::new(None);
    let grant = RefCell::new(None);
    let phone_token = RefCell::new(None);
    let replay = ReplayStream::new(std::mem::take(&mut request.raw), stream);
    let mut socket = match accept_hdr(
        replay,
        |upgrade: &Request, response: Response| -> Result<Response, ErrorResponse> {
            if upgrade.uri().path() == "/phone" {
                if upgrade.uri().query().is_some() {
                    return Err(reject(StatusCode::BAD_REQUEST, BAD_REQUEST));
                }
                let header = |name: &str| upgrade.headers().get(name).and_then(|value| value.to_str().ok());
                let token = bearer(upgrade).map(|token| (token, DeviceKind::App)).or_else(|| {
                    crate::phone_web::secure_origin(header("origin"), header("host"), header("sec-fetch-site"))?;
                    Some((crate::phone_web::token(header("cookie")?)?, DeviceKind::Web))
                }).ok_or_else(|| reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED))?;
                if phone_device(shared_for_auth.phone_home.as_deref(), token.0, token.1).is_none() {
                    return Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED));
                }
                *phone_token.borrow_mut() = Some((token.0.to_owned(), token.1));
                Ok(response)
            } else {
                authorize(&shared_for_auth, peer, &handed, &grant, (&request, upgrade), response)
            }
        },
    ) {
        Ok(socket) => socket,
        Err(_) => return,
    };
    if let Some(ticket) = handed.borrow_mut().take() {
        finish_pair(&mut socket, &ticket);
        return;
    }
    let phone_token = phone_token.into_inner();
    let grant = grant.into_inner();
    let scope = grant.as_ref().map_or(TokenScope::Read, |grant| grant.scope);
    let link_id = grant.and_then(|grant| grant.link_id);
    let (delegate_done, delegate_results) = mpsc::channel::<(RpcResponse, Option<DesktopRequest>)>();
    let mut pending_delegates = 0;
    loop {
        while let Ok((response, _request_guard)) = delegate_results.try_recv() {
            pending_delegates -= 1;
            if !send_response(&mut socket, &response) {
                return;
            }
            if pending_delegates == 0 {
                let _ = socket.get_ref().inner.set_read_timeout(Some(IO_TIMEOUT));
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match socket.read() {
            Ok(Message::Text(text)) => {
                let Ok(request_guard) = shared.desktop_request(stop) else { break };
                let response = match &phone_token {
                    Some((token, kind)) => phone_response(&shared, token, text.as_bytes(), *kind, false),
                    None => {
                        let request = serde_json::from_str::<RpcRequest>(text.as_str());
                        match request {
                            Ok(request) if link_id.as_deref().is_some_and(|id| !linked_id_active(&shared, id)) => {
                                crate::fail(request.id, UNAUTHORIZED)
                            }
                            Ok(request) if request.method == "agent.delegate" && scope.allows_write() => {
                                let done = delegate_done.clone();
                                let supervisor = shared.supervisor.as_ref().map(|supervisor| supervisor.handle());
                                let id = request.id.clone();
                                match thread::Builder::new().name("agent.delegate".into()).spawn(move || {
                                    let response = delegate_rpc(supervisor.as_ref(), request);
                                    let _ = done.send((response, request_guard));
                                }) {
                                    Ok(_) => {
                                        pending_delegates += 1;
                                        let _ = socket.get_ref().inner.set_read_timeout(Some(Duration::from_millis(50)));
                                        continue;
                                    }
                                    Err(error) => crate::fail(id, error.to_string()),
                                }
                            }
                            Ok(request) => on_request(request, &shared, scope, link_id.as_deref()),
                            Err(_) => crate::invalid_request(),
                        }
                    }
                };
                if !send_response(&mut socket, &response) || response.error.as_deref() == Some(UNAUTHORIZED) {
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

fn linked_signature(request: &HttpRequest) -> Option<&str> {
    request.header("authorization")?.strip_prefix(AUTH_SCHEME)
}

fn linked_id<I, B>(shared: &Shared<I, B>, request: &HttpRequest) -> Option<String> {
    if let Some(signature) = linked_signature(request) {
        if request.is_websocket_upgrade() && !request.body.is_empty() {
            return None;
        }
        return shared.link_nonces.authenticate(signature, request, (shared.clock)(), &links_for_listener(shared)?);
    }
    if shared.desktop_link.is_some() {
        return None;
    }
    let token = request.header("authorization")?.strip_prefix("Bearer ")?;
    hisyocode_core::links::verify(token).ok().flatten()
}

fn links_for_listener<I, B>(shared: &Shared<I, B>) -> Option<Vec<hisyocode_core::links::Link>> {
    match shared.desktop_link.as_ref() {
        Some(link) => Some(vec![link.clone()]),
        None => hisyocode_core::links::list().ok(),
    }
}

fn linked_id_active<I, B>(shared: &Shared<I, B>, id: &str) -> bool {
    links_for_listener(shared).is_some_and(|links| links.iter().any(|link| link.id == id))
}

fn handle_terminal<I, B>(mut stream: TcpStream, shared: &Shared<I, B>, request: HttpRequest, stop: &AtomicBool) {
    let Some(link_id) = linked_id(shared, &request) else {
        let _ = http::write_response(&mut stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        return;
    };
    let socket = accept_hdr(ReplayStream::new(request.raw, stream), |_: &Request, response| Ok(response));
    if let Ok(socket) = socket {
        let _span = hisyocode_core::dlog::slow("project_terminal.stream");
        let result = crate::terminal_tunnel::serve(socket, |stream| crate::port_tunnel::prepare_tcp(&stream.inner),
            || !stop.load(Ordering::Relaxed), || linked_id_active(shared, &link_id));
        if let Err(error) = result {
            hisyocode_core::dlog::err("project_terminal.stream", &error);
        }
    }
}

fn handle_dev_port<I, B: Backend>(
    mut stream: TcpStream, shared: &Shared<I, B>, request: HttpRequest, stop: &AtomicBool,
) {
    use crate::port_tunnel;
    use hisyocode_core::{agent::ThreadId, terminal::ProjectDirectory};

    if linked_id(shared, &request).is_none() {
        let _ = http::write_response(&mut stream, 401, UNAUTHORIZED, JSON, br#"{"error":"unauthorized"}"#);
        return;
    }
    let args = if linked_signature(&request).is_some() {
        request.query.as_deref().and_then(port_tunnel::parse_target)
    } else {
        request.header(port_tunnel::THREAD_HEADER).zip(request.header(port_tunnel::PORT_HEADER))
            .filter(|_| !request.has_query)
            .and_then(|(thread, port)| Some((thread.to_owned(), port.parse::<u16>().ok()?)))
    };
    let Some((thread, port)) = args.filter(|(_, port)| *port != 0) else {
        let _ = http::write_response(&mut stream, 400, BAD_REQUEST, JSON, br#"{"error":"bad request"}"#);
        return;
    };
    let meta = shared.supervisor.as_ref()
        .and_then(|sup| sup.start_meta(&ThreadId(thread.clone())));
    let dial = || {
        let (_, params, _) = meta.ok_or("スレッドが見つかりません")?;
        let project = ProjectDirectory::new(&params.cwd, params.location)?;
        let ip = crate::agent_rpc::project_listeners(&project)?.remove(&port)
            .ok_or("ポートが見つかりません")?;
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

fn phone_device(home: Option<&Path>, token: &str, kind: DeviceKind) -> Option<String> {
    crate::phone_auth::authenticate(home?, token, kind)
}

fn phone_response<I, B: Backend + 'static>(
    shared: &Shared<I, B>,
    token: &str,
    bytes: &[u8],
    kind: DeviceKind,
    secure_web: bool,
) -> RpcResponse {
    let Ok(mut request) = serde_json::from_slice::<RpcRequest>(bytes) else {
        return crate::invalid_request();
    };
    let tagged = matches!(request.method.as_str(), "phone.list" | "phone.detail");
    // `known` names the body the page already has. Pages that do not send it always get a full body.
    let known = request.body.as_object_mut().filter(|_| tagged).and_then(|body| body.remove("known"));
    let mut response = phone_reply(shared, token, request, kind, secure_web);
    if let Some(body) = response.body.as_mut().filter(|_| tagged) {
        crate::phone_rpc::tag_body(body, known.as_ref().and_then(serde_json::Value::as_str));
    }
    response
}

fn phone_reply<I, B: Backend + 'static>(
    shared: &Shared<I, B>,
    token: &str,
    request: RpcRequest,
    kind: DeviceKind,
    secure_web: bool,
) -> RpcResponse {
    let Some(home) = shared.phone_home.as_deref() else {
        return crate::fail(request.id, UNAUTHORIZED);
    };
    let Some(device_id) = phone_device(Some(home), token, kind) else {
        return crate::fail(request.id, UNAUTHORIZED);
    };
    let result = match request.method.as_str() {
        "phone.status" => Ok(crate::phone_rpc::status(home)),
        "phone.webPushStatus" if secure_web => crate::web_push::status(home, &device_id),
        "phone.webPush" if secure_web => crate::web_push::register(home, &device_id, &request.body),
        "phone.webPushStatus" | "phone.webPush" => return crate::fail(request.id, UNAUTHORIZED),
        "phone.projectTask" => crate::phone_rpc::project_task(
            home, request.body, shared.supervisor.as_ref(), shared.phone_sidebar.as_ref(),
        ),
        "phone.list" => {
            if let (DeviceKind::Web, Some(sidebar)) = (kind, &shared.phone_sidebar) {
                return match sidebar.snapshot() {
                    Some(snapshot) => {
                        let now = (shared.clock)().duration_since(SystemTime::UNIX_EPOCH).unwrap_or_default();
                        match hisyocode_core::threads::MetaStore::load(home) {
                            Ok(meta) => {
                                let mut body = snapshot.response(now.as_millis() as u64, &meta);
                                if let Some(project) = request.body.get("project") {
                                    match crate::phone_rpc::project_board(
                                        home, &serde_json::json!({ "id": project }), Some(&snapshot), &[],
                                        shared.supervisor.as_ref(),
                                    ) {
                                        Ok(board) => body["projectBoard"] = board,
                                        Err(error) => body["projectBoardError"] = serde_json::json!(error),
                                    }
                                }
                                crate::json_ok(request.id, body)
                            }

                            Err(error) => {
                                hisyocode_core::dlog::err("phone.list", error);
                                crate::fail(request.id, error)
                            }
                        }
                    }
                    None => crate::fail(request.id, PHONE_LIST_LOADING),
                };
            }
            return phone_list(shared, home.to_owned(), device_id, request);
        }
        method if Phone::is_slow(method) => return phone_slow(shared, home.to_owned(), request, kind),
        _ => {
            let id = request.id.clone();
            let home = home.to_owned();
            let budget = if write_method(&request.method) { PHONE_WRITE_WAIT } else { PHONE_READ_WAIT };
            let deadline = Instant::now() + budget;
            let (reply, result) = mpsc::channel();
            let job: Job<B> = Box::new(move |loopback, phone| {
                if Instant::now() < deadline {
                    let _ = reply.send(phone.call_for_device(loopback, &home, &device_id, request, kind));
                }
            });
            return match shared.rpc.try_send(job) {
                Ok(()) => match result.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(reply) => reply,
                    Err(mpsc::RecvTimeoutError::Timeout) => crate::fail(id, "PC が応答しませんでした"),
                    Err(mpsc::RecvTimeoutError::Disconnected) if Instant::now() >= deadline => crate::fail(id, BACKEND_BUSY),
                    Err(mpsc::RecvTimeoutError::Disconnected) => crate::fail(id, BACKEND_UNAVAILABLE),
                },
                Err(mpsc::TrySendError::Full(_)) => crate::fail(id, BACKEND_BUSY),
                Err(mpsc::TrySendError::Disconnected(_)) => crate::fail(id, BACKEND_UNAVAILABLE),
            };
        }
    };
    match result {
        Ok(value) => crate::json_ok(request.id, value),
        Err(error) => crate::fail(request.id, error),
    }
}

enum SlowPhoneOperation {
    Archive(crate::phone_rpc::ArchiveInspection),
    Workspace(hisyocode_core::terminal::ProjectDirectory),
}

/// 場所の確認だけ作業スレッドで行い、gh・push・コミットは接続のスレッドで待つ。
fn phone_slow<I, B: Backend + 'static>(
    shared: &Shared<I, B>, home: PathBuf, request: RpcRequest, kind: DeviceKind,
) -> RpcResponse {
    let RpcRequest { id, method, body } = request;
    let deadline = Instant::now() + PHONE_READ_WAIT;
    let (reply, result) = mpsc::channel();
    let job_body = body.clone();
    let archive = method == "phone.archiveStatus";
    let job: Job<B> = Box::new(move |loopback, phone| {
        if Instant::now() < deadline {
            let operation = if archive {
                phone.prepare_archive(loopback, &home, job_body, kind).map(SlowPhoneOperation::Archive)
            } else {
                phone.locate_workspace(loopback, &home, &job_body, kind).map(SlowPhoneOperation::Workspace)
            };
            let _ = reply.send(operation);
        }
    });
    match shared.rpc.try_send(job) {
        Ok(()) => {}
        Err(mpsc::TrySendError::Full(_)) => return crate::fail(id, BACKEND_BUSY),
        Err(mpsc::TrySendError::Disconnected(_)) => return crate::fail(id, BACKEND_UNAVAILABLE),
    }
    let project = match result.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(project) => project,
        Err(mpsc::RecvTimeoutError::Timeout) => return crate::fail(id, "PC が応答しませんでした"),
        Err(mpsc::RecvTimeoutError::Disconnected) => return crate::fail(id, BACKEND_BUSY),
    };
    match project.and_then(|operation| match operation {
        SlowPhoneOperation::Archive(inspection) => Ok(inspection.inspect()),
        SlowPhoneOperation::Workspace(project) => crate::phone_rpc::run_slow(&project, &method, body),
    }) {
        Ok(value) => crate::json_ok(id, value),
        Err(error) => crate::fail(id, error),
    }
}

fn phone_list<I, B: Backend + 'static>(
    shared: &Shared<I, B>, home: PathBuf, device_id: String, request: RpcRequest,
) -> RpcResponse {
    let (cache, ready) = &*shared.phone_list;
    let mut list = lock(cache);
    let id = request.id.clone();
    if !list.refreshing {
        let shared_cache = Arc::clone(&shared.phone_list);
        let job: Job<B> = Box::new(move |loopback, phone| {
            let started = Instant::now();
            let response = phone.call(loopback, &home, &device_id, request);
            let elapsed = started.elapsed().as_millis().to_string();
            let (cache, ready) = &*shared_cache;
            if let Some(error) = &response.error {
                hisyocode_core::dlog::err("phone.list", error);
            } else if started.elapsed() >= PHONE_LIST_WAIT {
                let count = response.body.as_ref().and_then(serde_json::Value::as_array).map_or(0, Vec::len);
                hisyocode_core::dlog::kv("phone.list", &[("projects", &count.to_string()), ("elapsed_ms", &elapsed)]);
            }
            let mut list = lock(cache);
            if response.error.is_none() || list.response.as_ref().is_none_or(|cached| cached.body.is_none()) {
                list.response = Some(Arc::new(response));
            }
            list.refreshing = false;
            ready.notify_all();
        });
        match shared.rpc.try_send(job) {
            Ok(()) => list.refreshing = true,
            Err(mpsc::TrySendError::Full(_)) => {}
            Err(mpsc::TrySendError::Disconnected(_)) => return crate::fail(id, BACKEND_UNAVAILABLE),
        }
    }
    let (list, _) = ready.wait_timeout_while(list, PHONE_LIST_WAIT, |list| list.refreshing)
        .unwrap_or_else(|poison| poison.into_inner());
    let response = list.response.clone();
    drop(list);
    match response {
        Some(response) => RpcResponse { id, body: response.body.clone(), error: response.error.clone() },
        None => crate::fail(id, PHONE_LIST_LOADING),
    }
}

fn web_origin(request: &HttpRequest) -> Option<bool> {
    crate::phone_web::secure_origin(
        request.header("origin"), request.header("host"), request.header("sec-fetch-site"),
    )
}

fn handle_plain_http<I, B>(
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
                Some((crate::phone_web::token(request.header("cookie")?)?, DeviceKind::Web, secure))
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
            let allowed = request.header("cookie").and_then(crate::phone_web::token)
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
        ("GET", path) if crate::phone_web::serve(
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
        let token = crate::phone_web::token(request.header("cookie")?)?;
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
                PairAction::Phone(home, name, invite) => (crate::phone_auth::issue(home, name, computer_name, kind), invite),
                PairAction::Move(home, device_id) => (crate::phone_auth::reissue(home, &device_id, computer_name), None),
                _ => unreachable!(),
            };
            if let Some(invite) = invite {
                *lock(&invite.status) = if paired.is_ok() { InviteStatus::Paired } else { InviteStatus::Open };
            }
            match paired {
                Ok(paired) => {
                    if let Some(secure) = browser_secure {
                        let cookie = crate::phone_web::cookie(&paired.token, secure);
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
        Ok(PairAction::Link(name)) => match hisyocode_core::links::issue(&name) {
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

enum PairAction<'a> {
    Phone(&'a Path, String, Option<PhoneInvite>),
    Move(&'a Path, String),
    Link(String),
    Access(Ticket),
}

fn claim_phone<I: Issuer>(
    pairing: &mut Pairing<I>,
    slot: &PhoneInviteSlot,
    code: &PairingCode,
    now: SystemTime,
) -> Result<Option<PhoneInvite>, StatusCode> {
    let slot = lock(slot);
    if let Some(invite) = slot.as_ref().filter(|invite| &invite.code == code) {
        let mut status = lock(&invite.status);
        if *status != InviteStatus::Open || invite.expired(Instant::now()) {
            return Err(StatusCode::UNAUTHORIZED);
        }
        *status = InviteStatus::Enrolling;
        Ok(Some(invite.clone()))
    } else {
        pairing.claim_for_phone(code, now).map(|()| None).map_err(|_| StatusCode::UNAUTHORIZED)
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
        crate::agent_rpc::linked_git(shared.supervisor.as_ref(), request)
    } else {
        call_loopback(shared, request)
    };
    if let Ok(body) = serde_json::to_vec(&response) {
        let _ = http::write_response(stream, 200, "OK", JSON, &body);
    }
}

fn supervisor_rpc<I, B>(shared: &Shared<I, B>, request: RpcRequest, link_id: &str) -> RpcResponse {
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

struct WsGrant {
    scope: TokenScope,
    link_id: Option<String>,
}

fn authorize<I: Issuer, B>(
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
            | "agent.pinThread"
            | "agent.setThreadRead"
            | "agent.start"
            | "agent.startRemoteChild"
            | "agent.resumeThread"
            | "agent.delegate"
            | "agent.resume"
            | "agent.send"
            | "agent.sendPrompt"
            | "agent.setPermissionMode"
            | "agent.answerInput"
            | "agent.setGoal"
            | "agent.pauseGoal"
            | "agent.resumeGoal"
            | "agent.clearGoal"
            | "agent.compactAfterCacheExpiry"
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
            | "app.update"
            | crate::DESKTOP_SHUTDOWN_WHEN_IDLE
            | crate::SUPERVISOR_CALL
    ) || crate::phone_rpc::PHONE_WRITES.contains(&method)
}

fn on_request<I, B: Backend + 'static>(
    request: RpcRequest,
    shared: &Shared<I, B>,
    scope: TokenScope,
    link_id: Option<&str>,
) -> RpcResponse {
    if write_method(&request.method) && !scope.allows_write() {
        return RpcResponse {
            id: request.id,
            body: None,
            error: Some("read only".into()),
        };
    }
    if request.method == "app.update" {
        return update_linked_app(shared, request.id);
    }
    if request.method == crate::DESKTOP_SHUTDOWN_WHEN_IDLE {
        return shared.request_desktop_shutdown(request.id, link_id);
    }
    call_loopback(shared, request)
}

fn update_linked_app<I, B>(shared: &Shared<I, B>, id: String) -> RpcResponse {
    if shared.desktop_link.is_some() {
        return crate::fail(id, "バックグラウンドは画面と別に更新してください");
    }
    crate::app_update(id)
}

fn delegate_rpc(supervisor: Option<&hisyocode_core::agent::Supervisor>, request: RpcRequest) -> RpcResponse {
    crate::agent_rpc::dispatch(supervisor, request.id, &request.method, request.body)
}

fn call_loopback<I, B: Backend + 'static>(shared: &Shared<I, B>, request: RpcRequest) -> RpcResponse {
    let id = request.id.clone();
    shared.call(|loopback, _| loopback.call(request)).unwrap_or_else(|| crate::fail(id, BACKEND_UNAVAILABLE))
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

    fn started_with<B: Backend + 'static>(backend: B) -> (Server<OsIssuer, B>, Arc<AtomicU64>) {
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
        let now = (server.shared.clock)();
        lock(&server.shared.pair).pairing.one_shot_ticket_for_test(now, TokenScope::Read)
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
    fn agent_first_reply_accepts_read_scope() {
        use hisyocode_core::agent::{AgentEvent, Supervisor, ThreadEvent, ThreadId, TurnOutcome, delegate::FirstReplyResult};
        let _isolation = crate::backend::IsolatedHome::new();
        let thread = ThreadId("h-0000000000000045".into());
        hisyocode_core::events::append(&hisyocode_core::sys::home_dir(), &ThreadEvent {
            thread_id: thread.clone(), seq: 1, at_ms: 0,
            event: AgentEvent::TurnCompleted { turn_id: "first".into(), outcome: TurnOutcome::Interrupted },
        }).unwrap();
        let (server, _) = started_with(MemoryBackend::with_supervisor(Supervisor::new(Vec::new())));
        let ticket = read_ticket_for(&server);
        let mut socket = dial(server.local_addr().port(), "/", Some(bearer_header(&ticket))).unwrap();
        send_text(&mut socket, &frame("first", "agent.firstReply", serde_json::json!({"threadId": thread})));
        let response = read_response(&mut socket);
        assert_eq!(response.id, "first");
        assert_eq!(response.error, None);
        assert_eq!(serde_json::from_value::<FirstReplyResult>(response.body.unwrap()).unwrap(), FirstReplyResult::Interrupted);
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
        server.with_backend(move |backend| {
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


    fn guest_post(client: &reqwest::blocking::Client, origin: &str, path: &str, body: serde_json::Value)
        -> reqwest::blocking::RequestBuilder
    {
        client.post(format!("{origin}{path}")).header("origin", origin)
            .header("content-type", "application/json").body(body.to_string())
    }

    fn guest_connect(client: &reqwest::blocking::Client, origin: &str, token: &str) -> (String, String) {
        let response = guest_post(client, origin, "/guest/session", serde_json::json!({ "token": token }))
            .send().unwrap();
        assert_eq!(response.status(), 200);
        let header = response.headers()["set-cookie"].to_str().unwrap();
        assert!(header.contains("Path=/guest/; HttpOnly; SameSite=Strict"));
        let cookie = header.split(';').next().unwrap().to_owned();
        let body: serde_json::Value = serde_json::from_slice(&response.bytes().unwrap()).unwrap();
        let session = body["session"].as_str().unwrap().to_owned();
        assert!(cookie.starts_with(&format!("hisyocode_guest_{session}=hsgs_")));
        assert!(!cookie.contains(token));
        (cookie, session)
    }

    #[test]
    fn guest_link_isolated_from_other_threads_and_device_routes() {
        use hisyocode_core::{guest_links::{self, Lifetime}, provider_switch, session::{Turn, TurnItem, TurnStatus}, threads::ThreadKey};
        use serde_json::json;
        let row = |id, title, agent, items| {
            let mut session = fixture_session(id, title, agent);
            session.turns.push(Turn {
                index: 0, status: TurnStatus::Completed, started_at: None, completed_at: None,
                items, user_message_sends: Default::default(), tool_updates: Default::default(),
                event_ids: Default::default(), usage: None, reported_usage: Vec::new(), item_times: Default::default(), checkpoint: None,
            });
            session
        };
        let shared = row("shared", "Shared title", AgentKind::Codex, vec![
            TurnItem::UserMessage { text: "Shared message".into() },
            TurnItem::Attachment { path: "/secret.txt".into() },
        ]);
        let segment = row("segment", "Segment", AgentKind::Claude, vec![
            TurnItem::UserMessage { text: provider_switch::wrap_handoff_prompt("internal handoff", "Continued message") },
            TurnItem::AssistantMessage { text: "New provider reply".into() },
        ]);
        let unrelated = row("private", "Private title", AgentKind::Codex, vec![
            TurnItem::AssistantMessage { text: "Private message".into() },
        ]);
        let anchor = ThreadKey::of(&shared);
        let mut switches = provider_switch::ProviderSwitchStore::default();
        switches.chains.insert(anchor.clone(), provider_switch::SwitchChain {
            anchor: anchor.clone(), pending: None,
            segments: [(anchor.clone(), "codex"), (ThreadKey::of(&segment), "claude")].into_iter()
                .map(|(key, provider)| provider_switch::SwitchSegment {
                    key, provider: provider.into(), model: None, started_at: None,
                }).collect(),
        });
        let home = tempfile::tempdir().unwrap();
        provider_switch::save(home.path(), &switches).unwrap();
        let device = crate::phone_auth::issue(home.path(), "Device".into(), "Host".into(), DeviceKind::Web).unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        for row in [shared, segment, unrelated] {
            backend.insert_session(row);
        }
        let (server, clock) = started_with(backend);
        let now = clock.load(Ordering::SeqCst) * 1000;
        let (link, token) = guest_links::issue(home.path(), &anchor.0, None, Lifetime::Hour, false, now).unwrap();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        assert_eq!(client.get(format!("{origin}/guest/")).send().unwrap().status(), 200);
        assert_eq!(client.get(format!("{origin}/guest/?g={token}")).send().unwrap().status(), 400);
        assert_eq!(guest_post(&client, &origin, "/guest/session", json!({ "token": device.token })).send().unwrap().status(), 401);
        let (cookie, session) = guest_connect(&client, &origin, &token);
        let rpc = |method, body| guest_post(&client, &origin, "/guest/rpc", json!({ "method": method, "body": body }))
            .header("cookie", &cookie).header("x-hisyocode-guest-session", &session).send().unwrap();
        let view = rpc("guest.thread", json!({}));
        assert_eq!(view.status(), 200);
        assert_eq!(view.headers()["cache-control"], "no-store");
        let body = view.text().unwrap();
        for allowed in ["Shared title", "Shared message", "Continued message", "New provider reply"] {
            assert!(body.contains(allowed), "{allowed}");
        }
        for private in ["Private title", "Private message", "codex/shared", "secret.txt", "internal handoff"] {
            assert!(!body.contains(private), "{private}");
        }
        assert_eq!(rpc("guest.thread", json!({"threadId": "private"})).status(), 400);
        assert_eq!(rpc("sessions.list", json!({})).status(), 400);
        assert_eq!(guest_post(&client, &origin, "/guest/rpc", json!({ "method": "guest.thread", "body": {} }))
            .header("cookie", crate::phone_web::cookie(&device.token, false))
            .header("x-hisyocode-guest-session", &session).send().unwrap().status(), 401);
        let lease = std::fs::OpenOptions::new().read(true).write(true)
            .open(home.path().join(".hisyocode/guest-links.lease")).unwrap();
        lease.lock().unwrap();
        let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
        let cookie_secret = cookie.split_once('=').unwrap().1;
        for path in ["/rpc", "/mcp", "/phone"] {
            assert_eq!(client.post(format!("{origin}{path}")).header("cookie", &cookie)
                .body("{}").send().unwrap().status(), 401, "{path}");
            for credential in [&*token, cookie_secret] {
                assert_eq!(client.post(format!("{origin}{path}")).bearer_auth(credential)
                    .body("{}").send().unwrap().status(), 401, "{path}");
                assert_eq!(client.post(format!("{origin}{path}"))
                    .header("cookie", format!("device={credential}"))
                    .body("{}").send().unwrap().status(), 401, "{path}");
            }
        }
        let code = server.issue_code(Duration::from_secs(30));
        assert_eq!(client.get(format!("{origin}/pair")).bearer_auth(&token)
            .header(PAIR_HEADER, code.as_bytes()).header(SCOPE_HEADER, "read").send().unwrap().status(), 401);
        for path in ["/rpc", crate::terminal_tunnel::PATH] {
            let mut upgrade = format!("ws://{}{path}", server.local_addr()).into_client_request().unwrap();
            upgrade.headers_mut().insert(AUTHORIZATION, HeaderValue::from_str(&format!("Bearer {token}")).unwrap());
            let stream = TcpStream::connect(server.local_addr()).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let Err(HandshakeError::Failure(tungstenite::Error::Http(response))) =
                tungstenite::client(upgrade, stream) else {
                    panic!("expected HTTP rejection for {path}");
                };
            assert_eq!(response.status(), 401);
        }
        drop(lease);
        clock.store(link.expires_at_ms / 1000, Ordering::SeqCst);
        assert_eq!(rpc("guest.thread", json!({})).status(), 401);
        assert_eq!(guest_post(&client, &origin, "/guest/session", json!({ "token": token })).send().unwrap().status(), 401);
    }

    #[test]
    fn guest_reply_only_enters_review_and_revocation_stops_existing_session() {
        use hisyocode_core::guest_links::{self, Lifetime};
        use serde_json::json;
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        backend.insert_session(fixture_session("review", "Review", AgentKind::Codex));
        let (server, clock) = started_with(backend);
        let now = clock.load(Ordering::SeqCst) * 1000;
        let (link, token) = guest_links::issue(home.path(), "codex/review", None, Lifetime::Day, false, now).unwrap();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        let (cookie, session) = guest_connect(&client, &origin, &token);
        let (other_cookie, other_session) = guest_connect(&client, &origin, &token);
        let rpc = |method, body, cookie: &str, session: &str| {
            guest_post(&client, &origin, "/guest/rpc", json!({ "method": method, "body": body }))
                .header("cookie", cookie).header("x-hisyocode-guest-session", session).send().unwrap()
        };
        let post = || rpc("guest.reply", json!({ "author": "Guest", "text": "Please review" }), &cookie, &session);
        assert_eq!(post().status(), 400);
        guest_links::set_allow_replies(home.path(), &link.id, true, now).unwrap();
        assert_eq!(post().status(), 200);
        let pending = guest_links::list_pending_replies(home.path(), "codex/review").unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].text, "Please review");
        assert_eq!(pending[0].status, guest_links::GuestReplyStatus::Pending);
        assert!(server.with_backend(|backend| backend.recorded_sends().is_empty()
            && backend.load_queue().unwrap().threads.is_empty()));
        let other = rpc("guest.thread", json!({}), &other_cookie, &other_session);
        let other: serde_json::Value = serde_json::from_slice(&other.bytes().unwrap()).unwrap();
        assert_eq!(other["replies"], json!([]));
        guest_links::revoke(home.path(), &link.id, now).unwrap();
        assert_eq!(post().status(), 401);
        assert_eq!(rpc("guest.thread", json!({}), &cookie, &session).status(), 401);
    }

    #[test]
    fn guest_storage_failure_preserves_session_and_failure_budget() {
        use hisyocode_core::guest_links::{self, Lifetime};
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        backend.insert_session(fixture_session("shared", "Shared", AgentKind::Codex));
        let (server, clock) = started_with(backend);
        let now = clock.load(Ordering::SeqCst) * 1000;
        let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, true, now).unwrap();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        let (cookie, session) = guest_connect(&client, &origin, &token);
        let exchange = || guest_post(&client, &origin, "/guest/session", json!({ "token": token }))
            .send().unwrap();
        let rpc = |method, body| guest_post(&client, &origin, "/guest/rpc", json!({ "method": method, "body": body }))
            .header("cookie", &cookie).header("x-hisyocode-guest-session", &session).send().unwrap();
        let store = home.path().join(".hisyocode/guest-links.json");
        let backup = store.with_extension("backup");
        std::fs::rename(&store, &backup).unwrap();
        std::fs::create_dir(&store).unwrap();
        for _ in 0..PAIR_FAIL_LIMIT {
            for response in [
                exchange(),
                rpc("guest.thread", json!({})),
                rpc("guest.reply", json!({ "text": "Please review" })),
            ] {
                assert_eq!(response.status(), 503);
                assert!(!response.headers().contains_key("set-cookie"));
            }
        }
        std::fs::remove_dir(&store).unwrap();
        std::fs::rename(&backup, &store).unwrap();
        assert_eq!(rpc("guest.thread", json!({})).status(), 200);
        assert_eq!(rpc("guest.reply", json!({ "text": "Please review" })).status(), 200);
        assert_eq!(exchange().status(), 200);
    }

    #[test]
    fn guest_thread_metadata_failure_returns_503_and_recovers() {
        use hisyocode_core::guest_links::{self, Lifetime};
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        backend.insert_session(fixture_session("shared", "Shared", AgentKind::Codex));
        let (server, clock) = started_with(backend);
        let now = clock.load(Ordering::SeqCst) * 1000;
        let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, false, now).unwrap();
        let (_, missing) = guest_links::issue(home.path(), "codex/missing", None, Lifetime::Hour, false, now).unwrap();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        let (cookie, session) = guest_connect(&client, &origin, &token);
        let (missing_cookie, missing_session) = guest_connect(&client, &origin, &missing);
        let view = |cookie: &str, session: &str| {
            guest_post(&client, &origin, "/guest/rpc", json!({ "method": "guest.thread", "body": {} }))
                .header("cookie", cookie).header("x-hisyocode-guest-session", session).send().unwrap().status()
        };
        server.with_backend(|backend| backend.thread_load_fails = true);
        assert_eq!(view(&cookie, &session), 503);
        server.with_backend(|backend| backend.thread_load_fails = false);
        assert_eq!(view(&cookie, &session), 200);
        assert_eq!(view(&missing_cookie, &missing_session), 404);
    }

    #[test]
    fn guest_simultaneous_exchanges_keep_both_browser_sessions() {
        use hisyocode_core::guest_links::{self, Lifetime};
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        backend.insert_session(fixture_session("shared", "Shared", AgentKind::Codex));
        let (server, clock) = started_with(backend);
        let now = clock.load(Ordering::SeqCst) * 1000;
        let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, false, now).unwrap();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        let barrier = std::sync::Barrier::new(2);
        let exchange = || {
            barrier.wait();
            guest_connect(&client, &origin, &token)
        };
        let ((first, first_session), (second, second_session)) = std::thread::scope(|scope| {
            let first = scope.spawn(exchange);
            let second = exchange();
            (first.join().unwrap(), second)
        });
        assert_ne!(first_session, second_session);
        assert_ne!(first.split_once('=').unwrap().0, second.split_once('=').unwrap().0);
        let cookies = format!("{first}; {second}");
        for session in [&first_session, &second_session] {
            let response = guest_post(&client, &origin, "/guest/rpc", json!({ "method": "guest.thread", "body": {} }))
                .header("cookie", &cookies).header("x-hisyocode-guest-session", session).send().unwrap();
            assert_eq!(response.status(), 200);
        }
    }

    #[test]
    fn guest_prefix_on_regular_device_token_does_not_block_phone_auth() {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
        use serde_json::json;
        use sha2::{Digest, Sha256};

        let home = tempfile::tempdir().unwrap();
        let token = format!("hsg_{}", "A".repeat(39));
        assert_eq!(URL_SAFE_NO_PAD.decode(&token).unwrap().len(), 32);
        let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()));
        let dir = home.path().join(".hisyocode");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("phone-devices.json"), json!([
            { "id": "device", "name": "Device", "digest": digest }
        ]).to_string()).unwrap();

        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let (server, _) = started_with(backend);
        let body = json!({ "id": "1", "method": "phone.status", "body": {} }).to_string();
        let endpoint = format!("http://{}/phone", server.local_addr());
        let client = reqwest::blocking::Client::new();
        for request in [
            client.post(&endpoint).bearer_auth(&token),
            client.post(&endpoint).header("origin", format!("http://{}", server.local_addr()))
                .header("cookie", crate::phone_web::cookie(&token, false)),
        ] {
            let response = request.body(body.clone()).send().unwrap();
            assert_eq!(response.status(), 200);
            let body: serde_json::Value = serde_json::from_slice(&response.bytes().unwrap()).unwrap();
            assert!(body["error"].is_null(), "{body}");
        }
    }

    #[test]
    fn guest_proxy_clients_have_independent_failure_budgets() {
        use hisyocode_core::guest_links::{self, Lifetime};
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let (server, clock) = started_with(backend);
        let now = clock.load(Ordering::SeqCst) * 1000;
        let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, false, now).unwrap();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        let exchange = |forwarded, token: &str| {
            guest_post(&client, &origin, "/guest/session", json!({ "token": token }))
                .header("x-forwarded-for", forwarded)
                .send().unwrap().status()
        };
        for _ in 0..PAIR_FAIL_LIMIT {
            assert_eq!(exchange("100.64.0.1", "invalid"), 401);
        }
        assert_eq!(exchange("100.64.0.99, 100.64.0.1", &token), 429);
        assert_eq!(exchange("100.64.0.2", &token), 200);
    }

    #[test]
    fn guest_auth_throttles_before_locking_the_store() {
        use hisyocode_core::guest_links::{self, Lifetime};
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let (server, clock) = started_with(backend);
        let now = clock.load(Ordering::SeqCst) * 1000;
        let (_, token) = guest_links::issue(home.path(), "codex/shared", None, Lifetime::Hour, false, now).unwrap();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(2)).build().unwrap();
        for _ in 1..PAIR_FAIL_LIMIT {
            let response = guest_post(&client, &origin, "/guest/session", json!({ "token": format!("hsg_{}", "a".repeat(43)) }))
                .send().unwrap();
            assert_eq!(response.status(), 401);
        }
        let response = guest_post(&client, &origin, "/guest/rpc", json!({ "method": "guest.thread", "body": {} }))
            .header("cookie", format!("hisyocode_guest=hsgs_{}", "b".repeat(43)))
            .header("x-hisyocode-guest-session", "unknown-session")
            .send().unwrap();
        assert_eq!(response.status(), 401);

        let lease = std::fs::OpenOptions::new().read(true).write(true)
            .open(home.path().join(".hisyocode/guest-links.lease")).unwrap();
        lease.lock().unwrap();
        let response = guest_post(&client, &origin, "/guest/session", json!({ "token": token }))
            .send().unwrap();
        drop(lease);
        assert_eq!(response.status(), 429);
        let body: serde_json::Value = serde_json::from_str(&response.text().unwrap()).unwrap();
        assert_eq!(body, json!({ "error": TOO_MANY }));

        clock.fetch_add(PAIR_FAIL_WINDOW.as_secs(), Ordering::SeqCst);
        guest_connect(&client, &origin, &token);
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn webkit_guest_conversation_and_reply() {
        use hisyocode_core::{guest_links::{self, Lifetime}, session::{Turn, TurnItem, TurnStatus}};
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let mut row = fixture_session("webkit", "Guest WebKit", AgentKind::Codex);
        row.turns.push(Turn {
            index: 0, status: TurnStatus::Completed, started_at: None, completed_at: None,
            items: vec![TurnItem::AssistantMessage { text: r#"<img src=x onerror="alert(1)">"#.into() }],
            user_message_sends: Default::default(), tool_updates: Default::default(), event_ids: Default::default(),
            usage: None, reported_usage: Vec::new(), item_times: Default::default(), checkpoint: None,
        });
        backend.insert_session(row);
        let mut next = fixture_session("webkit-next", "Next guest conversation", AgentKind::Codex);
        next.turns.push(Turn {
            index: 0, status: TurnStatus::Completed, started_at: None, completed_at: None,
            items: vec![TurnItem::AssistantMessage { text: "Next conversation message".into() }],
            user_message_sends: Default::default(), tool_updates: Default::default(), event_ids: Default::default(),
            usage: None, reported_usage: Vec::new(), item_times: Default::default(), checkpoint: None,
        });
        backend.insert_session(next);
        let (server, clock) = started_with(backend);
        let now = clock.load(Ordering::SeqCst) * 1000;
        let (_, token) = guest_links::issue(home.path(), "codex/webkit", None, Lifetime::Day, true, now).unwrap();
        let (_, next_token) = guest_links::issue(home.path(), "codex/webkit-next", None, Lifetime::Day, false, now).unwrap();
        let status = hisyocode_core::sys::cmd("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-guest.cjs"))
            .arg(format!("http://{}/guest/#g={token}", server.local_addr()))
            .arg(next_token)
            .status().unwrap();
        assert!(status.success());
        assert_eq!(guest_links::list_pending_replies(home.path(), "codex/webkit").unwrap().len(), 1);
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

    #[test]
    fn automation_webhook_uses_the_server_http_listener() {
        use hisyocode_core::{agent::location::Location, automation::{Rule, Store, Trigger},
            terminal::ProjectDirectory};
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let store = Store::new(home.path());
        let project = ProjectDirectory::new(home.path(), Location::Native).unwrap();
        let mut rule = Rule::new(&project);
        rule.name = "Webhook workflow".into();
        rule.trigger = Trigger::Webhook;
        store.create_rule(rule.clone()).unwrap();
        let (server, _) = started_with(backend);
        let port = server.local_addr().port();
        let path = format!("/webhook/{}", rule.id);
        let failed = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{{}}");
        assert_eq!(http_exchange(port, &failed).0, 401);
        let signed = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Bearer {}\r\nContent-Length: 2\r\n\r\n{{}}", rule.secret());
        let (status, body) = http_exchange(port, &signed);
        assert_eq!(status, 202);
        assert_eq!(serde_json::from_slice::<serde_json::Value>(&body).unwrap()["queued"], true);
        assert_eq!(http_exchange(port, &signed).0, 202);
        assert_eq!(store.snapshot().unwrap().runs.len(), 1);
        let oversized = format!("POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
            crate::automation_http::MAX_BODY + 1);
        assert_eq!(http_exchange(port, &oversized).0, 413);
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

    struct BlockedScan {
        home: std::path::PathBuf,
        entered: std::sync::mpsc::Sender<()>,
        release: Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Backend for BlockedScan {
        fn sessions(&self) -> Vec<Session> {
            self.entered.send(()).unwrap();
            let _ = lock(&self.release).recv();
            vec![fixture_session("scanned", "Scanned thread", AgentKind::Codex)]
        }

        fn phone_home(&self) -> Option<std::path::PathBuf> {
            Some(self.home.clone())
        }

        fn send(&mut self, _: SendReq) -> Result<String, String> {
            unreachable!()
        }

        fn decide(&mut self, _: DecideReq) -> Result<String, String> {
            unreachable!()
        }
    }

    #[test]
    fn phone_posts_respond_while_session_scan_is_blocked() {
        let home = tempfile::tempdir().unwrap();
        let paired = crate::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
        let (entered, scanning) = std::sync::mpsc::channel();
        let (release, blocked) = std::sync::mpsc::channel();
        let (server, _) = started_with(BlockedScan {
            home: home.path().to_owned(),
            entered,
            release: Mutex::new(blocked),
        });
        let addr = server.local_addr();
        let origin = format!("http://{addr}");
        let invite = server.relay_claimer().issue_phone_invite();
        let client = reqwest::blocking::Client::builder().timeout(IO_TIMEOUT).build().unwrap();
        let rpc = |body: String| client.post(format!("{origin}/phone"))
            .header("origin", &origin)
            .header("content-type", JSON)
            .header("cookie", format!("hisyocode_web={}", paired.token))
            .body(body).send();
        let list = || rpc(frame("list", "phone.list", serde_json::json!({})));
        let pair = || client.post(format!("{origin}/pair"))
            .header("origin", &origin)
            .header("content-length", "0")
            .header(SCOPE_HEADER, "phone")
            .header(PAIR_HEADER, code_text(&invite.code))
            .header("x-hisyocode-device-name", "iPhone").send();
        let (get, pairs, invalid, status, parallel_list, first_list, release) = thread::scope(|scope| {
            let first_list = scope.spawn(list);
            let release = release;
            scanning.recv_timeout(IO_TIMEOUT).expect("session scan started");
            let get = scope.spawn(|| client.get(&origin).send());
            let pairs = [scope.spawn(pair), scope.spawn(pair)];
            let invalid = scope.spawn(|| rpc("{}".into()));
            let status = scope.spawn(|| rpc(frame("status", "phone.status", serde_json::json!({}))));
            let parallel_list = scope.spawn(list);
            (
                get.join().unwrap(), pairs.map(|pair| pair.join().unwrap()),
                invalid.join().unwrap(), status.join().unwrap(),
                parallel_list.join().unwrap(), first_list.join().unwrap(), release,
            )
        });
        release.send(()).unwrap();
        let observed = |response: &Result<reqwest::blocking::Response, reqwest::Error>| {
            response.as_ref().map(|response| response.status().as_u16())
                .unwrap_or_else(|error| if error.is_timeout() { 0 } else { panic!("{error}") })
        };
        assert_eq!(
            [observed(&get), observed(&invalid), observed(&status), observed(&parallel_list), observed(&first_list)],
            [200; 5], "GET / and four POST /phone responses (0 = timeout)",
        );
        let mut pair_statuses = pairs.each_ref().map(observed);
        pair_statuses.sort_unstable();
        assert_eq!(pair_statuses, [200, 401], "concurrent POST /pair (0 = timeout)");
        assert!(invite.paired());
        assert_eq!(crate::phone_auth::list(home.path()).unwrap().len(), 2);
        for response in [first_list, parallel_list] {
            let reply: RpcResponse = serde_json::from_str(&response.unwrap().text().unwrap()).unwrap();
            assert_eq!(reply.error.as_deref(), Some(PHONE_LIST_LOADING));
        }
        server.shared.call(|_, _| ()).unwrap();

        // An approval forces another scan. Keep that scan blocked while reading
        // the earlier snapshot from a new POST.
        let cached = thread::scope(|scope| {
            let slow = scope.spawn(|| rpc(frame("approval", "phone.approve", serde_json::json!({}))));
            let release = release;
            scanning.recv_timeout(IO_TIMEOUT).expect("approval scan started");
            let cached = rpc(frame("cached", "phone.list", serde_json::json!({})));
            release.send(()).unwrap();
            slow.join().unwrap().unwrap();
            cached
        });
        let reply: RpcResponse = serde_json::from_str(&cached.unwrap().text().unwrap()).unwrap();
        assert_eq!(reply.id, "cached");
        assert!(reply.body.unwrap().to_string().contains("Scanned thread"));
    }

    #[test]
    fn phone_settings_requires_pairing_and_only_exposes_shared_settings() {
        use hisyocode_core::{defaults, extra, project_meta, settings_layers, sidebar_plugins, ui_prefs};
        use serde_json::json;

        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("shared-project");
        std::fs::create_dir(&project).unwrap();
        project_meta::set_name(home.path(), &project, "共有フォルダ").unwrap();
        let project_id = hisyocode_core::terminal::ProjectDirectory::new(&project, Default::default()).unwrap().key();
        let mut config = hisyocode_core::plugins::Config::default();
        config.cursor_api_key = Some("private-marker".into());
        hisyocode_core::plugins::save_config(home.path(), &config).unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let (server, _) = started_with(backend);
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let paired = crate::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
        let cookie = format!("hisyocode_web={}", paired.token);
        let request = |method, body, token: Option<&str>, site| {
            let request = client.post(format!("{origin}/phone"))
                .header("origin", &origin)
                .header("sec-fetch-site", site)
                .body(frame("web", method, body));
            if let Some(token) = token { request.header("cookie", token) } else { request }.send().unwrap()
        };
        for method in ["phone.settings", "phone.setSetting"] {
            assert_eq!(request(method, json!({}), None, "same-origin").status(), 401);
            assert_eq!(request(method, json!({}), Some(&cookie), "cross-site").status(), 401);
        }
        let rpc = |method, body| {
            let response = request(method, body, Some(&cookie), "same-origin");
            assert_eq!(response.status(), 200);
            serde_json::from_str::<RpcResponse>(&response.text().unwrap()).unwrap()
        };
        let read = || rpc("phone.settings", json!({ "project": project_id })).body.unwrap();
        let write = |id, value| rpc("phone.setSetting", json!({ "id": id, "value": value, "project": project_id }));
        let field = |snapshot: &serde_json::Value, id: &str| {
            snapshot["categories"].as_array().unwrap().iter()
                .flat_map(|c| c["groups"].as_array().unwrap())
                .flat_map(|group| group["rows"].as_array().unwrap())
                .find(|field| field["id"] == id).cloned()
        };
        let before = read();
        assert_eq!(before["projects"][0]["name"], "共有フォルダ");
        assert!(!before.to_string().contains("private-marker"));
        let group = |page, name| {
            before["categories"].as_array().unwrap().iter()
                .find(|category| category["id"] == page).unwrap()["groups"].as_array().unwrap().iter()
                .find(|group| group["name"] == name).unwrap()["rows"].as_array().unwrap()
                .iter().map(|row| row["id"].as_str().unwrap()).collect::<Vec<_>>()
        };
        assert_eq!(group("plugins", "サイドバー"), ["plugins-visibility", "plugins-position"]);
        assert!(group("general", "新規スレッドと入力").contains(&"default-permission"));
        assert_eq!(group("plugins", "組み込み"), [
            "plugin.chatgpt", "plugin.claude", "plugin.gemini", "plugin.grok-bot",
            "plugin.dot", "plugin.muse", "plugin.hermes",
        ]);
        assert!(group("project", "").contains(&"project-providers.codex"));
        for id in ["theme", "text-size", "features.toggleSendKey", "server", "connection-autostart", "phone-apns",
            "cursor_api_key", "plugin.notion", "provider-status", "provider-versions", "project-actions"] {
            assert!(field(&before, id).is_none(), "{id}");
            assert!(write(id, json!(true)).error.is_some(), "{id}");
        }
        let title = field(&before, "features.toggleAutoTitle").unwrap();
        assert_eq!(title["name"], "タイトルを自動で付ける");
        assert_eq!(title["kind"], "toggle");
        assert_eq!(title["default"], true);
        assert_eq!(title["storage"], ".hisyocode/settings.json");

        let set = |id, value| {
            let response = write(id, value);
            assert!(response.error.is_none(), "{:?}", response.error);
        };
        assert!(write("features.toggleAutoTitle", json!("false")).error.is_some());
        assert!(rpc("phone.setSetting", json!({
            "project": home.path(), "id": "features.toggleAutoTitle", "value": false,
        })).error.is_some());
        set("features.toggleAutoTitle", json!(false));
        assert_eq!(settings_layers::load_patch(&settings_layers::project_path(&project)).auto_title, Some(false));
        assert!(extra::get_in(home.path()).auto_title);
        let override_path = settings_layers::env_path(home.path());
        settings_layers::save_patch(&override_path, &settings_layers::LayerPatch { auto_title: Some(true), ..Default::default() }).unwrap();
        let title = field(&read(), "features.toggleAutoTitle").unwrap();
        assert_eq!(title["value"], false);
        assert_eq!(title["layer"], "フォルダ");
        assert_eq!(title["conflict"], true);
        assert_eq!(title["description"], hisyocode_core::settings_catalog::PROJECT_ONLY);

        set("features.toggleWorking", json!(false));
        assert!(!ui_prefs::load(home.path()).show_working);
        set("default-permission", json!("AutoEdits"));
        assert_eq!(defaults::load(home.path()).permission_mode(), hisyocode_core::session::PermissionMode::AutoEdits);
        set("plugin.chatgpt", json!(true));
        assert!(sidebar_plugins::load_config(home.path()).state("chatgpt").unwrap().enabled);
        set("plugins-visibility", json!(false));
        set("plugins-position", json!("bottom"));
        assert!(write("plugins-position", json!("left")).error.is_some());
        let plugins = sidebar_plugins::load_config(home.path());
        assert!(plugins.hidden);
        assert_eq!(plugins.position, sidebar_plugins::SidebarPosition::Bottom);
        assert!(plugins.state("chatgpt").unwrap().enabled);
        set("project.identity.name", json!("変更した名前"));
        assert_eq!(project_meta::get(&project_meta::load(home.path()), &project).unwrap().name.as_deref(), Some("変更した名前"));
        set("project-providers.codex", json!(false));
        assert!(!hisyocode_core::project_providers::ProjectProviders::load(home.path()).is_enabled("shared-project", "codex"));
        std::fs::create_dir_all(home.path().join(".hisyocode/codex-profiles/work")).unwrap();
        set("provider-defaults.codex.account", json!("work"));
        assert_eq!(defaults::load(home.path()).providers["codex"].account.as_deref(), Some("work"));
        assert!(write("provider-defaults.codex.account", json!("../../private")).error.is_some());
        set("settings.resetProject", json!(null));
        assert!(!settings_layers::project_path(&project).exists());
        assert_eq!(field(&read(), "features.toggleAutoTitle").unwrap()["value"], true);
        assert_eq!(hisyocode_core::plugins::load_config(home.path()).cursor_api_key.as_deref(), Some("private-marker"));

        let goodbye = request("phone.revoke", json!({}), Some(&cookie), "same-origin");
        assert!(goodbye.headers()["set-cookie"].to_str().unwrap().contains("Max-Age=0"));
        assert_eq!(request("phone.settings", json!({}), Some(&cookie), "same-origin").status(), 401);
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_settings_webkit() {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("shared-project");
        std::fs::create_dir(&project).unwrap();
        hisyocode_core::project_meta::set_name(home.path(), &project, "共有フォルダ").unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        backend.insert_session(fixture_session("web", "Web thread", AgentKind::Codex));
        let (server, _) = started_with(backend);
        let origin = format!("http://{}", server.local_addr());
        let qr = server.relay_claimer().issue_phone_invite().url(&origin);
        let status = hisyocode_core::sys::cmd("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-settings.cjs"))
            .arg(qr)
            .arg(home.path())
            .arg(env!("CARGO_PKG_VERSION"))
            .status()
            .unwrap();
        assert!(status.success(), "WebKit settings failed");
        assert_eq!(hisyocode_core::defaults::load(home.path()).permission_mode(), hisyocode_core::session::PermissionMode::AutoEdits);
        assert!(crate::phone_auth::list(home.path()).unwrap().is_empty());
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_queue_retry_webkit() {
        let home = tempfile::tempdir().unwrap();
        let mut row = fixture_session("web", "送信の確認", AgentKind::Codex);
        row.cwd = Some(home.path().into());
        let dir = home.path().join(".hisyocode");
        std::fs::create_dir(&dir).unwrap();
        let queue = serde_json::json!([{
            "id": "queued", "key": "codex/web", "parts": [{"type": "text", "text": "写真を確認して"}],
            "options": {}, "error": "送信できませんでした"
        }]);
        std::fs::write(dir.join("phone-queue.json"), queue.to_string()).unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().into());
        backend.insert_session(row);
        let (server, _) = started_with(backend);
        let origin = format!("http://{}", server.local_addr());
        let qr = server.relay_claimer().issue_phone_invite().url(&origin);
        let script = r##"
            const { devices, webkit } = require("playwright");
            const assert = require("node:assert/strict");
            async function run() {
                const shot = process.env.HISYOCODE_QUEUE_SCREENSHOT;
                const browser = await webkit.launch({ headless: !shot });
                try {
                    const page = await browser.newPage({
                        ...devices["iPhone 13"], viewport: { width: 390, height: 844 },
                        serviceWorkers: "block", colorScheme: "dark"
                    });
                    page.setDefaultTimeout(8000);
                    await page.routeWebSocket("**/phone", socket => socket.close());
                    let busy = true;
                    const sends = [];
                    await page.route("**/phone", async route => {
                        const { method, id, body } = route.request().postDataJSON();
                        if (method === "phone.detail" && busy) {
                            delete body.known;
                            const postData = JSON.stringify({ method, id, body });
                            const reply = await (await route.fetch({ postData })).json();
                            reply.body.thread.status = "running";
                            delete reply.body.etag;
                            return route.fulfill({ json: reply });
                        }
                        if (method === "phone.send") {
                            sends.push(body.sendId);
                            if (sends.length === 1) {
                                const reply = await (await route.fetch()).json();
                                assert.equal(reply.body.queued, false);
                                return route.fulfill({ json: { id, error: "応答がタイムアウトしました" } });
                            }
                        }
                        return route.continue();
                    });
                    await page.goto(process.argv[1]);
                    await page.getByText("送信の確認", { exact: true }).click();
                    const queue = page.locator("#queue");
                    const retry = queue.getByRole("button", { name: "今すぐ送る" });
                    await queue.getByText("送信できませんでした").waitFor();
                    assert.equal(await retry.count(), 0);
                    busy = false;
                    await retry.waitFor();
                    if (shot) await page.screenshot({ path: shot, scale: "css" });
                    await retry.click();
                    await queue.getByText("キュー").waitFor({ state: "detached" });

                    const prompt = page.locator("#prompt");
                    const send = page.locator("#send");
                    await prompt.fill("もう一件");
                    await send.click();
                    await page.getByText("応答がタイムアウトしました").waitFor();
                    assert.equal(await prompt.innerText(), "もう一件");
                    await send.click();
                    await page.waitForFunction(() => !document.querySelector("#prompt").innerText);
                    await prompt.fill("もう一件");
                    await send.click();
                    await page.waitForFunction(() => !document.querySelector("#prompt").innerText);
                    assert.equal(sends.length, 3);
                    assert.ok(sends[0]);
                    assert.equal(sends[0], sends[1]);
                    assert.notEqual(sends[1], sends[2]);
                } finally { await browser.close(); }
            }
            run().catch(error => { console.error(error); process.exitCode = 1; });
        "##;
        let result = std::process::Command::new("node").args(["-e", script, &qr]).status().unwrap();
        assert!(result.success(), "WebKit queue retry failed");
    }

    fn image_session(home: &Path) -> Session {
        use hisyocode_core::{agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent, ThreadId, TurnOutcome},
            conversation_image::ConversationImage};
        use image::{Rgb, RgbImage};

        for (index, name, accent) in [
            (0, "blue.png", [65, 154, 232]),
            (1, "green.png", [57, 182, 134]),
            (2, "orange.png", [232, 142, 65]),
        ] {
            RgbImage::from_fn(720, 350, |x, y| {
                let bar = (x / 96).saturating_sub(1);
                if x >= 80 && x < 666 && x % 96 < 56 && y > 234 - (bar * 23 + index * 13) && y < 272 {
                    Rgb(accent)
                } else if (80..666).contains(&x) && (y + 20) % 55 == 0 {
                    Rgb([59, 68, 88])
                } else {
                    Rgb([29, 40, 61])
                }
            }).save(home.join(name)).unwrap();
        }
        std::fs::write(home.join("unsafe.svg"), b"<svg xmlns='http://www.w3.org/2000/svg'/>").unwrap();
        let id = ThreadId("images-test".into());
        let item = |id: &str, kind, text: &str| AgentEvent::Item {
            turn_id: "turn".into(), item_id: id.into(), phase: ItemPhase::Completed, kind,
            text: text.into(), exit_code: None, outcome: None,
        };
        let events = [
            AgentEvent::TurnStarted { turn_id: "turn".into() },
            item("user", ItemKind::UserMessage, "結果を画像で見せて"),
            item("assistant", ItemKind::AgentMessage, "比較結果です。\n\n![青いグラフ](blue.png) ![緑のグラフ][green]\n\n[green]: green.png"),
            item("tool", ItemKind::ToolCall, "スクリーンショット"),
            AgentEvent::OutputImages { turn_id: "turn".into(), item_id: "tool".into(),
                images: vec![ConversationImage::reference("orange.png", "ツール結果")], tool: true },
            item("last", ItemKind::AgentMessage, "ツールは上の画像を返しました。"),
            AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
        ].into_iter().enumerate().map(|(i, event)| ThreadEvent {
            thread_id: id.clone(), seq: i as u64 + 1, at_ms: i as u64 + 1, event,
        }).collect::<Vec<_>>();
        let mut session = fixture_session(&id.0, "画像の確認", AgentKind::Codex);
        session.cwd = Some(home.into());
        session.turns = hisyocode_core::event_replay::session_from_events(&id.0, None, &events).turns;
        session
    }

    #[test]
    fn phone_images_require_a_web_device_and_an_image_from_the_thread() {
        use hisyocode_core::{conversation_image::ConversationImage, session::TurnItem, threads::ThreadKey};
        let home = tempfile::tempdir().unwrap();
        let mut row = image_session(home.path());
        row.turns[0].items.push(TurnItem::OutputImages {
            images: vec![ConversationImage::reference("unsafe.svg", "")], tool: true,
        });
        let key = ThreadKey::of(&row).0;
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(row);
        let (server, _) = started_with(backend);
        let origin = format!("http://{}", server.local_addr());
        let web = crate::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
        let cookie = format!("hisyocode_web={}", web.token);
        let client = reqwest::blocking::Client::new();
        let reply = client.post(format!("{origin}/phone"))
            .header("origin", &origin).header("cookie", &cookie)
            .body(frame("detail", "phone.detail", serde_json::json!({"key": key})))
            .send().unwrap();
        let json: serde_json::Value = serde_json::from_slice(&reply.bytes().unwrap()).unwrap();
        let items = json.pointer("/body/turns/0/items").unwrap().as_array().unwrap();
        let assistant = items.iter().find(|item| item["kind"] == "assistant").unwrap();
        let text = assistant["text"].as_str().unwrap();
        assert!(!text.contains("blue.png") && !text.contains("green.png") && !text.contains("[green]:"));
        let image_id = assistant["images"][0]["id"].as_str().unwrap();
        let svg = items.last().unwrap()["images"][0]["id"].as_str().unwrap();
        let get = |path: &str, authenticated: bool| {
            let request = client.get(format!("{origin}{path}"));
            if authenticated { request.header("cookie", &cookie).send().unwrap() }
            else { request.send().unwrap() }
        };
        let original = format!("/phone/image/{image_id}");
        assert_eq!(get(&original, false).status(), 401);
        let image = get(&original, true);
        assert_eq!(image.status(), 200);
        assert_eq!(image.headers()["content-type"], "image/png");
        assert_eq!(image.headers()["cache-control"], "private, no-store");
        assert_eq!(image.bytes().unwrap().as_ref(), std::fs::read(home.path().join("blue.png")).unwrap());
        assert_eq!(get(&format!("/phone/thumbnail/{image_id}"), true).status(), 200);
        assert_eq!(get(&format!("/phone/image/{svg}"), true).status(), 404);
        assert_eq!(get("/phone/image/other/blue.png", true).status(), 404);
        assert_eq!(get(&format!("/phone/image/{}", "1".repeat(64)), true).status(), 404);
        crate::phone_auth::revoke(home.path(), &web.device_id).unwrap();
        assert_eq!(get(&original, true).status(), 401);
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_webkit_conversation_images() {
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        backend.insert_session(image_session(home.path()));
        let (server, _) = started_with(backend);
        let origin = format!("http://{}", server.local_addr());
        let invite = server.relay_claimer().issue_phone_invite().url(&origin);
        let status = std::process::Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-images.cjs"))
            .arg(invite).status().unwrap();
        assert!(status.success(), "WebKit conversation images failed");
    }

    fn workspace_fixture(home: &Path) -> PathBuf {
        let project = home.join("workspace-project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(project.join("README.md"), "# hello\n").unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "test@example.com"],
            vec!["config", "user.name", "Test"],
            vec!["add", "-A"],
            vec!["commit", "-q", "-m", "初期"],
        ] {
            assert!(hisyocode_core::sys::cmd("git").args(args).current_dir(&project).status().unwrap().success());
        }
        std::fs::write(project.join("notes.txt"), "メモ\n").unwrap();
        hisyocode_core::project_meta::set_name(home, &project, "作業場所").unwrap();
        project
    }

    #[test]
    fn phone_workspace_files_terminal_and_commit() {
        let home = tempfile::tempdir().unwrap();
        let project = workspace_fixture(home.path());
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let (server, _) = started_with(backend);
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let paired = crate::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
        let rpc = |method, body: serde_json::Value| {
            let response = client.post(format!("{origin}/phone"))
                .header("origin", &origin)
                .header("sec-fetch-site", "same-origin")
                .header("cookie", format!("hisyocode_web={}", paired.token))
                .body(frame("workspace", method, body))
                .send().unwrap();
            assert_eq!(response.status(), 200);
            serde_json::from_str::<RpcResponse>(&response.text().unwrap()).unwrap()
        };
        let place = serde_json::json!({ "cwd": project });
        let with = |extra: serde_json::Value| {
            let mut body = place.clone();
            body.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            body
        };
        let listing = rpc("phone.files", with(serde_json::json!({ "path": "" }))).body.unwrap();
        let names: Vec<_> = listing["entries"].as_array().unwrap().iter().map(|entry| entry["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["src", "notes.txt", "README.md"]);
        let file = rpc("phone.file", with(serde_json::json!({ "path": "src/main.rs" }))).body.unwrap();
        assert_eq!(file["text"], "fn main() {}\n");
        let archive = project.join("archive.zip");
        std::fs::write(&archive, b"PK\x05\x06\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0").unwrap();
        let opened = rpc("phone.file", with(serde_json::json!({ "path": "archive.zip" })));
        assert_eq!(opened.error.as_deref(), Some("このファイルは開けません"));
        assert!(opened.body.is_none());
        std::fs::remove_file(archive).unwrap();
        for path in ["../outside", "/etc/passwd", "src/../../x"] {
            assert!(rpc("phone.file", with(serde_json::json!({ "path": path }))).error.is_some(), "{path}");
        }
        assert!(rpc("phone.files", serde_json::json!({ "cwd": home.path() })).error.is_some());

        let terminal = rpc("phone.terminal", with(serde_json::json!({ "cols": 60, "rows": 24, "input": "echo shell-$((6*7))\r" }))).body.unwrap();
        assert_eq!(terminal["running"], true);
        let mut text = terminal["text"].as_str().unwrap_or_default().to_owned();
        for _ in 0..50 {
            if text.contains("shell-42") { break; }
            std::thread::sleep(Duration::from_millis(100));
            text = rpc("phone.terminal", place.clone()).body.unwrap()["text"].as_str().unwrap_or_default().to_owned();
        }
        assert!(text.contains("shell-42"), "{text}");

        let status = rpc("phone.git", place.clone()).body.unwrap();
        assert_eq!(status["files"][0]["path"], "notes.txt");
        assert!(rpc("phone.commit", with(serde_json::json!({ "message": " " }))).error.is_some());
        assert!(rpc("phone.commit", with(serde_json::json!({ "message": "メモを追加" }))).error.is_none());
        let status = rpc("phone.git", place).body.unwrap();
        assert_eq!(status["files"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn phone_workspace_review_scopes_hunks_and_repository_selection() {
        let home = tempfile::tempdir().unwrap();
        let project = workspace_fixture(home.path());
        let extra_home = tempfile::tempdir().unwrap();
        let extra = workspace_fixture(extra_home.path());
        std::fs::write(extra.join("extra.txt"), "追加\n").unwrap();
        hisyocode_core::project_repos::add_root(&project, extra.to_str().unwrap()).unwrap();
        let tracked = project.join("README.md");
        std::fs::write(&tracked, "# staged\n").unwrap();
        assert!(hisyocode_core::sys::cmd("git").args(["add", "--", "README.md"])
            .current_dir(&project).status().unwrap().success());
        std::fs::write(&tracked, "# unstaged\n").unwrap();

        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let (server, _) = started_with(backend);
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let paired = crate::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
        let rpc = |method, fields: serde_json::Value| {
            let mut body = fields;
            body["cwd"] = serde_json::json!(project);
            let response = client.post(format!("{origin}/phone"))
                .header("origin", &origin)
                .header("sec-fetch-site", "same-origin")
                .header("cookie", format!("hisyocode_web={}", paired.token))
                .body(frame("review", method, body))
                .send().unwrap();
            assert_eq!(response.status(), 200);
            serde_json::from_str::<RpcResponse>(&response.text().unwrap()).unwrap()
        };
        let working = rpc("phone.review", serde_json::json!({})).body.unwrap();
        assert_eq!(working["repositories"].as_array().unwrap().len(), 2);
        let paths: Vec<_> = working["files"].as_array().unwrap().iter()
            .map(|file| file["path"].as_str().unwrap()).collect();
        assert!(paths.contains(&"README.md") && paths.contains(&"notes.txt"));
        let staged = rpc("phone.review", serde_json::json!({ "scope": "staged" })).body.unwrap();
        assert_eq!(staged["files"].as_array().unwrap().len(), 1);
        let mut row = staged["files"][0].clone();
        let file_id = row.as_object_mut().unwrap().remove("id").unwrap();
        assert_eq!(row, serde_json::json!({ "path": "README.md", "added": 1, "removed": 1, "untracked": false }));
        for (scope, old, new) in [
            ("working", "# hello", "# unstaged"),
            ("staged", "# hello", "# staged"),
            ("unstaged", "# staged", "# unstaged"),
        ] {
            let file = rpc("phone.gitFile", serde_json::json!({ "scope": scope, "fileId": file_id })).body.unwrap();
            assert_eq!(file["hunks"][0]["header"], "@@ -1 +1 @@");
            assert_eq!(file["hunks"][0]["lines"], serde_json::json!([
                { "old": 1, "new": null, "mark": "-", "text": old },
                { "old": null, "new": 1, "mark": "+", "text": new },
            ]));
        }
        let other = rpc("phone.review", serde_json::json!({ "repository": working["repositories"][1] })).body.unwrap();
        assert_eq!(other["files"][0]["path"], "extra.txt");
        assert!(rpc("phone.review", serde_json::json!({ "repository": home.path() })).error.is_some());
        assert!(rpc("phone.gitFile", serde_json::json!({ "fileId": "../outside" })).error.is_some());
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_workspace_webkit() {
        let home = tempfile::tempdir().unwrap();
        let project = workspace_fixture(home.path());
        let extra_home = tempfile::tempdir().unwrap();
        let extra = workspace_fixture(extra_home.path());
        std::fs::rename(extra.join("notes.txt"), extra.join("extra.txt")).unwrap();
        hisyocode_core::project_repos::add_root(&project, extra.to_str().unwrap()).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
        let mut limits = hisyocode_core::usage_history::LimitCache::default();
        limits.merge(None, &Default::default(), "codex", None, &hisyocode_core::agent::UsageState::Known {
            snapshot: hisyocode_core::agent::RateLimitSnapshot { plan: None, windows: vec![
                hisyocode_core::agent::RateWindow {
                    label: "5h".into(), used_percent: 25.0, window_minutes: Some(300), resets_at_ms: Some(now + 3_600_000),
                },
            ] },
            at_ms: now,
        });
        limits.save(home.path()).unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let mut session = fixture_session("workspace", "Workspace thread", AgentKind::Codex);
        session.cwd = Some(project);
        session.turns.push(hisyocode_core::session::Turn {
            index: 0,
            status: hisyocode_core::session::TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: vec![
                hisyocode_core::session::TurnItem::UserMessage { text: "見て".into() },
                hisyocode_core::session::TurnItem::AssistantMessage { text: "[main.rs](src/main.rs:1) を直しました".into() },
            ],
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            usage: None,
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        backend.insert_session(session);
        let (server, _) = started_with(backend);
        let qr = server.relay_claimer().issue_phone_invite().url(&format!("http://{}", server.local_addr()));
        let status = hisyocode_core::sys::cmd("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-workspace.cjs"))
            .arg(qr)
            .status()
            .unwrap();
        assert!(status.success(), "WebKit workspace failed");
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_live_updates_webkit() {
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        for id in ["live", "done"] {
            backend.insert_session(fixture_session(id, id, AgentKind::Codex));
        }
        let (server, _) = started_with(backend);
        let qr = server.relay_claimer().issue_phone_invite().url(&format!("http://{}", server.local_addr()));
        let status = std::process::Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-live.cjs"))
            .arg(qr)
            .status()
            .unwrap();
        assert!(status.success(), "WebKit live updates failed");
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_tool_labels_webkit() {
        use hisyocode_core::session::{CommandEnd, Turn, TurnItem, TurnStatus};

        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
        for (id, title, complete) in [
            ("tools-running", "進行中のツール", false),
            ("tools-done", "完了したツール", true),
        ] {
            let mut session = fixture_session(id, title, AgentKind::Codex);
            session.updated_at = Some(now);
            session.turns.push(Turn {
                index: 0,
                status: if complete { TurnStatus::Completed } else { TurnStatus::Running },
                started_at: Some(now - 26_000),
                completed_at: complete.then_some(now),
                items: vec![
                    TurnItem::UserMessage { text: "テストの結果を見てください".into() },
                    TurnItem::OtherTool { name: r#"Monitor {"description":"テストの完了","timeout_ms":1800000}"#.into() },
                    TurnItem::Command {
                        command: r#"R=/home/operator/runs; cd "$R"; cargo test --workspace && cat result"#.into(),
                        context: Default::default(),
                        exit_code: complete.then_some(0),
                        output: None,
                        end: if complete { CommandEnd::Succeeded } else { CommandEnd::Unspecified },
                    },
                ],
                user_message_sends: Default::default(),
                tool_updates: Default::default(),
                event_ids: Default::default(),
                usage: None,
                reported_usage: Vec::new(),
                item_times: Default::default(),
                checkpoint: None,
            });
            backend.insert_session(session);
        }
        let (server, _) = started_with(backend);
        let qr = server.relay_claimer().issue_phone_invite().url(&format!("http://{}", server.local_addr()));
        let status = std::process::Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-tools.cjs"))
            .arg(qr)
            .status()
            .unwrap();
        assert!(status.success(), "WebKit tool labels failed");
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_webkit_smoke() {
        let home = tempfile::tempdir().unwrap();
        let slow_home = tempfile::tempdir().unwrap();
        let ip = std::env::var("HISYOCODE_WEBKIT_BIND")
            .unwrap_or_else(|_| "127.0.0.1".into())
            .parse::<IpAddr>()
            .unwrap();
        let addr = SocketAddr::new(ip, 0);
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        backend.insert_session(fixture_session("web", "Web thread", AgentKind::Codex));
        let server = Server::bind(addr, OsIssuer, backend, Arc::new(SystemTime::now)).unwrap();
        let (entered, mut scanning) = mpsc::channel();
        let (release, blocked) = mpsc::channel();
        let slow = Server::bind(
            addr,
            OsIssuer,
            BlockedScan { home: slow_home.path().to_owned(), entered, release: Mutex::new(blocked) },
            Arc::new(SystemTime::now),
        ).unwrap();
        let qr = |addr: SocketAddr, invite: PhoneInvite| invite.url(&format!("http://{addr}"));
        std::thread::scope(|scope| {
            let scanning = &mut scanning;
            scope.spawn(move || {
                if scanning.recv_timeout(Duration::from_secs(15)).is_ok() {
                    thread::sleep(Duration::from_secs(2));
                    release.send(()).unwrap();
                }
                drop(release);
            });
            let status = std::process::Command::new("node")
                .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-smoke.cjs"))
                .arg(qr(server.local_addr(), server.relay_claimer().issue_phone_invite()))
                .arg(qr(slow.local_addr(), slow.relay_claimer().issue_phone_invite()))
                .status()
                .unwrap();
            assert!(status.success(), "WebKit smoke failed");
        });
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_webkit_long_thread() {
        use crate::phone_sidebar::{PhoneSidebar, SidebarSection, SidebarSnapshot, SidebarThread};
        use hisyocode_core::session::{ItemTime, Turn, TurnItem, TurnStatus};
        use hisyocode_core::threads::ThreadKey;

        // The page only moves away from addresses other than loopback.
        let ip = std::env::var("HISYOCODE_WEBKIT_BIND").ok().and_then(|ip| ip.parse::<Ipv4Addr>().ok())
            .or_else(|| hisyocode_core::sys::listen_ips().iter().flatten().filter_map(|ip| ip.parse::<Ipv4Addr>().ok())
                .find(|&ip| is_rfc1918(ip) || is_tailnet(ip)))
            .expect("a private address");
        let home = tempfile::tempdir().unwrap();
        let now = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
        let turn = |items: Vec<TurnItem>| Turn {
            index: 0, status: TurnStatus::Running, started_at: Some(now - 41 * 3_600_000), completed_at: None, items,
            item_times: Default::default(), user_message_sends: Default::default(), tool_updates: Default::default(),
            event_ids: Default::default(), usage: None, reported_usage: Vec::new(), checkpoint: None,
        };
        let mut asleep = fixture_session("asleep", "Asleep", AgentKind::Codex);
        let mut items = Vec::new();
        for n in 0..3_000 {
            items.push(TurnItem::Command {
                command: format!("cat {n}"), context: Default::default(), exit_code: Some(0), end: Default::default(),
                output: Some("出力".repeat(if n % 500 == 0 { 200_000 } else { 100 })),
            });
            items.push(TurnItem::AssistantMessage { text: format!("reply {n:05}") });
        }
        items.push(TurnItem::OtherTool { name: "sleep".into() });
        let mut row = turn(items);
        let sleep = row.items.len() - 1;
        let since = now - 46 * 60_000 - 30_000;
        row.item_times.insert(sleep, ItemTime { started_at: since, updated_at: since });
        row.tool_updates.insert(sleep, serde_json::from_value(serde_json::json!({ "order": 1, "finished": false })).unwrap());
        asleep.turns = vec![row];
        let mut unopened = fixture_session("unopened", "Unopened", AgentKind::Codex);
        unopened.turns = vec![turn(vec![TurnItem::AssistantMessage { text: "short reply".into() }])];
        let sessions = vec![asleep, unopened];
        let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
        let sidebar = PhoneSidebar::default();
        sidebar.publish(SidebarSnapshot {
            host_pins: true, collapsed_sections: Default::default(), groups: Vec::new(),
            sections: vec![SidebarSection {
                id: "working".into(), name: "実行中".into(), group: None, unread_count: 0,
                threads: sessions.iter().zip(&keys).map(|(session, key)| SidebarThread {
                    key: key.clone(), thread_id: session.id.0.clone(), title: session.title.clone().unwrap(),
                    provider: "codex".into(), agent: "Codex".into(), subtitle: String::new(),
                    status: "running", status_label: "実行中", status_hint: None,
                    unread: false, unread_children: 0, pin: None, active: true, depth: 0, children_open: None,
                    origin_group: None, origin_kind: "working",
                    started_at: session.turns[0].started_at, elapsed: None,
                    sleeping_since: hisyocode_core::tool_view::sleeping_since(&session.turns[0]), sleeping: None,
                    completed_at: None, completed_ago: None,
                }).collect(),
            }],
            projects: Vec::new(), sessions: Arc::new(sessions), thread_keys: keys.iter().cloned().collect(),
            project_boards: Default::default(), history: None,
        });
        // Another host name keeps the cookies of the two addresses apart.
        let https = format!("https://localhost:{}", TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port());
        sidebar.set_https_origin(Some(https.clone()));
        let mut backend = MemoryBackend::new();
        backend.set_now(now);
        backend.phone_home = Some(home.path().to_owned());
        backend.phone_sidebar = Some(sidebar);
        let server = Server::bind(SocketAddr::new(IpAddr::V4(ip), 0), OsIssuer, backend, Arc::new(SystemTime::now)).unwrap();
        let qr = server.relay_claimer().issue_phone_invite().url(&format!("http://{}", server.local_addr()));
        let status = std::process::Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/webkit-long-thread.cjs")).args([qr, https]).status().unwrap();
        assert!(status.success(), "WebKit long thread failed");
    }

    #[test]
    fn phone_qr_expires_and_can_only_enroll_one_device() {
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let (server, _) = started_with(backend);
        let port = server.local_addr().port();
        let codes = server.relay_claimer();
        let enroll = |code: &PairingCode| {
            let request = format!(
                "GET /pair HTTP/1.1\r\nHost: 127.0.0.1\r\n{PAIR_HEADER}: {}\r\n{SCOPE_HEADER}: phone\r\nx-hisyocode-device-name: iPhone\r\n\r\n",
                code_text(code),
            );
            http_exchange(port, &request).0
        };
        let expired = codes.issue_phone_invite();
        lock(&server.phone_invite).as_mut().unwrap().expires = std::time::Instant::now();
        assert_eq!(enroll(&expired.code), 401);
        assert!(!expired.paired());

        let invite = codes.issue_phone_invite();
        assert_eq!(http_pair(port, &invite.code, "write").0, 401);
        assert_eq!(enroll(&invite.code), 200);
        assert!(invite.paired());
        assert_eq!(enroll(&invite.code), 401);
        let devices = crate::phone_auth::list(home.path()).unwrap();
        assert_eq!(devices.len(), 1);
        assert!(devices[0].kind == Some(DeviceKind::App));
        assert!(devices[0].last_seen.is_some());
    }

    #[test]
    fn phone_pairing_survives_server_restart_and_revoke_applies_to_open_socket() {
        let home = tempfile::tempdir().unwrap();
        let configured_backend = || {
            let mut backend = MemoryBackend::new();
            backend.phone_home = Some(home.path().to_path_buf());
            backend.insert_session(fixture_session("s1", "Review", AgentKind::Codex));
            backend
        };
        let (mut server, _) = started_with(configured_backend());
        let port = server.local_addr().port();
        let share = server.relay_claimer().issue_share_ticket();
        let raw = format!(
            "GET /pair HTTP/1.1\r\nHost: 127.0.0.1\r\n{PAIR_HEADER}: {share}\r\n{SCOPE_HEADER}: phone\r\nx-hisyocode-device-name: %E7%A7%98%E6%9B%B8\r\n\r\n"
        );
        let (status, bytes) = http_exchange(port, &raw);
        assert_eq!(status, 200);
        let paired: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let token = paired["token"].as_str().unwrap();
        let id = paired["deviceId"].as_str().unwrap();
        assert_eq!(crate::phone_auth::list(home.path()).unwrap()[0].name, "秘書");
        let devices = std::fs::read_to_string(home.path().join(".hisyocode/phone-devices.json")).unwrap();
        assert!(!devices.contains(token));
        assert_eq!(http_exchange(port, &raw).0, 401);
        let status_reply = frame("list", "phone.list", serde_json::json!({}));
        let http_list = |port: u16, token: &str| http_exchange(port, &format!(
            "POST /phone HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{status_reply}",
            status_reply.len()
        ));
        assert_eq!(http_list(port, &share).0, 401);
        let headers = || Some(header_value(&format!("Bearer {token}")));
        assert!(dial(port, "/", headers()).is_err());
        let legacy = ticket_for(&server);
        let mut browser = dial(port, "/", Some(bearer_header(&legacy))).unwrap();
        send_text(&mut browser, &frame("list", "sessions.list", serde_json::json!({})));
        assert!(read_response(&mut browser).error.is_none());
        drop(browser);
        server.shutdown();

        let (server, _) = started_with(configured_backend());
        let port = server.local_addr().port();
        assert_eq!(http_list(port, token).0, 200);
        let mut socket = dial(port, "/phone", headers()).unwrap();
        send_text(&mut socket, &status_reply);
        assert_eq!(read_response(&mut socket).body.unwrap()[0]["threads"][0]["key"], "codex/s1");
        send_text(&mut socket, &frame("write", "agent.start", serde_json::json!({})));
        assert_eq!(read_response(&mut socket).error.as_deref(), Some("unknown method"));
        crate::phone_auth::revoke(home.path(), id).unwrap();
        send_text(&mut socket, &status_reply);
        assert_eq!(read_response(&mut socket).error.as_deref(), Some("unauthorized"));
        assert_eq!(http_list(port, token).0, 401);
        assert!(matches!(dial(port, "/phone", headers()),
            Err(tungstenite::Error::Http(response)) if response.status() == StatusCode::UNAUTHORIZED));
    }

    #[test]
    fn webapp_serves_anonymous_shell_and_requires_device_auth_for_rpc() {
        let (server, _) = started();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        for (path, mime, prefix) in [
            ("/", "text/html", &b"<!doctype html>"[..]),
            ("/webapp/app.js", "text/javascript", &b"const "[..]),
            (
                "/webapp/markdown.js",
                "text/javascript",
                &b"function node("[..],
            ),
            ("/webapp/app.css", "text/css", &b":root"[..]),
            ("/webapp/manifest.webmanifest", "application/manifest+json", &b"{"[..]),
            ("/webapp/icon-192.png", "image/png", &b"\x89PNG"[..]),
            ("/webapp/icon-512.png", "image/png", &b"\x89PNG"[..]),
            ("/webapp/sw.js", "text/javascript", &b"const CACHE = \"hisyocode-shell-"[..]),
        ] {
            let reply = client.get(format!("{origin}{path}")).send().unwrap();
            assert_eq!(reply.status(), 200, "{path}");
            assert!(reply.headers()["content-type"].to_str().unwrap().starts_with(mime));
            assert!(!reply.headers().contains_key("access-control-allow-origin"));
            if path == "/webapp/sw.js" {
                assert_eq!(reply.headers()["service-worker-allowed"], "/");
            }
            assert!(reply.bytes().unwrap().starts_with(prefix), "{path}");
        }
        for method in [
            "phone.list",
            "phone.options",
            "phone.rename",
            "phone.archive",
            "phone.turnDiff",
        ] {
            let body = frame("web", method, serde_json::json!({}));
            let reply = client
                .post(format!("{origin}/phone"))
                .body(body)
                .send()
                .unwrap();
            assert_eq!(reply.status(), 401, "{method}");
            assert_eq!(reply.headers()["cache-control"], "no-store");
        }
        assert!(dial(server.local_addr().port(), "/phone", None).is_err());
    }

    #[test]
    fn phone_reads_omit_a_body_the_page_already_has() {
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(fixture_session("web", "Web thread", AgentKind::Codex));
        let (server, _) = started_with(backend);
        let web = crate::phone_auth::issue(home.path(), "スマホ".into(), "PC".into(), DeviceKind::Web).unwrap();
        let detail = |known: Option<&str>| {
            let mut body = serde_json::json!({ "key": "codex/web" });
            if let Some(known) = known {
                body["known"] = known.into();
            }
            let reply = phone_response(&server.shared, &web.token, frame("detail", "phone.detail", body).as_bytes(), DeviceKind::Web, false);
            assert_eq!(reply.error, None);
            reply.body.unwrap()
        };
        let first = detail(None);
        let etag = first["etag"].as_str().unwrap();
        assert_eq!(first["thread"]["title"], "Web thread");
        // Pages that do not send `known` keep receiving the whole body.
        assert_eq!(detail(None), first);
        assert_eq!(detail(Some(etag)), serde_json::json!({ "unchanged": true, "etag": etag }));

        let body = serde_json::json!({ "key": "codex/web", "title": "Renamed" });
        let reply = phone_response(&server.shared, &web.token, frame("rename", "phone.rename", body).as_bytes(), DeviceKind::Web, false);
        assert_eq!(reply.error, None);
        let renamed = detail(Some(etag));
        assert_eq!(renamed["thread"]["title"], "Renamed");
        assert_ne!(renamed["etag"], first["etag"]);
    }

    #[test]
    fn phone_http_compresses_text_for_clients_that_accept_gzip() {
        use std::io::Read;

        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        for index in 0..40 {
            backend.insert_session(fixture_session(&format!("web-{index}"), "Web thread", AgentKind::Codex));
        }
        let (server, _) = started_with(backend);
        let token = crate::phone_auth::issue(home.path(), "スマホ".into(), "PC".into(), DeviceKind::App).unwrap().token;
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        let unpack = |reply: reqwest::blocking::Response| {
            assert_eq!(reply.headers()["content-encoding"], "gzip");
            assert_eq!(reply.headers()["vary"], "Accept-Encoding");
            let packed = reply.bytes().unwrap();
            let mut text = Vec::new();
            flate2::read::GzDecoder::new(&packed[..]).read_to_end(&mut text).unwrap();
            assert!(packed.len() < text.len());
            text
        };
        for path in ["/webapp/app.js", "/webapp/sw.js"] {
            let plain = client.get(format!("{origin}{path}")).send().unwrap();
            assert!(!plain.headers().contains_key("content-encoding"), "{path}");
            let packed = client.get(format!("{origin}{path}")).header("accept-encoding", "gzip, deflate, br").send().unwrap();
            assert_eq!(unpack(packed), plain.bytes().unwrap(), "{path}");
        }
        let icon = client.get(format!("{origin}/webapp/icon-192.png")).header("accept-encoding", "gzip").send().unwrap();
        assert!(!icon.headers().contains_key("content-encoding"));
        let list = client.post(format!("{origin}/phone")).header("accept-encoding", "gzip")
            .bearer_auth(&token).body(frame("list", "phone.list", serde_json::json!({}))).send().unwrap();
        assert!(String::from_utf8(unpack(list)).unwrap().contains("Web thread"));
    }

    #[test]
    fn http_page_moves_its_pairing_to_the_https_origin_once() {
        let home = tempfile::tempdir().unwrap();
        let sidebar = crate::phone_sidebar::PhoneSidebar::default();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        backend.phone_sidebar = Some(sidebar.clone());
        let (server, _) = started_with(backend);
        let base = format!("http://{}", server.local_addr());
        let https_origin = "https://pc.example.ts.net";
        let client = reqwest::blocking::Client::new();
        let device = crate::phone_auth::issue(home.path(), "iPhone".into(), "PC".into(), DeviceKind::Web).unwrap();
        let cookie = format!("hisyocode_web={}", device.token);
        let secure = |origin: &str, site: &str, cookie: &str, body: &'static str| {
            let reply = client.post(format!("{base}/phone/secure")).header("origin", origin)
                .header("sec-fetch-site", site).header("cookie", cookie).body(body).send().unwrap();
            (reply.status().as_u16(), serde_json::from_str::<serde_json::Value>(&reply.text().unwrap()).unwrap())
        };
        let policy = || client.get(&base).send().unwrap().headers()["content-security-policy"].to_str().unwrap().to_owned();

        assert_eq!(secure(&base, "same-origin", &cookie, "{\"move\":true}").1, serde_json::json!({ "origin": null, "code": null }));
        assert!(!policy().contains("https://"));
        sidebar.set_https_origin(Some(https_origin.into()));
        assert!(policy().contains(&format!("connect-src 'self' ws: wss: {https_origin};")));
        assert_eq!(secure("https://other.test", "cross-site", &cookie, "{}").0, 401);
        assert_eq!(secure(https_origin, "same-origin", &cookie, "{}").0, 401, "an HTTPS page has nowhere to move");
        assert_eq!(secure(&base, "same-origin", &cookie, "{}").1["code"], serde_json::Value::Null);
        assert_eq!(secure(&base, "same-origin", "", "{\"move\":true}").1["code"], serde_json::Value::Null);
        let code = secure(&base, "same-origin", &cookie, "{\"move\":true}").1["code"].as_str().unwrap().to_owned();

        let pair = |origin: &str| client.post(format!("{base}/pair")).header("origin", origin)
            .header("sec-fetch-site", "same-origin").header(PAIR_HEADER, &code).header(SCOPE_HEADER, "phone")
            .header("x-hisyocode-device-name", "iPhone").send().unwrap();
        assert_eq!(pair(&base).status(), 401, "the code only works over HTTPS");
        let moved = pair(https_origin);
        assert_eq!(moved.status(), 200);
        let moved_cookie = moved.headers()["set-cookie"].to_str().unwrap().to_owned();
        assert!(moved_cookie.ends_with("; Secure"));
        assert_eq!(pair(https_origin).status(), 401);

        let devices = crate::phone_auth::list(home.path()).unwrap();
        assert_eq!(devices.len(), 1, "the phone keeps its registration");
        assert_eq!(devices[0].id, device.device_id);
        let token = moved_cookie.split(';').next().unwrap().strip_prefix("hisyocode_web=").unwrap();
        assert!(phone_device(Some(home.path()), token, DeviceKind::Web).is_some());
        assert!(phone_device(Some(home.path()), &device.token, DeviceKind::Web).is_none());
    }

    #[test]
    fn webapp_pairs_with_a_cookie_and_checks_origin_and_revocation() {
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        backend.insert_session(fixture_session("web", "Web thread", AgentKind::Codex));
        let (server, _) = started_with(backend);
        let addr = server.local_addr();
        let base = format!("http://{addr}");
        let https_origin = "https://pc.example.ts.net";
        let client = reqwest::blocking::Client::new();
        let ticket = server.relay_claimer().issue_share_ticket();
        let pair = |origin, site| client.post(format!("{base}/pair"))
            .header("origin", origin)
            .header("sec-fetch-site", site)
            .header(PAIR_HEADER, &ticket)
            .header(SCOPE_HEADER, "phone")
            .header("x-hisyocode-device-name", "Safari")
            .send().unwrap();
        assert_eq!(pair("https://other.test", "cross-site").status(), 401);
        let paired = pair(https_origin, "same-origin");
        assert_eq!(paired.status(), 200);
        let cookie = paired.headers()["set-cookie"].to_str().unwrap();
        assert!(cookie.contains("HttpOnly; SameSite=Strict"));
        assert!(cookie.ends_with("; Secure"));
        let token = cookie.split(';').next().unwrap().to_owned();
        let data: serde_json::Value = serde_json::from_str(&paired.text().unwrap()).unwrap();
        assert!(data.get("token").is_none());
        assert_eq!(pair(https_origin, "same-origin").status(), 401);
        let rpc = |origin: &str, site, method| client.post(format!("{base}/phone"))
            .header("origin", origin)
            .header("sec-fetch-site", site)
            .header("cookie", &token)
            .body(frame("web", method, serde_json::json!({})))
            .send().unwrap();
        assert_eq!(rpc("https://other.test", "cross-site", "phone.list").status(), 401);
        assert_eq!(rpc("https://other.pc.example.ts.net", "same-site", "phone.list").status(), 401);
        assert_eq!(rpc(&base, "same-origin", "phone.webPushStatus").status(), 401);
        assert_eq!(rpc(https_origin, "same-origin", "phone.webPushStatus").status(), 200);
        assert!(rpc(&base, "same-origin", "phone.list").text().unwrap().contains("Web thread"));
        let open = |origin: &str, site: &str| {
            let mut request = format!("ws://{addr}/phone").into_client_request().unwrap();
            request.headers_mut().insert("origin", header_value(origin));
            request.headers_mut().insert("cookie", header_value(&token));
            request.headers_mut().insert("sec-fetch-site", header_value(site));
            tungstenite::connect(request)
        };
        assert!(open("https://other.test", "cross-site").is_err());
        let (mut socket, _) = open(&base, "same-origin").unwrap();
        let list = frame("web", "phone.list", serde_json::json!({}));
        socket.send(Message::text(list.clone())).unwrap();
        assert!(socket.read().unwrap().to_text().unwrap().contains("Web thread"));
        crate::phone_auth::revoke(home.path(), data["deviceId"].as_str().unwrap()).unwrap();
        socket.send(Message::text(list)).unwrap();
        assert!(socket.read().unwrap().to_text().unwrap().contains(UNAUTHORIZED));
        assert_eq!(rpc(&base, "same-origin", "phone.list").status(), 401);
    }

    #[test]
    fn webapp_cookie_requests_restore_missing_device_metadata() {
        let home = tempfile::tempdir().unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_path_buf());
        let (server, _) = started_with(backend);
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::builder().no_proxy().build().unwrap();
        let invite = server.relay_claimer().issue_share_ticket();
        let pair = client.post(format!("{origin}/pair"))
            .header("origin", &origin)
            .header(PAIR_HEADER, invite)
            .header(SCOPE_HEADER, "phone")
            .header("x-hisyocode-device-name", "iPhone%20%C2%B7%20%E3%82%A6%E3%82%A7%E3%83%96%E3%82%A2%E3%83%97%E3%83%AA")
            .send().unwrap();
        assert_eq!(pair.status(), 200);
        let cookie = pair.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        let devices = crate::phone_auth::list(home.path()).unwrap();
        assert_eq!(devices[0].name, "iPhone · ウェブアプリ");
        assert!(devices[0].kind == Some(DeviceKind::Web) && devices[0].last_seen.is_some());

        let path = home.path().join(".hisyocode/phone-devices.json");
        let mut persisted: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let legacy = persisted[0].as_object_mut().unwrap();
        legacy.remove("kind");
        legacy.remove("lastSeen");
        std::fs::write(&path, persisted.to_string()).unwrap();

        let response = client.post(format!("{origin}/phone"))
            .header("origin", &origin)
            .header("cookie", cookie)
            .body(frame("web", "phone.status", serde_json::json!({})))
            .send().unwrap();
        assert_eq!(response.status(), 200);
        let devices = crate::phone_auth::list(home.path()).unwrap();
        assert!(devices[0].kind == Some(DeviceKind::Web) && devices[0].last_seen.unwrap() > 0);
    }

    #[test]
    fn webapp_push_registration_persists_and_can_be_removed() {
        let home = tempfile::tempdir().unwrap();
        let start = || {
            let mut backend = MemoryBackend::new();
            backend.phone_home = Some(home.path().to_path_buf());
            started_with(backend).0
        };
        let paired = crate::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), crate::phone_auth::DeviceKind::Web).unwrap();
        let client = reqwest::blocking::Client::new();
        let rpc = |server: &Server<OsIssuer, MemoryBackend>, method, value: serde_json::Value| {
            let base = format!("http://{}", server.local_addr());
            let response = client.post(format!("{base}/phone"))
                .header("origin", "https://pc.example.ts.net")
                .header("sec-fetch-site", "same-origin")
                .header("cookie", format!("hisyocode_web={}", paired.token))
                .body(frame("web", method, value))
                .send().unwrap();
            let status = response.status().as_u16();
            let json: serde_json::Value = serde_json::from_str(&response.text().unwrap()).unwrap();
            (status, json)
        };
        let mut server = start();
        let initial = rpc(&server, "phone.webPushStatus", serde_json::json!({}));
        assert_eq!(initial.0, 200);
        assert_eq!(initial.1["body"]["registered"], false);
        let subscription = crate::web_push::test_subscription();
        let registered = rpc(&server, "phone.webPush", serde_json::json!({ "subscription": subscription }));
        assert_eq!(registered.1["body"]["ok"], true);
        let mut unrelated = subscription.clone();
        unrelated["endpoint"] = "https://web.push.apple.com.example.net/private".into();
        let denied = rpc(&server, "phone.webPush", serde_json::json!({ "subscription": unrelated }));
        assert_eq!(denied.1["error"], "通知の登録に失敗");
        server.shutdown();

        let server = start();
        let current = rpc(&server, "phone.webPushStatus", serde_json::json!({}));
        assert_eq!(current.1["body"]["publicKey"], initial.1["body"]["publicKey"]);
        assert_eq!(current.1["body"]["registered"], true);
        let removed = rpc(&server, "phone.webPush", serde_json::json!({ "subscription": null }));
        assert_eq!(removed.1["body"]["ok"], true);
        assert!(crate::phone_auth::list(home.path()).unwrap()[0].web_push.is_none());
        let current = rpc(&server, "phone.webPushStatus", serde_json::json!({}));
        assert_eq!(current.1["body"]["registered"], false);
    }

    #[test]
    fn webapp_can_send_and_decide_approvals_over_lan_http() {
        use hisyocode_core::session::{ApprovalKind, ApprovalRequest};
        let home = tempfile::tempdir().unwrap();
        let paired = crate::phone_auth::issue(home.path(), "Safari".into(), "PC".into(), crate::phone_auth::DeviceKind::Web).unwrap();
        let mut backend = MemoryBackend::new();
        backend.phone_home = Some(home.path().to_owned());
        let mut composer = fixture_session("send", "送信する会話", AgentKind::Codex);
        composer.cwd = Some("project".into());
        backend.insert_session(composer);
        let mut pending = fixture_session("review", "承認する会話", AgentKind::Codex);
        pending.cwd = Some("project".into());
        for id in ["safe-a", "safe-b"] {
            pending.pending_approvals.push(ApprovalRequest {
                kind: ApprovalKind::Command,
                detail: "テストの承認".into(),
                requested_at: None,
                call_id: id.into(),
            });
        }
        backend.insert_session(pending);
        let (server, _) = started_with(backend);
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        let rpc = |method, payload| {
            let response = client.post(format!("{origin}/phone"))
                .header("origin", &origin)
                .header("cookie", format!("hisyocode_web={}", paired.token))
                .body(frame("web", method, payload))
                .send().unwrap();
            assert_eq!(response.status(), 200);
            let reply: serde_json::Value = serde_json::from_str(&response.text().unwrap()).unwrap();
            assert!(reply["error"].is_null(), "{reply}");
            reply
        };
        let detail = rpc("phone.detail", serde_json::json!({ "key": "codex/review" }));
        assert_eq!(detail["body"]["approvals"].as_array().unwrap().len(), 2);
        for (id, allow) in [("safe-a", true), ("safe-b", false)] {
            rpc("phone.approve", serde_json::json!({ "key": "codex/review", "id": id, "allow": allow }));
        }
        let sent = rpc("phone.send", serde_json::json!({
            "key": "codex/send", "parts": [{ "type": "text", "text": "テスト送信" }], "options": {},
        }));
        assert_eq!(sent["body"]["queued"], false);
        rpc(
            "phone.rename",
            serde_json::json!({ "key": "codex/send", "title": "確認メモ" }),
        );
        let named = rpc("phone.detail", serde_json::json!({ "key": "codex/send" }));
        assert_eq!(named["body"]["thread"]["title"], "確認メモ");
        rpc("phone.archive", serde_json::json!({ "key": "codex/send" }));
        let listed = rpc("phone.list", serde_json::json!({}));
        assert_eq!(listed["body"][0]["threads"].as_array().unwrap().len(), 1);
        server.with_backend(|backend| {
            assert_eq!(backend.recorded_sends()[0].text, "テスト送信");
            let decisions = backend.recorded_decides().iter().map(|item| item.action.as_str()).collect::<Vec<_>>();
            assert_eq!(decisions, ["allow", "deny"]);
            let key = hisyocode_core::threads::ThreadKey("codex/send".into());
            assert!(matches!(
                backend.threads().threads[&key].placement,
                hisyocode_core::threads::Placement::Archived { .. }
            ));
        });
    }

    #[test]
    fn phone_writes_are_classified_and_read_ticket_cannot_call_them() {
        let (server, _) = started();
        let ticket = read_ticket_for(&server);
        let mut socket = dial(server.local_addr().port(), "/", Some(bearer_header(&ticket))).unwrap();
        for method in crate::phone_rpc::PHONE_WRITES {
            assert!(write_method(method));
            send_text(&mut socket, &frame("write", method, serde_json::json!({})));
            assert_eq!(read_response(&mut socket).error.as_deref(), Some("read only"));
        }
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
        let _home = crate::backend::IsolatedHome::new();
        let (server, _) = started();
        let port = server.local_addr().port();
        let shared = &server.shared;
        let ticket = shared.mcp_auth.issue_bearer("test", Scope::Read, (shared.clock)()).unwrap();
        let (status, listed) = http_mcp(port, &ticket, r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        assert_eq!(status, 200);
        let tools = listed["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 10);
        for name in ["hisyocode_project_status", "hisyocode_project_task_start", "hisyocode_project_task_send", "hisyocode_project_task_close"] {
            assert!(!tools.iter().any(|tool| tool["name"] == name));
        }
        assert!(tools.iter().any(|tool| tool["name"] == "hisyocode_project_memory_read"));
        assert!(!tools.iter().any(|tool| tool["name"] == "hisyocode_project_memory_save"));
        assert!(!tools.iter().any(|tool| tool["name"] == "hisyocode_project_memory_delete"));
        assert!(tools.iter().any(|tool| tool["name"] == "hisyocode_settings_list"));
        assert!(!tools.iter().any(|tool| tool["name"] == "hisyocode_settings_set"));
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
        let shared = &server.shared;
        let token = shared.mcp_auth.issue_bearer("test", crate::mcp_auth::Scope::Read, (shared.clock)()).unwrap();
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
    fn desktop_shutdown_waits_for_start_turn_and_approval() {
        use hisyocode_core::agent::{
            Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest,
            Availability, Capabilities, FakeAdapter, FakeRule, FakeScript, Live, ProviderId,
            RunStatus, SessionStatus, StartParams, Supervisor, TurnOutcome,
        };
        use hisyocode_core::agent::supervisor_rpc::SupervisorCall;
        use serde_json::json;

        struct GatedStart {
            fake: FakeAdapter,
            entered: mpsc::Sender<()>,
            release: Mutex<mpsc::Receiver<()>>,
        }
        impl Adapter for GatedStart {
            fn id(&self) -> ProviderId { self.fake.id() }
            fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
            fn probe(&self) -> Availability { self.fake.probe() }
            fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
                self.entered.send(()).unwrap();
                lock(&self.release).recv_timeout(IO_TIMEOUT).unwrap();
                self.fake.start(params, events)
            }
        }

        let _home = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let mut script = FakeScript::new("desktop-update");
        script.rules.extend([
            FakeRule {
                text: "run".into(),
                events: vec![AgentEvent::TurnStarted { turn_id: "turn".into() }],
            },
            FakeRule {
                text: "ask".into(),
                events: vec![
                    AgentEvent::Status { status: RunStatus::WaitingApproval },
                    AgentEvent::Approval { request: ApprovalRequest {
                        id: "approval".into(), turn_id: "turn".into(), item_id: None,
                        kind: ApprovalKind::Command { command: "echo fixture".into(), cwd: home.display().to_string() },
                        detail: None, reason: None, diff: None,
                    }},
                    AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
                ],
            },
        ]);
        let (entered, starting) = mpsc::channel();
        let (proceed, release) = mpsc::channel();
        let supervisor = Supervisor::new(vec![Arc::new(GatedStart {
            fake: FakeAdapter::new(script), entered, release: Mutex::new(release),
        })]);
        let (link, token) = hisyocode_core::links::background_credential().unwrap();
        let server = Server::bind_with_links(
            (Ipv4Addr::LOCALHOST, 0).into(), OsIssuer, MemoryBackend::with_supervisor(supervisor.handle()),
            Arc::new(SystemTime::now), crate::mcp_auth::Authorization::memory(), Some(link),
        ).unwrap();
        let port = server.local_addr().port();
        let rpc = |method, params| {
            let body = json!({"id":method,"method":method,"body":params}).to_string();
            let auth = crate::link_identity::authorization(&token, "POST", "/rpc", body.as_bytes()).unwrap();
            let (status, response) = http_exchange(port, &format!(
                "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: {auth}\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ));
            assert_eq!(status, 200);
            let response: RpcResponse = serde_json::from_slice(&response).unwrap();
            assert_eq!(response.error, None, "{response:?}");
            response.body.unwrap()
        };
        let thread = thread::scope(|scope| {
            let start = scope.spawn(|| {
                let (status, response) = supervisor_http(port, &token, &SupervisorCall::Start {
                    provider: ProviderId("fake".into()),
                    params: StartParams {
                        project: None, cwd: home.clone(), location: Default::default(), account_profile: None,
                        side_session: false, additional_folders: Vec::new(), initial_prompt: None, model: None,
                        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
                        resume_native_id: None, fork_from_native_id: None, service_tier: None, effort: None,
                    },
                });
                assert_eq!(status, 200);
                let response: RpcResponse = serde_json::from_slice(&response).unwrap();
                assert_eq!(response.error, None, "{response:?}");
                serde_json::from_value::<Result<hisyocode_core::agent::ThreadId, AgentError>>(response.body.unwrap())
                    .unwrap().unwrap()
            });
            starting.recv_timeout(IO_TIMEOUT).unwrap();
            assert_eq!(lock(&server.shared.desktop_work).requests, 1);
            assert_eq!(rpc(crate::SUPERVISOR_CALL, json!({"op":"snapshot","probeProviders":false}))["Ok"]["threads"], json!([]));
            assert_eq!(rpc(crate::DESKTOP_SHUTDOWN_WHEN_IDLE, json!({}))["ok"], true);
            assert!(!server.stop_desktop_when_idle());
            proceed.send(()).unwrap();
            start.join().unwrap()
        });
        let until = |status, approval_pending| {
            let deadline = Instant::now() + IO_TIMEOUT;
            while supervisor.status(&thread) != Some(status)
                || supervisor.pending_ids(&thread).unwrap().is_some_and(|ids| ids.contains("approval")) != approval_pending
            {
                assert!(Instant::now() < deadline, "waiting for {status:?}");
                thread::sleep(Duration::from_millis(10));
            }
        };
        rpc("agent.send", json!({"threadId":thread,"text":"run"}));
        until(SessionStatus::Running, false);
        assert!(!server.stop_desktop_when_idle());
        rpc("agent.send", json!({"threadId":thread,"text":"ask"}));
        until(SessionStatus::WaitingApproval, true);
        assert!(!server.stop_desktop_when_idle());
        supervisor.approve(&thread, "approval", ApprovalDecision::Accept).unwrap();
        until(SessionStatus::Idle, false);
        assert!(server.stop_desktop_when_idle());
        assert!(server.stop.load(Ordering::SeqCst));
    }

    fn supervisor_http(port: u16, token: &str, call: &hisyocode_core::agent::supervisor_rpc::SupervisorCall) -> (u16, Vec<u8>) {
        let body = frame("supervisor", crate::SUPERVISOR_CALL, serde_json::to_value(call).unwrap());
        let auth = crate::link_identity::authorization(token, "POST", "/rpc", body.as_bytes()).unwrap();
        http_exchange(port, &format!(
            "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: {auth}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len(),
        ))
    }

    #[test]
    fn supervisor_call_requires_the_desktop_link_and_http() {
        use hisyocode_core::agent::supervisor_rpc::SupervisorCall;

        let _home = crate::backend::IsolatedHome::new();
        let (_, ordinary_token) = hisyocode_core::links::issue("ordinary link").unwrap();
        let (link, desktop_token) = hisyocode_core::links::background_credential().unwrap();
        let addr = (Ipv4Addr::LOCALHOST, 0).into();
        let ordinary = Server::bind(addr, OsIssuer, MemoryBackend::new(), Arc::new(SystemTime::now)).unwrap();
        let desktop = Server::bind_with_links(
            addr, OsIssuer, MemoryBackend::new(), Arc::new(SystemTime::now),
            crate::mcp_auth::Authorization::memory(), Some(link),
        ).unwrap();
        let (status, body) = supervisor_http(ordinary.local_addr().port(), &ordinary_token, &SupervisorCall::Snapshot { probe_providers: true });
        assert_eq!(status, 200);
        let response: RpcResponse = serde_json::from_slice(&body).unwrap();
        assert_eq!(response.error.as_deref(), Some("desktop background only"));
        assert_eq!(
            supervisor_http(desktop.local_addr().port(), &ordinary_token, &SupervisorCall::Snapshot { probe_providers: true }).0,
            401,
        );

        let signed = crate::link_identity::authorization(&desktop_token, "GET", "/ws", b"").unwrap();
        let mut socket = dial(desktop.local_addr().port(), "/ws", Some(header_value(&signed))).unwrap();
        send_text(&mut socket, &frame("probe", crate::SUPERVISOR_CALL, serde_json::json!({"op":"snapshot"})));
        assert_eq!(read_response(&mut socket).error.as_deref(), Some("desktop background HTTP only"));
        assert!(write_method(crate::SUPERVISOR_CALL));
    }

    #[test]
    fn supervisor_call_matches_local_operations_and_replays_disconnected_events() {
        use hisyocode_core::agent::{
            AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, CodexSpeed,
            EventWindow, FakeAdapter, FakeRule, FakeScript, LimitEvent, ProjectLaunch, PromptPart,
            ProviderId, QueuedTurnAction, QueuedTurnOutcome, RateLimitSnapshot, RunStatus,
            SessionStatus, StartParams, Supervisor, ThreadId, TurnOptions, TurnOutcome,
            supervisor_rpc::{Snapshot, SubscriptionWindow, SupervisorCall as Call},
        };
        use hisyocode_core::session::PermissionMode;

        fn read<T: serde::de::DeserializeOwned>(body: serde_json::Value) -> T {
            serde_json::from_value::<Result<T, AgentError>>(body).unwrap().unwrap()
        }

        let _isolated = crate::backend::IsolatedHome::new();
        let native = "01a22b57-96e4-7993-8b89-43db0a171e9e";
        let script = || {
            let mut script = FakeScript::new(native);
            script.provider_id = Some("codex".into());
            script.capabilities.images = true;
            script.rules.push(FakeRule {
                text: "ask".into(),
                events: vec![
                    AgentEvent::TurnStarted { turn_id: "turn".into() },
                    AgentEvent::Status { status: RunStatus::WaitingApproval },
                    AgentEvent::Approval { request: ApprovalRequest {
                        id: "approval".into(), turn_id: "turn".into(), item_id: None,
                        kind: ApprovalKind::Command { command: "echo fixture".into(), cwd: "/project".into() },
                        detail: None, reason: None, diff: None,
                    }},
                    AgentEvent::ApprovalResolved {
                        approval_id: "approval".into(), decision: Some(ApprovalDecision::Accept),
                    },
                    AgentEvent::RateLimits {
                        snapshot: RateLimitSnapshot { windows: Vec::new(), plan: None },
                    },
                    AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: TurnOutcome::Completed },
                    AgentEvent::Status { status: RunStatus::Idle },
                ],
            });
            script
        };
        let home = tempfile::tempdir().unwrap();
        let provider = ProviderId("codex".into());
        let params = StartParams {
            project: Some(ProjectLaunch { id: "fixture".into(), coordinator: false, instructions: None }),
            side_session: true,
            account_profile: Some("work".into()),
            cwd: home.path().to_owned(),
            additional_folders: vec!["other".into()],
            model: Some("fixture-model".into()),
            permission_mode: PermissionMode::Supervised,
            initial_prompt: Some("initial".into()),
            resume_native_id: Some("old".into()),
            fork_from_native_id: Some("parent".into()),
            effort: Some("high".into()),
            service_tier: Some(CodexSpeed::Priority),
            location: Default::default(),
        };
        let exercise = |owner: &Supervisor, base: &std::path::Path, call: &dyn Fn(Call) -> serde_json::Value| {
            hisyocode_core::event_replay::persist_supervised(base.to_owned(), owner);
            let first: ThreadId = read(call(Call::Start { provider: provider.clone(), params: params.clone() }));
            assert_eq!(owner.start_meta(&first).unwrap().1, params);
            let reserved: ThreadId = read(call(Call::ReserveThreadId));
            let thread: ThreadId = read(call(Call::StartReserved {
                provider: provider.clone(), params: params.clone(), thread: reserved.clone(),
            }));
            assert_eq!(thread, reserved);
            assert_eq!(owner.start_meta(&thread).unwrap().1, params);
            let initial: SubscriptionWindow = read(call(Call::Events { after: None }));
            let image = home.path().join("画像.png");
            let _: () = read(call(Call::SendPrompt {
                thread: thread.clone(),
                parts: vec![PromptPart::Text("ask".into()), PromptPart::LocalImage { path: image.clone() }],
                options: TurnOptions { send_id: Some("fixture-id".into()), ..TurnOptions::default() },
            }));
            let deadline = Instant::now() + IO_TIMEOUT;
            let pending = loop {
                let snapshot: Snapshot = read(call(Call::Snapshot { probe_providers: true }));
                let record = snapshot.threads.into_iter().find(|record| record.info.thread_id == thread).unwrap();
                if record.info.status == SessionStatus::WaitingApproval && !record.pending_requests.is_empty() {
                    break record;
                }
                assert!(Instant::now() < deadline, "waiting for the approval");
                thread::yield_now();
            };
            assert_eq!(pending.pending_requests[0].id, "approval");
            let history: Option<(std::collections::BTreeSet<String>, Option<u64>)> =
                read(call(Call::HistoryState { thread: thread.clone() }));
            assert!(history.unwrap().0.contains("approval"));
            loop {
                let window: SubscriptionWindow = read(call(Call::Events { after: Some(initial.cursor.clone()) }));
                if window.events.iter().any(|record| record.event.thread_id == thread && matches!(record.event.event, AgentEvent::Approval { .. })) {
                    break;
                }
                assert!(Instant::now() < deadline, "waiting for the approval event");
                thread::yield_now();
            }
            let replay = hisyocode_core::event_replay::replay_with_supervisor(base, &thread.0, Some(owner)).unwrap();
            assert_eq!(replay.pending_approvals[0].call_id, "approval");
            let binding: Option<(ThreadId, PermissionMode)> =
                read(call(Call::ThreadForMcpCaller { key: pending.mcp_caller }));
            assert_eq!(binding, Some((thread.clone(), PermissionMode::Supervised)));
            let action: QueuedTurnOutcome = read(call(Call::ActOnQueuedTurn {
                thread: thread.clone(), action: QueuedTurnAction::Wait, parts: Vec::new(),
            }));
            assert_eq!(action, QueuedTurnOutcome::Deferred);

            let baseline: SubscriptionWindow = read(call(Call::Events { after: None }));
            assert!(baseline.events.is_empty());
            let _: () = read(call(Call::AnswerInput {
                thread: thread.clone(), approval_id: "approval".into(),
                answers: [("question".into(), vec!["answer".into()])].into_iter().collect(),
            }));
            let _: () = read(call(Call::Approve {
                thread: thread.clone(), approval_id: "approval".into(), decision: ApprovalDecision::Accept,
            }));
            let _: () = read(call(Call::Stop { thread: thread.clone() }));
            let deadline = Instant::now() + IO_TIMEOUT;
            let window = loop {
                let window: SubscriptionWindow = read(call(Call::Events { after: Some(baseline.cursor.clone()) }));
                if window.events.iter().any(|record| record.event.thread_id == thread && matches!(record.event.event, AgentEvent::Exited { .. })) {
                    break window;
                }
                assert!(Instant::now() < deadline, "waiting for thread exit");
                thread::yield_now();
            };
            assert!(!window.truncated);
            assert!(!window.restarted);
            let events: Vec<_> = window.events.iter().filter(|record| record.event.thread_id == thread).collect();
            assert!(events.windows(2).all(|pair| pair[0].event.seq < pair[1].event.seq));
            assert!(events.iter().any(|record| matches!(&record.event.event,
                AgentEvent::ApprovalResolved { approval_id, .. } if approval_id == "approval")));
            assert!(events.iter().any(|record| matches!(&record.limit,
                Some(LimitEvent::Observed(limit)) if limit.account.as_deref() == Some("work"))));
            assert!(events.iter().any(|record| matches!(&record.limit, Some(LimitEvent::TurnCompleted { .. }))));
            let next: SubscriptionWindow = read(call(Call::Events { after: Some(window.cursor) }));
            assert!(next.events.is_empty());

            let replay: EventWindow = read(call(Call::EventsForReplay { thread: thread.clone(), seq: u64::MAX }));
            assert!(replay.truncated);
            assert_eq!(replay, owner.events_for_replay(&thread, u64::MAX).unwrap());
            assert!(replay.events.iter().any(|record| matches!(&record.event,
                AgentEvent::Item { item_id, .. } if item_id == "hisyocode-send:fixture-id")));
            assert!(replay.events.iter().any(|record| matches!(&record.event,
                AgentEvent::Attachment { path } if path == &image)));
            let _: () = read(call(Call::SetName { thread: first.clone(), name: "fixture title".into() }));
            let compacted: bool = read(call(Call::CompactAutomatically {
                thread: first.clone(), used_percent: 90.0, threshold_percent: 80,
            }));
            assert!(compacted);
            let _: () = read(call(Call::Revert { thread: first.clone(), before_turn_id: "initial".into() }));
            let operations = owner.events_since(&first, 0).unwrap();
            assert!(operations.events.iter().any(|event| matches!(event.event, AgentEvent::AutoCompactionStarted { .. })));
            assert!(operations.events.iter().any(|event| matches!(&event.event,
                AgentEvent::TurnReverted { before_turn_id, .. } if before_turn_id == "initial")));
            let fork: ThreadId = read(call(Call::ForkOwned {
                base: base.to_owned(), provider: provider.clone(), params: params.clone(), parent: first.clone(),
                title: "fixture fork".into(), native_history: None,
            }));
            assert_eq!(owner.list().into_iter().find(|info| info.thread_id == fork).unwrap().parent, Some(first.clone()));
            let _: () = read(call(Call::Clear { thread: first.clone() }));
            assert_eq!(owner.status(&first), Some(SessionStatus::Idle));
            let profiles = hisyocode_core::account_profiles::AccountHome::for_location(
                &hisyocode_core::sys::home_dir(), &params.location,
            ).unwrap();
            let source = profiles.resolve("codex", "work").unwrap();
            let next = base.file_name().unwrap().to_str().unwrap();
            let target = profiles.create("codex", next).unwrap();
            let rollout = format!("sessions/2026/12/19/rollout-2026-12-19T00-00-00-{native}.jsonl");
            let transcript = source.host.join(&rollout);
            std::fs::create_dir_all(transcript.parent().unwrap()).unwrap();
            std::fs::write(&transcript, "fixture transcript\n").unwrap();
            let _: () = read(call(Call::SwitchAccount {
                base: base.to_owned(), thread: fork.clone(), provider: provider.0.clone(), location: params.location.clone(),
                cwd: params.cwd.clone(), native_id: native.into(),
                current: Some("work".into()), profile: Some(next.into()),
            }));
            assert_eq!(owner.start_meta(&fork).unwrap().1.account_profile.as_deref(), Some(next));
            assert_eq!(std::fs::read_to_string(target.host.join(rollout)).unwrap(), "fixture transcript\n");
            let hibernated: Vec<ThreadId> = read(call(Call::HibernateIdle {
                now_ms: u64::MAX, idle_ms: 0, keep: Vec::new(),
            }));
            assert_eq!(hibernated, vec![first]);

            let source = base.join("terminal-2025-01-02.jsonl");
            std::fs::write(&source, concat!(
                "{\"type\":\"session_meta\",\"payload\":{\"id\":\"terminal-id\",\"cwd\":\"/project\"}}\n",
                "{\"type\":\"event_msg\",\"payload\":{\"type\":\"user_message\",\"message\":\"Review billing\"}}\n",
            )).unwrap();
            let imported: String = read(call(Call::ImportTerminalHistory {
                base: base.to_owned(),
                item: hisyocode_core::terminal_history::TerminalConversation {
                    id: "codex/terminal-id".into(), native_session_id: "terminal-id".into(),
                    provider: ProviderId("codex".into()), title: "Review billing".into(),
                    cwd: params.cwd.clone(), location: params.location.clone(), branch: None, model: None,
                    updated_at: 0, source_path: source, search_haystack: String::new(), imported_thread_id: None,
                },
            }));
            assert_eq!(hisyocode_core::event_replay::native_session_id(base, &imported).as_deref(), Some("terminal-id"));
            let after_exit: SubscriptionWindow = read(call(Call::Events { after: None }));
            assert!(after_exit.events.is_empty());
            (after_exit.cursor, thread)
        };

        hisyocode_core::account_profiles::AccountHome::for_location(
            &hisyocode_core::sys::home_dir(), &params.location,
        ).unwrap().create("codex", "work").unwrap();

        let local = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        exercise(&local, &home.path().join("local"), &|call| call.apply(&local).unwrap());
        let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        let bind = |owner: &Supervisor| {
            let (link, token) = hisyocode_core::links::background_credential().unwrap();
            let server = Server::bind_with_links(
                (Ipv4Addr::LOCALHOST, 0).into(), OsIssuer, MemoryBackend::with_supervisor(owner.handle()),
                Arc::new(SystemTime::now), crate::mcp_auth::Authorization::memory(), Some(link),
            ).unwrap();
            (server, token)
        };
        let socket_call = |port, token: &str, call: Call| {
            let (status, response) = supervisor_http(port, token, &call);
            assert_eq!(status, 200);
            let response: RpcResponse = serde_json::from_slice(&response).unwrap();
            assert_eq!(response.error, None, "{response:?}");
            response.body.unwrap()
        };
        let base = home.path().join("desktop");
        let (server, token) = bind(&owner);
        let (cursor, thread) = exercise(&owner, &base, &|call| socket_call(server.local_addr().port(), &token, call));
        drop(server);
        drop(owner);

        let restarted = Supervisor::new(vec![Arc::new(FakeAdapter::new(script()))]);
        let (server, token) = bind(&restarted);
        let call = |request| socket_call(server.local_addr().port(), &token, request);
        let window: SubscriptionWindow = read(call(Call::Events { after: Some(cursor.clone()) }));
        assert!(window.restarted);
        assert!(!window.truncated);
        assert_ne!(window.cursor.generation, cursor.generation);
        let mut session = hisyocode_core::event_replay::replay(&base, &thread.0).unwrap();
        session.turns.clear();
        let resumed: ThreadId = read(call(Call::ResumeSaved {
            base, thread: thread.clone(), session, permission: PermissionMode::Supervised,
            options: TurnOptions::default(),
        }));
        assert_eq!(resumed, thread);
        assert_eq!(restarted.start_meta(&resumed).unwrap().1.account_profile.as_deref(), Some("work"));
    }

    fn bind_supervisor(owner: &hisyocode_core::agent::Supervisor) -> (Server<OsIssuer, MemoryBackend>, String) {
        let (link, token) = hisyocode_core::links::background_credential().unwrap();
        let server = Server::bind_with_links(
            (Ipv4Addr::LOCALHOST, 0).into(), OsIssuer, MemoryBackend::with_supervisor(owner.handle()),
            Arc::new(SystemTime::now), crate::mcp_auth::Authorization::memory(), Some(link),
        ).unwrap();
        (server, token)
    }

    fn resident_http(
        addr: SocketAddr, token: &str, call: &hisyocode_core::agent::supervisor_rpc::SupervisorCall,
        timeout: Duration, discard_response: bool,
    ) -> Result<serde_json::Value, hisyocode_core::agent::AgentError> {
        use hisyocode_core::agent::AgentError;
        let unavailable = |message| AgentError::SupervisorUnavailable { message };
        let lost = |message| AgentError::SupervisorOutcomeUnknown { message };
        let body = frame("supervisor", crate::SUPERVISOR_CALL, serde_json::to_value(call).unwrap());
        let auth = crate::link_identity::authorization(token, "POST", "/rpc", body.as_bytes()).unwrap();
        let mut stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|error| unavailable(error.to_string()))?;
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.set_write_timeout(Some(timeout)).unwrap();
        let request = format!(
            "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: {auth}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        stream.write_all(request.as_bytes()).map_err(|error| lost(error.to_string()))?;
        let mut bytes = Vec::new();
        stream.read_to_end(&mut bytes).map_err(|error| lost(error.to_string()))?;
        let split = bytes.windows(4).position(|part| part == b"\r\n\r\n")
            .ok_or_else(|| lost("response missing".into()))?;
        let response: RpcResponse = serde_json::from_slice(&bytes[split + 4..])
            .map_err(|error| lost(error.to_string()))?;
        assert_eq!(response.id, "supervisor");
        if let Some(error) = response.error {
            return Err(AgentError::Rejected { message: error });
        }
        if discard_response {
            return Err(lost("fixture dropped the successful response".into()));
        }
        response.body.ok_or_else(|| lost("response body missing".into()))
    }

    fn wait_for_supervisor(mut ready: impl FnMut() -> bool) {
        let end = Instant::now() + Duration::from_secs(8);
        while !ready() {
            assert!(Instant::now() < end, "supervisor condition timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn supervisor_params(cwd: &Path) -> hisyocode_core::agent::StartParams {
        use hisyocode_core::agent::StartParams;
        use hisyocode_core::session::PermissionMode;
        StartParams {
            project: None, side_session: false, account_profile: None,
            cwd: cwd.into(), additional_folders: Vec::new(), model: None,
            permission_mode: PermissionMode::Supervised, initial_prompt: None,
            resume_native_id: None, fork_from_native_id: None, effort: None,
            service_tier: None, location: Default::default(),
        }
    }

    #[test]
    fn resident_supervisor_tracks_snapshot_subscriptions_and_owner_lifetime() {
        use hisyocode_core::agent::{
            AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest, FakeAdapter,
            FakeRule, FakeScript, ProviderId, RateLimitSnapshot, SessionStatus, SubscriptionGap, Supervisor,
            supervisor_rpc::SupervisorCall as Call,
        };
        let home = tempfile::tempdir().unwrap();
        let provider = ProviderId("fake".into());
        let mut script = FakeScript::new("fixture");
        script.rules.push(FakeRule {
            text: "approval".into(),
            events: vec![
                AgentEvent::Approval { request: ApprovalRequest {
                    id: "approve".into(), turn_id: "turn".into(), item_id: None,
                    kind: ApprovalKind::Command { command: "echo fixture".into(), cwd: "/tmp".into() },
                    detail: None, reason: None, diff: None,
                }},
                AgentEvent::ApprovalResolved { approval_id: "approve".into(), decision: Some(ApprovalDecision::Accept) },
                AgentEvent::RateLimits { snapshot: RateLimitSnapshot { windows: Vec::new(), plan: None } },
                AgentEvent::TurnCompleted { turn_id: "turn".into(), outcome: hisyocode_core::agent::TurnOutcome::Completed },
            ],
        });
        script.rules.push(FakeRule {
            text: "overflow".into(),
            events: (0..hisyocode_core::agent::EVENT_RING + 4).map(|_| {
                AgentEvent::Status { status: hisyocode_core::agent::RunStatus::Idle }
            }).collect(),
        });
        let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(script.clone()))]);
        let (server, token) = bind_supervisor(&owner);
        let prior = owner.start(&provider, supervisor_params(home.path())).unwrap();
        owner.send(&prior, "approval").unwrap();
        wait_for_supervisor(|| owner.pending_ids(&prior).unwrap().is_some_and(|ids| !ids.is_empty()));
        owner.approve(&prior, "approve", ApprovalDecision::Accept).unwrap();
        wait_for_supervisor(|| owner.events_since(&prior, 0).unwrap().events.iter()
            .any(|event| matches!(event.event, AgentEvent::ApprovalResolved { .. })));

        let endpoint = Arc::new(Mutex::new((server.local_addr(), token)));
        let offline = Arc::new(AtomicBool::new(false));
        let block_snapshot = Arc::new(AtomicBool::new(false));
        let resident = Supervisor::resident({
            let (endpoint, offline, block_snapshot) = (endpoint.clone(), offline.clone(), block_snapshot.clone());
            move |call, timeout| {
                if offline.load(Ordering::Acquire)
                    || (matches!(call, Call::Snapshot { .. }) && block_snapshot.load(Ordering::Acquire))
                {
                    return Err(AgentError::SupervisorUnavailable { message: "fixture disconnected".into() });
                }
                let (addr, token) = endpoint.lock().unwrap().clone();
                resident_http(addr, &token, &call, timeout, false)
            }
        }).unwrap();
        let handle = resident.handle();
        let (events, received) = mpsc::channel();
        let (gaps, received_gaps) = mpsc::channel();
        let subscription = handle.subscribe_with_gap(
            Arc::new(move |event| { let _ = events.send(event.clone()); }),
            Arc::new(move |gap| { let _ = gaps.send(gap); }),
        );
        let (changes, received_changes) = mpsc::channel();
        let history = handle.subscribe_history_changes(move |update| { let _ = changes.send(update); }).unwrap();
        let limits = handle.limit_events();
        wait_for_supervisor(|| handle.status(&prior) == Some(SessionStatus::Idle));
        assert!(received.try_recv().is_err());

        block_snapshot.store(true, Ordering::Release);
        let id = handle.start(&provider, supervisor_params(home.path())).unwrap();
        assert_eq!(handle.status(&id), None);
        assert_eq!(handle.status_current(&id).unwrap(), Some(SessionStatus::Idle));
        block_snapshot.store(false, Ordering::Release);
        wait_for_supervisor(|| handle.status(&id) == Some(SessionStatus::Idle));

        let immediate = handle.start(&provider, supervisor_params(home.path())).unwrap();
        assert_eq!(handle.status(&immediate), Some(SessionStatus::Idle));
        handle.send(&id, "approval").unwrap();
        wait_for_supervisor(|| handle.pending_ids_current(&id).unwrap().is_some_and(|ids| ids.contains("approve")));
        wait_for_supervisor(|| handle.pending_ids(&id).unwrap().is_some_and(|ids| ids.contains("approve")));
        offline.store(true, Ordering::Release);
        owner.approve(&id, "approve", ApprovalDecision::Accept).unwrap();
        owner.stop(&id).unwrap();
        wait_for_supervisor(|| owner.status(&id).is_some_and(|status| status.is_exited()));
        offline.store(false, Ordering::Release);
        let mut tail = Vec::new();
        loop {
            let event = received.recv_timeout(Duration::from_secs(3)).unwrap();
            if event.thread_id == id {
                let ended = matches!(event.event, AgentEvent::Exited { .. });
                tail.push(event);
                if ended { break; }
            }
        }
        assert!(tail.windows(2).all(|pair| pair[0].seq < pair[1].seq));
        assert_eq!(tail.iter().filter(|event| matches!(event.event, AgentEvent::ApprovalResolved { .. })).count(), 1);
        use hisyocode_core::agent::LimitEvent;
        assert!(matches!(limits.recv_timeout(Duration::from_secs(3)).unwrap(), LimitEvent::Observed(_)));
        assert!(matches!(limits.recv_timeout(Duration::from_secs(3)).unwrap(), LimitEvent::TurnCompleted { .. }));
        wait_for_supervisor(|| received_changes.try_iter().any(|changes| changes.ids.contains(id.as_str())));
        wait_for_supervisor(|| handle.status(&id).is_some_and(|status| status.is_exited()));

        offline.store(true, Ordering::Release);
        let before = owner.events_since(&immediate, 0).unwrap().events.last().unwrap().seq;
        owner.send(&immediate, "overflow").unwrap();
        wait_for_supervisor(|| owner.events_since(&immediate, before).unwrap().truncated);
        offline.store(false, Ordering::Release);
        assert_eq!(received_gaps.recv_timeout(Duration::from_secs(3)).unwrap(), SubscriptionGap::Truncated);

        let replacement = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let (next, token) = bind_supervisor(&replacement);
        *endpoint.lock().unwrap() = (next.local_addr(), token);
        assert_eq!(received_gaps.recv_timeout(Duration::from_secs(3)).unwrap(), SubscriptionGap::Restarted);
        let surviving = handle.start(&provider, supervisor_params(home.path())).unwrap();
        handle.unsubscribe(subscription);
        handle.unsubscribe(history);
        resident.shutdown();
        assert!(matches!(handle.stop(&surviving), Err(AgentError::SupervisorUnavailable { .. })));
        drop(resident);
        drop(handle);
        assert_eq!(replacement.status(&surviving), Some(SessionStatus::Idle));

        let last = Supervisor::resident(move |call, timeout| {
            let (addr, token) = endpoint.lock().unwrap().clone();
            resident_http(addr, &token, &call, timeout, false)
        }).unwrap();
        let running = last.start(&provider, supervisor_params(home.path())).unwrap();
        drop(last);
        assert_eq!(replacement.status(&running), Some(SessionStatus::Idle));
        drop(server);
    }

    #[test]
    fn resident_supervisor_reconciles_lost_delegate_task_and_report_responses() {
        use hisyocode_core::agent::{
            AgentError, AgentEvent, FakeAdapter, FakeScript, ItemKind, ProviderId, Supervisor,
            delegate::{self, DelegateRequest, WorktreeChoice},
            supervisor_rpc::SupervisorCall as Call,
        };
        use hisyocode_core::agent_projects::{self, runner::Runner, tasks};
        use hisyocode_core::session::PermissionMode;
        use hisyocode_core::threads::ThreadKey;

        let _isolated = crate::backend::IsolatedHome::new();
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("source");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| {
            let output = std::process::Command::new("git").current_dir(&repo).args(args).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        };
        git(&["init", "-q"]);
        git(&["-c", "user.name=Test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-qm", "initial"]);
        let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("native")))] );
        hisyocode_core::event_replay::persist_supervised(home.path().into(), &owner);
        let (server, token) = bind_supervisor(&owner);
        let port = server.local_addr();
        let drop_reports = Arc::new(AtomicBool::new(true));
        let (report_sent, report_seen) = mpsc::channel();
        let hold_lookup = Arc::new(AtomicBool::new(true));
        let hold_task_lookup = Arc::new(AtomicBool::new(true));
        let resident = Supervisor::resident({
            let drop_reports = drop_reports.clone();
            let hold_lookup = hold_lookup.clone();
            let hold_task_lookup = hold_task_lookup.clone();
            let observer = owner.handle();
            move |call, timeout| {
                if let Call::EventsSince { thread, .. } = &call {
                    if hold_task_lookup.load(Ordering::Acquire) && observer.start_meta(thread)
                        .is_some_and(|(_, params, _)| params.project.is_some())
                    {
                        return Err(AgentError::SupervisorUnavailable { message: "fixture holds task lookup".into() });
                    }
                }
                if matches!(call, Call::EventsSince { .. }) && hold_lookup.load(Ordering::Acquire)
                    && !drop_reports.load(Ordering::Acquire)
                {
                    return Err(AgentError::SupervisorUnavailable { message: "fixture holds report lookup".into() });
                }
                let report = matches!(&call, Call::SendPrompt { parts, .. }
                    if parts.iter().any(|part| matches!(part, hisyocode_core::agent::PromptPart::Text(text)
                        if text.starts_with("仕事の報告が届きました。"))));
                let drop_report = report && drop_reports.swap(false, Ordering::AcqRel);
                let lose_first_prompt = matches!(&call, Call::SendPrompt { parts, .. }
                    if parts.iter().any(|part| matches!(part, hisyocode_core::agent::PromptPart::Text(text)
                        if text == "do task")));
                let lose = drop_report || lose_first_prompt || matches!(call, Call::StartDelegated { .. });
                let result = resident_http(port, &token, &call, timeout, lose);
                if let Call::SendPrompt { thread, options, .. } = &call {
                    if lose {
                        assert_eq!(timeout, Duration::from_secs(60));
                        let item = format!("hisyocode-send:{}", options.send_id.as_deref().unwrap());
                        wait_for_supervisor(|| observer.events_since(thread, 0).unwrap().events.iter().any(|event| {
                            matches!(&event.event, AgentEvent::Item { item_id, .. } if item_id == &item)
                        }));
                    }
                }
                if drop_report { report_sent.send(()).unwrap(); }
                result
            }
        }).unwrap();

        let provider = ProviderId("fake".into());
        let parent = resident.start(&provider, supervisor_params(&repo)).unwrap();
        let delegated = delegate::delegate_detailed_in(home.path(), &resident, DelegateRequest {
            parent: parent.clone(), provider: provider.clone(), task: "delegate this".into(),
            model: None, location: Default::default(), cwd: repo.clone(),
            worktree: Some(WorktreeChoice { branch: Some("delegated-fixture".into()) }),
        }).unwrap();
        assert_ne!(delegated.cwd, repo);
        assert!(delegated.cwd.is_dir());
        assert_eq!(owner.list().iter().find(|info| info.thread_id == delegated.child).unwrap().parent, Some(parent.clone()));
        wait_for_supervisor(|| owner.events_since(&delegated.child, 0).unwrap().events.iter().any(|event| {
            matches!(&event.event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "delegate this")
        }));

        let project = agent_projects::create(home.path(), "Fixture".into(), String::new(), String::new(), Vec::new()).unwrap();
        tasks::set_coordinator(home.path(), &project.id, ThreadKey::for_runtime(provider.as_str(), parent.as_str())).unwrap();
        let error = tasks::start(&resident, home.path(), &project.id, tasks::StartTask::New(tasks::TaskRequest {
            title: "Fixture task".into(), prompt: "do task".into(),
            launch: tasks::TaskLaunch {
                provider, account: None, auto_account: false, model: None, effort: None,
                permission: PermissionMode::Supervised, location: Default::default(),
                folder: repo.clone(), additional_folders: Vec::new(), worktree: true,
            },
        })).unwrap_err();
        assert!(matches!(error, AgentError::SupervisorOutcomeUnknown { .. }));
        let board = tasks::load(home.path(), &project.id).unwrap();
        let task_id = board.tasks[0].thread.as_ref().unwrap();
        let task_path = owner.start_meta(task_id).unwrap().1.cwd;
        assert_ne!(task_path, repo);
        assert!(task_path.is_dir());
        assert!(!owner.status(task_id).unwrap().is_exited());
        hold_task_lookup.store(false, Ordering::Release);
        assert!(resident.events_since(task_id, 0).unwrap().events.iter().any(|event| {
            matches!(&event.event, AgentEvent::Item { item_id, kind: ItemKind::UserMessage, .. }
                if item_id.starts_with("hisyocode-send:"))
        }));

        let runner = Runner::start(home.path().into(), &resident, Default::default()).unwrap();
        report_seen.recv_timeout(Duration::from_secs(8)).unwrap();
        let load = || tasks::load(home.path(), &project.id).unwrap();
        let pending = load();
        assert_eq!(pending.tasks[0].thread.as_ref(), Some(task_id));
        assert!(!pending.tasks[0].reports.is_empty());
        let sending = pending.sending.unwrap();
        assert!(task_path.is_dir());
        assert!(delegated.cwd.is_dir());
        hold_lookup.store(false, Ordering::Release);
        runner.wake();
        wait_for_supervisor(|| { let board = load(); board.sending.is_none() && board.tasks[0].reports.is_empty() });
        runner.wake();
        drop(runner);
        let user_messages = |thread| owner.events_since(thread, 0).unwrap().events.into_iter()
            .filter(|event| matches!(event.event, AgentEvent::Item { kind: ItemKind::UserMessage, .. }))
            .collect::<Vec<_>>();
        assert_eq!(user_messages(task_id).len(), 1);
        assert_eq!(user_messages(&delegated.child).len(), 1);
        let marker = format!("hisyocode-send:{}", sending.send_id.unwrap());
        assert_eq!(user_messages(&parent).iter().filter(|event| {
            matches!(&event.event, AgentEvent::Item { item_id, .. } if item_id == &marker)
        }).count(), 1);
    }

    #[test]
    fn resident_supervisor_reads_and_shuts_down_while_rpc_is_waiting() {
        use hisyocode_core::agent::{
            AgentError, FakeAdapter, FakeScript, ProviderId, Supervisor, supervisor_rpc::SupervisorCall as Call,
        };
        let owner = Supervisor::new(vec![Arc::new(FakeAdapter::new(FakeScript::new("slow")))] );
        let (server, token) = bind_supervisor(&owner);
        let server_addr = server.local_addr();
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let silent_addr = listener.local_addr().unwrap();
        let (accepted, entered) = mpsc::channel();
        let (release, wait) = mpsc::channel();
        let fixture = thread::spawn(move || {
            let (_socket, _) = listener.accept().unwrap();
            accepted.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(3)).unwrap();
        });
        let resident = Supervisor::resident(move |call, timeout| {
            let (addr, timeout) = if matches!(call, Call::Send { .. }) {
                (silent_addr, timeout.min(Duration::from_millis(400)))
            } else {
                (server_addr, timeout)
            };
            resident_http(addr, &token, &call, timeout, false)
        }).unwrap();
        let home = tempfile::tempdir().unwrap();
        let id = resident.start(&ProviderId("fake".into()), supervisor_params(home.path())).unwrap();
        let handle = resident.handle();
        let sending = thread::spawn(move || handle.send(&id, "no response"));
        entered.recv_timeout(Duration::from_secs(2)).unwrap();
        let start = Instant::now();
        assert_eq!(resident.list().len(), 1);
        resident.shutdown();
        assert!(start.elapsed() < Duration::from_millis(200));
        assert!(matches!(sending.join().unwrap(), Err(AgentError::SupervisorOutcomeUnknown { .. })));
        assert!(matches!(resident.reserve_thread_id(), Err(AgentError::SupervisorUnavailable { .. })));
        release.send(()).unwrap();
        fixture.join().unwrap();
        let (_link, token) = hisyocode_core::links::background_credential().unwrap();
        // Another test can take over a port that was just closed. Nothing can listen on port 0.
        let nowhere = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        assert!(matches!(resident_http(nowhere, &token, &Call::ReserveThreadId, IO_TIMEOUT, false),
            Err(AgentError::SupervisorUnavailable { .. })));
    }

    #[test]
    fn desktop_shutdown_is_a_write_and_requires_a_desktop_link() {
        let (server, _) = started();
        let call = |ticket: Ticket| {
            let mut socket = dial(server.local_addr().port(), "/", Some(bearer_header(&ticket))).unwrap();
            socket.send(Message::text(serde_json::json!({
                "id":"shutdown", "method":crate::DESKTOP_SHUTDOWN_WHEN_IDLE, "body":{},
            }).to_string())).unwrap();
            read_response(&mut socket)
        };
        assert_eq!(call(read_ticket_for(&server)).error.as_deref(), Some("read only"));
        assert_eq!(call(ticket_for(&server)).error.as_deref(), Some("desktop background only"));
        assert!(!server.stop_desktop_when_idle());
    }

    #[test]
    fn agent_delegate_runs_outside_rpc_worker_and_does_not_block_the_socket() {
        use hisyocode_core::agent::{Adapter, AgentError, AgentEvent, Availability, Capabilities, FakeAdapter, FakeScript, Live, ProviderId, StartParams, Supervisor};
        use serde_json::json;

        struct GatedStart {
            fake: FakeAdapter,
            starting: mpsc::Sender<()>,
            proceed: Mutex<mpsc::Receiver<()>>,
        }

        impl Adapter for GatedStart {
            fn id(&self) -> ProviderId { self.fake.id() }
            fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
            fn probe(&self) -> Availability { self.fake.probe() }
            fn start(&self, params: StartParams, events: mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
                if params.initial_prompt.is_some() {
                    self.starting.send(()).unwrap();
                    lock(&self.proceed).recv_timeout(Duration::from_secs(8)).unwrap();
                }
                self.fake.start(params, events)
            }
        }

        let _home = crate::backend::IsolatedHome::new();
        let (starting, child_entered) = mpsc::channel();
        let (proceed, resume) = mpsc::channel();
        let sup = Supervisor::new(vec![Arc::new(GatedStart {
            fake: FakeAdapter::new(FakeScript::new("fake-native")), starting, proceed: Mutex::new(resume),
        })]);
        let parent = sup.start(&ProviderId("fake".into()), StartParams {
            project: None,
            cwd: hisyocode_core::sys::home_dir(), location: Default::default(), account_profile: None,
            side_session: false, additional_folders: Vec::new(), initial_prompt: None, model: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised, resume_native_id: None, fork_from_native_id: None,
            service_tier: None, effort: None,
        }).unwrap();
        let (server, _) = started_with(MemoryBackend::with_supervisor(sup.handle()));
        let code = server.issue_code(Duration::from_secs(120));
        let ticket = server.redeem(&code).unwrap();
        let port = server.local_addr().port();
        let mut socket = dial(port, "/", Some(bearer_header(&ticket))).unwrap();
        let request = |id, method, body| Message::text(json!({"id":id, "method":method, "body":body}).to_string());
        socket.send(request("delegate", "agent.delegate", json!({
            "parentThreadId": parent, "provider": "fake", "task": "delayed"
        }))).unwrap();
        child_entered.recv_timeout(Duration::from_secs(2)).unwrap();
        socket.send(request("list", "agent.list", json!({}))).unwrap();
        let listed = read_response(&mut socket);
        assert_eq!(listed.id, "list");
        assert_eq!(listed.body.unwrap().as_array().unwrap().len(), 1);

        socket.send(request("stop", "agent.stop", json!({"threadId": parent}))).unwrap();
        let stopped = read_response(&mut socket);
        assert_eq!(stopped.id, "stop");
        assert_eq!(stopped.error, None);
        proceed.send(()).unwrap();
        let delegated = read_response(&mut socket);
        assert_eq!(delegated.id, "delegate");
        assert!(delegated.error.is_none(), "{:?}", delegated.error);
    }

    #[test]
    fn a_new_websocket_reconnects_to_the_same_approval_and_turn() {
        use crate::agent_rpc::AgentEventsResult;
        use crate::backend::{CoreBackend, IsolatedHome};
        use crate::link_identity::{authorization_at, Challenge, Proof};
        use hisyocode_core::agent::{
            Adapter, AgentError, AgentEvent, ApprovalDecision, ApprovalKind, ApprovalRequest,
            Availability, Capabilities, EventWindow, FakeAdapter, FakeRule, FakeScript, ItemKind,
            Live, ProviderId, StartParams, Supervisor, ThreadId, ThreadInfo, TurnOutcome,
        };
        use serde_json::json;

        struct CountStarts {
            fake: FakeAdapter,
            starts: Arc<AtomicU64>,
        }

        impl Adapter for CountStarts {
            fn id(&self) -> ProviderId { self.fake.id() }
            fn capabilities(&self) -> Capabilities { self.fake.capabilities() }
            fn probe(&self) -> Availability { self.fake.probe() }

            fn start(
                &self, params: StartParams, events: mpsc::Sender<AgentEvent>,
            ) -> Result<Box<dyn Live>, AgentError> {
                self.starts.fetch_add(1, Ordering::SeqCst);
                self.fake.start(params, events)
            }
        }

        let _home = IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let starts = Arc::new(AtomicU64::new(0));
        let mut script = FakeScript::new("same-native-session");
        script.rules.push(FakeRule {
            text: "run once".into(),
            events: vec![
                AgentEvent::TurnStarted { turn_id: "one-turn".into() },
                AgentEvent::Approval { request: ApprovalRequest {
                    id: "same-approval".into(),
                    turn_id: "one-turn".into(),
                    item_id: None,
                    kind: ApprovalKind::Command { command: "echo fixture".into(), cwd: home.display().to_string() },
                    detail: None, reason: None, diff: None,
                } },
                AgentEvent::ApprovalResolved {
                    approval_id: "same-approval".into(),
                    decision: Some(ApprovalDecision::Accept),
                },
                AgentEvent::TurnCompleted { turn_id: "one-turn".into(), outcome: TurnOutcome::Completed },
            ],
        });
        let supervisor = Supervisor::new(vec![Arc::new(CountStarts {
            fake: FakeAdapter::new(script), starts: Arc::clone(&starts),
        })]);
        let (link, token) = hisyocode_core::links::background_credential().unwrap();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let server = Server::bind_with_links(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)), OsIssuer,
            CoreBackend::with_supervisor(supervisor), Arc::new(move || now),
            crate::mcp_auth::Authorization::memory(), Some(link),
        ).unwrap();
        let port = server.local_addr().port();
        let connect = || {
            let signed = authorization_at(&token, "GET", "/ws", b"", now).unwrap();
            dial(port, "/ws", Some(header_value(&signed))).unwrap()
        };
        type Client<'a> = dyn FnMut(&str, serde_json::Value) -> RpcResponse + 'a;
        let checked = |client: &mut Client<'_>, method: &str, body| {
            let response = client(method, body);
            assert_eq!(response.id, method);
            assert_eq!(response.error, None, "{response:?}");
            response.body.unwrap()
        };
        let events = |client: &mut Client<'_>, id: &ThreadId, since_seq| {
            let body = checked(client, "agent.eventsBatch", json!({
                "threads": [{"threadId": id, "sinceSeq": since_seq}]
            }));
            let result: AgentEventsResult = serde_json::from_value(body[id.as_str()].clone()).unwrap();
            match result {
                AgentEventsResult::Window(window) => window,
                AgentEventsResult::Error(error) => panic!("{error}"),
            }
        };
        let until = |client: &mut Client<'_>, id: &ThreadId, since_seq, predicate: &dyn Fn(&EventWindow) -> bool| {
            let deadline = Instant::now() + IO_TIMEOUT;
            loop {
                let window = events(client, id, since_seq);
                assert!(!window.truncated);
                if predicate(&window) {
                    break window;
                }
                assert!(Instant::now() < deadline, "agent events did not arrive: {window:?}");
                thread::sleep(Duration::from_millis(10));
            }
        };
        let approval = |window: &EventWindow| window.events.iter().any(|entry| {
            matches!(&entry.event, AgentEvent::Approval { request }
                if request.id == "same-approval" && request.turn_id == "one-turn")
        });
        let mut a = connect();
        let (id, cursor) = {
            let mut client = |method: &str, body| {
                send_text(&mut a, &frame(method, method, body));
                read_response(&mut a)
            };
            let started = checked(&mut client, "agent.start", json!({
                "provider": "fake", "cwd": home, "location": { "type": "native" }
            }));
            let id = ThreadId(started["threadId"].as_str().unwrap().into());
            checked(&mut client, "agent.send", json!({"threadId": id, "text": "run once"}));
            let waiting = until(&mut client, &id, 0, &approval);
            (id, waiting.events.last().unwrap().seq)
        };
        a.close(None).unwrap();
        drop(a);

        // A new desktop client verifies the saved link, then signs each request
        // to /rpc. No new pairing, start, or resume request is made.
        let challenge = Challenge::new(&token).unwrap();
        let body = serde_json::to_string(&challenge).unwrap();
        let identity_path = crate::link_identity::PATH;
        let (status, response) = http_exchange(port, &format!(
            "POST {identity_path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}", body.len()
        ));
        assert_eq!(status, 200);
        let proof: Proof = serde_json::from_slice(&response).unwrap();
        assert!(challenge.verifies(&token, &proof));
        let mut fresh_ws = connect();
        send_text(&mut fresh_ws, &frame("fresh", "agent.list", json!({})));
        assert_eq!(read_response(&mut fresh_ws).error, None);
        fresh_ws.close(None).unwrap();
        drop(fresh_ws);

        let mut b = |method: &str, args| {
            let body = frame(method, method, args);
            let signed = authorization_at(&token, "POST", "/rpc", body.as_bytes(), now).unwrap();
            let (status, response) = http_exchange(port, &format!(
                "POST /rpc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: {signed}\r\nContent-Length: {}\r\n\r\n{body}", body.len()
            ));
            assert_eq!(status, 200, "{method}");
            serde_json::from_slice::<RpcResponse>(&response).unwrap()
        };
        let threads: Vec<ThreadInfo> =
            serde_json::from_value(checked(&mut b, "agent.list", json!({}))).unwrap();
        assert_eq!(threads.len(), 1);
        assert_eq!(threads[0].thread_id, id);
        assert_eq!(threads[0].native_session_id.as_deref(), Some("same-native-session"));
        assert_eq!(threads[0].pending_approvals_count, 1);
        let replay = events(&mut b, &id, 0);
        assert!(approval(&replay));
        assert!(replay.events.iter().any(|entry| entry.seq == cursor));
        assert!(events(&mut b, &id, cursor).events.iter().all(|entry| entry.seq > cursor));

        let decision = json!({
            "threadId": id, "approvalId": "same-approval", "decision": ApprovalDecision::Accept
        });
        checked(&mut b, "agent.approve", decision.clone());
        let completed = until(&mut b, &id, cursor, &|window| window.events.iter().any(|entry| {
            matches!(&entry.event, AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed }
                if turn_id == "one-turn")
        }));
        assert!(completed.events.iter().all(|entry| entry.seq > cursor));
        assert!(b("agent.approve", decision).error.is_some());

        let final_window = events(&mut b, &id, 0);
        let count = |predicate: &dyn Fn(&AgentEvent) -> bool| {
            final_window.events.iter().filter(|entry| predicate(&entry.event)).count()
        };
        assert_eq!(starts.load(Ordering::SeqCst), 1);
        assert_eq!(count(&|event| matches!(event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. }
            if text == "run once")), 1);
        assert_eq!(count(&|event| matches!(event, AgentEvent::TurnStarted { .. })), 1);
        assert_eq!(count(&|event| matches!(event, AgentEvent::Approval { .. })), 1);
        assert_eq!(count(&|event| matches!(event, AgentEvent::ApprovalResolved { .. })), 1);
        assert_eq!(count(&|event| matches!(event, AgentEvent::TurnCompleted { .. })), 1);
    }

    #[test]
    fn phone_project_task_retries_failed_delivery_through_desktop_runner() {
        use crate::{backend::{CoreBackend, IsolatedHome}, phone_sidebar::{PhoneSidebar, SidebarSnapshot}};
        use hisyocode_core::agent::{
            location::Location, AgentEvent, FakeAdapter, FakeRule, FakeScript, ItemKind, ItemPhase,
            ProjectLaunch, ProviderId, StartParams, Supervisor, TurnOutcome,
        };
        use hisyocode_core::agent_projects::{self, runner::Runner, tasks};
        use hisyocode_core::{session::PermissionMode, threads::ThreadKey};
        use serde_json::{json, Value};

        let _isolated = IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let project = agent_projects::create(&home, "開発".into(), String::new(), String::new(), vec![]).unwrap();
        let provider = ProviderId("codex".into());
        let mut script = FakeScript::new("phone-project-retry");
        script.provider_id = Some(provider.0.clone());
        script.rules.push(FakeRule {
            text: "/reply".into(),
            events: vec![
                AgentEvent::TurnStarted { turn_id: "reply".into() },
                AgentEvent::Item {
                    turn_id: "reply".into(), item_id: "answer".into(), kind: ItemKind::AgentMessage,
                    phase: ItemPhase::Completed, text: "報告の本文".into(), exit_code: None, outcome: None,
                },
                AgentEvent::TurnCompleted { turn_id: "reply".into(), outcome: TurnOutcome::Completed },
            ],
        });
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        hisyocode_core::event_replay::persist_supervised(home.clone(), &supervisor);
        let coordinator = || supervisor.start(&provider, StartParams {
            project: Some(ProjectLaunch { id: project.id.to_string(), instructions: None, coordinator: true }),
            cwd: home.clone(), side_session: false, account_profile: None, additional_folders: vec![],
            model: None, permission_mode: PermissionMode::Supervised, initial_prompt: None,
            resume_native_id: None, fork_from_native_id: None, effort: None, service_tier: None,
            location: Location::Native,
        }).unwrap();
        let broken = coordinator();
        supervisor.send(&broken, "/reply").unwrap();
        let (exited, stopped) = mpsc::channel();
        let broken_thread = broken.clone();
        let subscription = supervisor.subscribe(Arc::new(move |event| {
            if event.thread_id == broken_thread && matches!(event.event, AgentEvent::Exited { .. }) {
                let _ = exited.send(());
            }
        }));
        supervisor.stop(&broken).unwrap();
        stopped.recv_timeout(IO_TIMEOUT).unwrap();
        supervisor.unsubscribe(subscription);
        let log = hisyocode_core::events::log_path(&home, broken.as_str()).unwrap();
        std::fs::remove_file(&log).unwrap();
        std::fs::create_dir(&log).unwrap();
        let ready = coordinator();

        tasks::set_coordinator(&home, &project.id, ThreadKey::for_runtime("codex", broken.as_str())).unwrap();
        let request = || tasks::TaskRequest {
            title: "仕事".into(), prompt: "/reply".into(),
            launch: tasks::TaskLaunch {
                provider: provider.clone(), account: None, auto_account: false, model: None, effort: None,
                permission: PermissionMode::Supervised, location: Location::Native,
                folder: home.clone(), additional_folders: vec![], worktree: false,
            },
        };
        let task = tasks::propose(&home, &project.id, request()).unwrap();
        let canceled = tasks::propose(&home, &project.id, request()).unwrap();

        let sidebar = PhoneSidebar::default();
        sidebar.publish(SidebarSnapshot {
            host_pins: false, collapsed_sections: Default::default(), groups: vec![], sections: vec![],
            projects: vec![], sessions: Arc::new(vec![]), thread_keys: Default::default(),
            project_boards: Default::default(), history: None,
        });
        let backend = CoreBackend::with_supervisor(supervisor.handle()).with_phone_sidebar(sidebar.clone());
        let (server, _) = started_with(backend);
        let web = crate::phone_auth::issue(&home, "スマホ".into(), "PC".into(), DeviceKind::Web).unwrap();
        let rpc = |method, body| phone_response(
            &server.shared, &web.token, frame("phone", method, body).as_bytes(), DeviceKind::Web, false,
        );
        let task_action = |action, id: &_| rpc("phone.projectTask", json!({ "project": project.id, "action": action, "id": id }));
        for action in ["start", "cancel", "close"] {
            let reply = rpc("phone.projectTask", json!({ "project": project.id, "action": action }));
            assert_eq!(reply.error.as_deref(), Some("invalid request"));
        }
        assert_eq!(task_action("start", &task.id).error, None);
        assert_eq!(task_action("cancel", &canceled.id).error, None);
        let board = tasks::load(&home, &project.id).unwrap();
        assert_eq!(board.tasks.len(), 1);
        assert_eq!(board.tasks[0].state, tasks::TaskState::Open);
        assert!(board.tasks[0].thread.is_some());

        let runner = Arc::new(Runner::start(home.clone(), &supervisor, Default::default()).unwrap());
        sidebar.set_project_runner(&runner);
        let wait_for_board = |condition: &dyn Fn(&tasks::Board) -> bool| {
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                let board = tasks::load(&home, &project.id).unwrap();
                if condition(&board) {
                    break board;
                }
                assert!(Instant::now() < deadline, "{board:?}");
                std::thread::sleep(Duration::from_millis(5));
            }
        };
        let delivery_error = || {
            let reply = rpc("phone.list", json!({ "project": project.id }));
            assert_eq!(reply.error, None);
            reply.body.unwrap()["projectBoard"]["deliveryError"].clone()
        };
        let failed = wait_for_board(&|board| board.delivery_error.is_some());
        assert_eq!(delivery_error(), json!(failed.delivery_error));
        tasks::set_coordinator(&home, &project.id, ThreadKey::for_runtime("codex", ready.as_str())).unwrap();
        assert_eq!(delivery_error(), json!(failed.delivery_error));

        let reply = rpc("phone.projectTask", json!({ "project": project.id, "action": "retry" }));
        assert_eq!(reply.error, None);
        assert_eq!(reply.body, Some(json!({ "ok": true })));
        wait_for_board(&|board| board.delivery_error.is_none() && board.tasks[0].reports.is_empty());
        assert_eq!(delivery_error(), Value::Null);
        assert_eq!(task_action("close", &task.id).error, None);
        assert_eq!(tasks::load(&home, &project.id).unwrap().tasks[0].state, tasks::TaskState::Closed);
    }

    #[test]
    fn desktop_phone_list_reflects_saved_pin_edits_before_sidebar_republishes() {
        use crate::{backend::{CoreBackend, IsolatedHome}, phone_sidebar::{
            PhoneSidebar, SidebarGroup, SidebarSection, SidebarSnapshot, SidebarThread,
        }};
        use hisyocode_core::{agent::Supervisor, threads::{MetaStore, ThreadKey}};
        use serde_json::{json, Value};

        let _isolated = IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        let sessions: Vec<_> = ["a", "b", "c"].into_iter()
            .map(|id| fixture_session(id, id, AgentKind::Codex)).collect();
        let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
        let [a, b, c] = keys.as_slice() else { unreachable!() };
        let mut meta = MetaStore::default();
        meta.set_pins(&keys, 1);
        meta.save(&home).unwrap();
        let sidebar = PhoneSidebar::default();
        sidebar.publish(SidebarSnapshot {
            host_pins: true,
            collapsed_sections: Default::default(),
            groups: vec![SidebarGroup { id: "folder:example".into(), name: "example".into(), open: true }],
            sections: vec![SidebarSection {
                id: "host/pinned".into(), name: "ピン留め".into(), group: None, unread_count: 0,
                threads: sessions.iter().zip(&keys).map(|(session, key)| SidebarThread {
                    key: key.clone(), thread_id: session.id.0.clone(), title: session.id.0.clone(),
                    provider: "codex".into(), agent: "Codex".into(), subtitle: String::new(),
                    status: "completed", status_label: "完了", status_hint: None,
                    unread: false, unread_children: 0, pin: meta.threads[key].pin, active: true, depth: 0, children_open: None,
                    origin_group: Some("folder:example".into()), origin_kind: "settled",
                    started_at: None, elapsed: None, sleeping_since: None, sleeping: None, completed_at: None, completed_ago: None,
                }).collect(),
            }],
            projects: Vec::new(),
            sessions: Arc::new(sessions),
            thread_keys: keys.iter().cloned().collect(),
            project_boards: Default::default(),
            history: None,
        });
        let backend = CoreBackend::with_supervisor(Supervisor::new(Vec::new())).with_phone_sidebar(sidebar.clone());
        let (server, _) = started_with(backend);
        let web = crate::phone_auth::issue(&home, "スマホ".into(), "PC".into(), DeviceKind::Web).unwrap();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::builder().timeout(IO_TIMEOUT).build().unwrap();
        let rpc = |method, body| {
            let response = client.post(format!("{origin}/phone")).header("origin", &origin)
                .header("cookie", format!("hisyocode_web={}", web.token))
                .body(frame("phone", method, body)).send().unwrap();
            let reply: RpcResponse = serde_json::from_str(&response.text().unwrap()).unwrap();
            assert!(reply.error.is_none(), "{:?}", reply.error);
            reply.body.unwrap()
        };
        let pins = |list: &Value| -> Vec<(Value, Value)> {
            list["sections"].as_array().unwrap().iter().flat_map(|section| section["threads"].as_array().unwrap())
                .filter(|row| !row["pin"].is_null()).map(|row| (row["key"].clone(), row["pin"].clone())).collect()
        };
        assert_eq!(pins(&rpc("phone.list", json!({}))), vec![(json!(a), json!(0)), (json!(b), json!(1)), (json!(c), json!(2))]);

        rpc("phone.pinThread", json!({ "key": c, "pin": { "action": "relative", "target": a, "after": false } }));
        assert_eq!(pins(&rpc("phone.list", json!({}))), vec![(json!(c), json!(0)), (json!(a), json!(1)), (json!(b), json!(2))]);

        rpc("phone.pinThread", json!({ "key": a, "pin": { "action": "unpin" } }));
        let list = rpc("phone.list", json!({}));
        assert_eq!(list["sections"][0]["id"], "host/pinned");
        assert_eq!(pins(&list), vec![(json!(c), json!(0)), (json!(b), json!(2))]);
        assert_eq!(list["sections"][1]["id"], "folder:example");
        assert_eq!(list["sections"][2]["id"], "folder:example/settled");
        assert_eq!(list["sections"][2]["threads"][0]["key"], json!(a));
        assert_eq!(list["sections"][2]["threads"][0]["pin"], Value::Null);
        assert_eq!(sidebar.snapshot().unwrap().sections[0].threads[0].pin, Some(0));
    }

    #[test]
    fn pin_and_read_sync_across_two_pc_sockets_and_phone() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript, ProviderId, StartParams, Supervisor};
        use hisyocode_core::session::{AgentKind, PermissionMode};
        use hisyocode_core::provider_switch::{self, ProviderSwitchStore, SwitchChain, SwitchSegment};
        use hisyocode_core::threads::ThreadKey;
        use hisyocode_core::ui_prefs::ThreadReads;
        use serde_json::{json, Value};

        let home = tempfile::tempdir().unwrap();
        let adapter = |provider: &str, native| {
            let mut script = FakeScript::new(native);
            script.provider_id = Some(provider.into());
            Arc::new(FakeAdapter::new(script)) as Arc<dyn hisyocode_core::agent::Adapter>
        };
        let supervisor = Supervisor::new(vec![adapter("codex", "a"), adapter("claude", "b")]);
        let start = |provider: &str| supervisor.start(&ProviderId(provider.into()), StartParams {
            project: None,
            cwd: home.path().to_owned(), location: Default::default(), account_profile: None,
            side_session: false, additional_folders: Vec::new(), initial_prompt: None, model: None,
            permission_mode: PermissionMode::Supervised, resume_native_id: None, fork_from_native_id: None,
            service_tier: None, effort: None,
        }).unwrap();
        let (a, b, switched) = (start("codex"), start("claude"), start("claude"));
        let a_key = ThreadKey(format!("codex/{}", a.0));
        let b_key = ThreadKey(format!("claude/{}", b.0));
        let switched_key = ThreadKey(format!("claude/{}", switched.0));
        let segment = |key: ThreadKey, provider: &str| SwitchSegment {
            key, provider: provider.into(), model: None, started_at: None,
        };
        let mut switches = ProviderSwitchStore::default();
        switches.chains.insert(a_key.clone(), SwitchChain {
            anchor: a_key.clone(), pending: None,
            segments: vec![segment(a_key.clone(), "codex"), segment(switched_key.clone(), "claude")],
        });
        provider_switch::save(home.path(), &switches).unwrap();
        let mut backend = MemoryBackend::with_supervisor(supervisor.handle());
        backend.phone_home = Some(home.path().into());
        backend.insert_session(fixture_session(&a.0, "A", AgentKind::Codex));
        backend.insert_session(fixture_session(&b.0, "B", AgentKind::Claude));
        backend.insert_session(fixture_session(&switched.0, "Switched", AgentKind::Claude));
        backend.set_now(500);
        let mut meta = backend.load_threads().unwrap();
        meta.set_pins(&[a_key.clone(), b_key.clone()], 20);
        backend.save_threads(&meta).unwrap();
        let mut reads = ThreadReads::default();
        reads.0.entry(a_key.clone()).or_default().observed = Some((10, 2));
        reads.save(home.path()).unwrap();

        let (server, _) = started_with(backend);
        let port = server.local_addr().port();
        let mut first = dial(port, "/", Some(bearer_header(&ticket_for(&server)))).unwrap();
        let mut second = dial(port, "/", Some(bearer_header(&ticket_for(&server)))).unwrap();
        let mut read_only = dial(port, "/", Some(bearer_header(&read_ticket_for(&server)))).unwrap();
        let call = |socket: &mut WebSocket<TcpStream>, method, body| {
            socket.send(Message::text(frame("sidebar", method, body))).unwrap();
            read_response(socket)
        };
        let ok = |socket: &mut WebSocket<TcpStream>, method, body| {
            let reply = call(socket, method, body);
            assert_eq!(reply.error, None);
            reply.body.unwrap()
        };
        let state = |socket: &mut WebSocket<TcpStream>, thread: &hisyocode_core::agent::ThreadId| {
            ok(socket, "agent.list", json!({})).as_array().unwrap().iter()
                .find(|row| row["threadId"] == json!(thread)).unwrap()["sidebar"].clone()
        };
        assert_eq!(state(&mut first, &a)["pin"], 0);
        assert_eq!(state(&mut second, &a)["unread"], true);
        assert_eq!(state(&mut second, &switched)["key"], a_key.0);
        assert_eq!(state(&mut second, &switched)["unread"], true);
        let reorder = json!({ "threadId": switched, "pin": { "action": "relative", "target": b_key, "after": true } });
        assert_eq!(call(&mut read_only, "agent.pinThread", reorder.clone()).error.as_deref(), Some("read only"));
        ok(&mut first, "agent.pinThread", reorder);
        assert_eq!(state(&mut second, &b)["pin"], 0);
        assert_eq!(state(&mut second, &a)["pin"], 1);
        assert_eq!(state(&mut second, &a)["updatedAt"], 500);
        ok(&mut first, "agent.setThreadRead", json!({ "threadId": a, "observed": [9, 2], "unread": false }));
        assert_eq!(state(&mut second, &a)["unread"], true);
        ok(&mut first, "agent.setThreadRead", json!({ "threadId": switched, "observed": [10, 2], "unread": false }));
        assert_eq!(state(&mut second, &a)["unread"], false);

        let web = crate::phone_auth::issue(home.path(), "スマホ".into(), "PC".into(), DeviceKind::Web).unwrap();
        let origin = format!("http://{}", server.local_addr());
        let client = reqwest::blocking::Client::new();
        let phone = |method, body| {
            let response = client.post(format!("{origin}/phone")).header("origin", &origin)
                .header("cookie", format!("hisyocode_web={}", web.token))
                .body(frame("phone", method, body)).send().unwrap();
            let reply: Value = serde_json::from_str(&response.text().unwrap()).unwrap();
            assert!(reply["error"].is_null(), "{reply}");
            reply["body"].clone()
        };
        let list = phone("phone.list", json!({}));
        assert_eq!(list[0]["threads"][0]["key"], b_key.0);
        assert_eq!(list[0]["threads"][1]["unread"], false);
        assert_eq!(list[0]["threads"].as_array().unwrap().len(), 2);
        let detail = phone("phone.detail", json!({ "key": switched_key, "threadId": switched }));
        assert_eq!(detail["thread"]["key"], a_key.0);
        assert_eq!(detail["thread"]["pin"], 1);
        phone("phone.pinThread", json!({ "key": switched_key, "threadId": switched, "pin": { "action": "unpin" } }));
        assert!(state(&mut second, &a)["pin"].is_null());
        let pinned = ok(&mut first, "threads.pin", json!({ "key": switched_key }));
        assert_eq!(pinned["undo"]["key"], a_key.0);
        assert_eq!(state(&mut second, &a)["pin"], 1);
        assert_eq!(state(&mut second, &switched)["pin"], 1);
        ok(&mut first, "threads.unpin", json!({ "key": switched_key }));
        assert!(state(&mut second, &a)["pin"].is_null());
        phone("phone.pinThread", json!({ "key": switched_key, "threadId": switched, "pin": { "action": "pin" } }));
        phone("phone.pinThread", json!({ "key": b_key, "pin": { "action": "unpin" } }));
        phone("phone.read", json!({ "key": switched_key, "threadId": switched, "unread": true }));
        assert!(state(&mut second, &b)["pin"].is_null());
        assert_eq!(state(&mut first, &a)["unread"], true);
        let host_key = a_key.clone();
        server.with_backend(move |backend| assert_eq!(backend.threads().threads[&host_key].pin, Some(1)));
        assert!(ThreadReads::load(home.path()).0[&a_key].unread());

        for placement in [
            hisyocode_core::threads::Placement::Snoozed { until: 600 },
            hisyocode_core::threads::Placement::Archived { at: 500 },
            hisyocode_core::threads::Placement::Settled { at: 500 },
        ] {
            let key = a_key.clone();
            server.with_backend(move |backend| {
                let mut meta = backend.load_threads().unwrap();
                meta.threads.get_mut(&key).unwrap().placement = placement;
                backend.save_threads(&meta).unwrap();
            });
            assert!(state(&mut second, &a)["pin"].is_null());
            assert!(state(&mut second, &switched)["pin"].is_null());
        }
    }

    #[test]
    fn agent_rpc_linked_project_git_reads_switches_and_transfers_the_host_checkout() {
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
        git(&["config", "core.hooksPath", ".git/hooks"]);
        git(&["config", "core.autocrlf", "false"]);
        git(&["config", "commit.gpgsign", "false"]);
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
            if body.get("project").is_none() { body["project"] = json!(project); }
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
        let source = project.clone();
        let creation = call(json!({"op": "createWorktree", "title": "Transfer", "branch": "transfer", "base": "main"}));
        assert_eq!(creation.error, None);
        let tree: hisyocode_core::transfer::CreatedWorktree = serde_json::from_value(creation.body.unwrap()).unwrap();
        assert!(tree.created);

        let captured = call(json!({"op": "captureChanges"}));
        assert_eq!(captured.error, None);
        let changes: serde_json::Value = captured.body.unwrap();
        assert_eq!(changes["tracked_files"], json!(["tracked.txt"]));
        assert_eq!(changes["untracked_files"][0]["path"], "work/new.txt");
        let same = call(json!({"op": "sameWorkingTree", "other": source}));
        assert_eq!(same.error, None);
        assert_eq!(same.body, Some(json!(true)));

        let apply = json!({
            "op": "applyChanges", "changes": changes, "project": {
                "cwd": tree.worktree_root, "location": project.location,
            },
        });
        assert_eq!(exchange("invalid-token", apply.clone()).0, 401);
        let (status, applied) = exchange(&token, apply);
        assert_eq!(status, 200);
        let applied: RpcResponse = serde_json::from_slice(&applied).unwrap();
        assert_eq!(applied.error, None);
        assert_eq!(applied.body.unwrap()["applied_tracked"], 1);
        assert_eq!(std::fs::read_to_string(tree.worktree_root.join("tracked.txt")).unwrap(), "staged\nunstaged\n");
        assert_eq!(std::fs::read_to_string(tree.worktree_root.join("work/new.txt")).unwrap(), "new\n");
        assert!(call(json!({"op": "cleanupWorktree", "path": repo})).error.is_some());
        let (status, response) = exchange(&token, json!({
            "op": "cleanupWorktree", "path": tree.worktree_root,
            "project": { "cwd": tree.worktree_root, "location": project.location },
        }));
        assert_eq!(status, 200);
        assert!(serde_json::from_slice::<RpcResponse>(&response).unwrap().error.is_some());
        assert!(tree.worktree_root.join("work/new.txt").is_file());
        assert_eq!(call(json!({"op": "cleanupWorktree", "path": tree.worktree_root})).error, None);
        assert!(!tree.worktree_root.exists());
        assert_eq!(std::fs::read_to_string(&tracked).unwrap(), "staged\nunstaged\n");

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
        // 実際のシェルを起動して終えるまで待つ。負荷の高い PC では数秒を超えることがある。
        const SHELL_WAIT: Duration = Duration::from_secs(30);

        let _home = crate::backend::IsolatedHome::new();
        let home = hisyocode_core::sys::home_dir();
        // Opening a shell in the isolated home must not launch zsh's first-run menu.
        std::fs::write(home.join(".zshrc"), "").unwrap();
        let cwd = home.join("remote cwd");
        std::fs::create_dir(&cwd).unwrap();
        let cwd = cwd.canonicalize().unwrap();
        let (_, token) = hisyocode_core::links::issue("terminal test").unwrap();
        let server = Server::bind((Ipv4Addr::LOCALHOST, 0).into(), OsIssuer, MemoryBackend::new(),
            Arc::new(SystemTime::now)).unwrap();
        let addr = server.local_addr();
        expect_reject(dial(addr.port(), PATH, None), 401, r#"{"error":"unauthorized"}"#, None);
        let open = |signed| {
            let tcp = TcpStream::connect(addr).unwrap();
            tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
            tcp.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
            let project = crate::agent_rpc::RemoteDirectory { cwd: cwd.clone(), location: Default::default() };
            let (shell, title) = RemoteShell::connect(tcp, &addr.to_string(), &token, &project, signed).unwrap();
            assert!(!title.is_empty());
            crate::port_tunnel::prepare_tcp(shell.stream()).unwrap();
            shell
        };
        let mut shell = open(true);
        shell.resize(101, 37).unwrap();
        // Start the results on a fresh line after any interactive shell controls.
        shell.write(b"printf '\\n'; pwd; stty size; sh -c 'echo shell_pid=$PPID'\r").unwrap();
        let deadline = std::time::Instant::now() + SHELL_WAIT;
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
        let deadline = std::time::Instant::now() + SHELL_WAIT;
        while hisyocode_core::sys::cmd("kill").args(["-0", &pid]).output().unwrap().status.success() {
            assert!(std::time::Instant::now() < deadline, "remote shell still running");
            thread::sleep(Duration::from_millis(15));
        }

        let mut shell = open(false);
        shell.write(b"printf '\\nterminal-finished\\n'; exit\r").unwrap();
        let deadline = std::time::Instant::now() + SHELL_WAIT;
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

        let mut shell = open(true);
        drop(server);
        let deadline = std::time::Instant::now() + SHELL_WAIT;
        loop {
            if let Err(error) = shell.read() {
                assert_eq!(error, "接続が切れました");
                break;
            }
            assert!(std::time::Instant::now() < deadline);
        }
    }

    #[test]
    fn link_hmac_authenticates_rpc_and_websocket_and_rejects_reuse_or_changes() {
        use crate::link_identity::authorization_at;

        let _home = crate::backend::IsolatedHome::new();
        let (link_id, token) = hisyocode_core::links::issue("signed link").unwrap();
        let (server, clock) = started();
        let port = server.local_addr().port();
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(clock.load(Ordering::SeqCst));
        let rpc = r#"{"id":"1","method":"sessions.list","body":{}}"#;
        let sign = |method, target, body: &str, time| authorization_at(&token, method, target, body.as_bytes(), time).unwrap();
        let call = |authorization: &str, body: &str| http_exchange(port, &format!(
            "POST /rpc HTTP/1.1\r\nHost: localhost\r\nAuthorization: {authorization}\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        ));
        assert_eq!(call(&sign("GET", "/rpc", rpc, now), rpc).0, 401);
        assert_eq!(call(&sign("POST", "/other", rpc, now), rpc).0, 401);
        assert_eq!(call(&sign("POST", "/rpc?mode=other", rpc, now), rpc).0, 401);
        assert_eq!(call(&sign("POST", "/rpc", rpc, now - Duration::from_secs(121)), rpc).0, 401);
        assert_eq!(call(&sign("POST", "/rpc", rpc, now + Duration::from_secs(121)), rpc).0, 401);
        let signed = sign("POST", "/rpc", rpc, now);
        assert_eq!(call(&signed, &rpc.replace("\"1\"", "\"2\"")).0, 401);
        let (status, response) = call(&signed, rpc);
        assert_eq!(status, 200);
        assert_eq!(serde_json::from_slice::<RpcResponse>(&response).unwrap().error, None);
        assert_eq!(call(&signed, rpc).0, 401);

        let signed = sign("GET", "/ws", "", now);
        expect_reject(dial(port, "/other", Some(header_value(&signed))), 401, UNAUTHORIZED, None);
        let mut socket = dial(port, "/ws", Some(header_value(&signed))).unwrap();
        socket.send(Message::text(rpc)).unwrap();
        assert_eq!(read_response(&mut socket).error, None);
        expect_reject(dial(port, "/ws", Some(header_value(&signed))), 401, UNAUTHORIZED, None);
        let signed_port = sign("GET", "/dev-port?thread=demo&port=8100", "", now);
        expect_reject(dial(port, "/dev-port?thread=demo&port=8101", Some(header_value(&signed_port))),
            401, r#"{"error":"unauthorized"}"#, None);
        hisyocode_core::links::revoke(&link_id).unwrap();
        socket.send(Message::text(rpc)).unwrap();
        assert_eq!(read_response(&mut socket).error.as_deref(), Some(UNAUTHORIZED));
        assert_eq!(call(&sign("POST", "/rpc", rpc, now), rpc).0, 401);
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
        use crate::link_identity::{Challenge, Proof, PATH};
        let identity = |challenge: &Challenge| {
            let body = serde_json::to_string(challenge).unwrap();
            http_exchange(port, &format!(
                "POST {PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{body}", body.len()
            ))
        };
        let challenge = Challenge::new(&token).unwrap();
        let (status, proof) = identity(&challenge);
        assert_eq!(status, 200);
        let proof: Proof = serde_json::from_slice(&proof).unwrap();
        assert!(challenge.verifies(&token, &proof));
        assert!(!Challenge::new(&token).unwrap().verifies(&token, &proof));
        assert_eq!(identity(&Challenge::new("a different link").unwrap()).0, 404);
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
        assert_eq!(identity(&challenge).0, 404);
    }
}
