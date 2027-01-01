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
use crate::phone::phone_auth::DeviceKind;
use crate::phone::phone_rpc::Phone;
use crate::{Loopback, RpcRequest, RpcResponse};

mod pair_fails;
mod phone;
mod plain_http;
mod tunnel;

#[cfg(test)]
use pair_fails::PAIR_FAIL_WINDOW;
pub(crate) use pair_fails::PairFails;
#[cfg(test)]
pub(crate) use pair_fails::PAIR_FAIL_LIMIT;
use phone::{claim_phone, phone_device, phone_response, PairAction};
use plain_http::{authorize, finish_pair, handle_plain_http};
use tunnel::{ReplayStream, handle_dev_port, handle_terminal};

const TICKET_TTL: Duration = Duration::from_secs(30);
const PHONE_INVITE_TTL: Duration = Duration::from_secs(120);
const IO_TIMEOUT: Duration = Duration::from_secs(2);
const ACCEPT_WAIT: Duration = Duration::from_millis(200);
const ACCEPT_POLL: Duration = Duration::from_millis(25);
const PHONE_LIST_WAIT: Duration = Duration::from_millis(250);
const PHONE_READ_WAIT: Duration = Duration::from_secs(8);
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

struct Shared<I, B> {
    pair: Mutex<PairState<I>>,
    guest_fails: Mutex<PairFails>,
    link_nonces: UsedNonces,
    desktop_link: Option<hisyocode_core::text::links::Link>,
    desktop_work: Arc<Mutex<DesktopWork>>,
    automation_rate: Mutex<crate::automation_http::IngressRate>,
    rpc: mpsc::SyncSender<Job<B>>,
    phone_list: Arc<(Mutex<PhoneList>, Condvar)>,
    phone_sidebar: Option<crate::phone::phone_sidebar::PhoneSidebar>,
    phone_home: Option<PathBuf>,
    phone_images: crate::phone::phone_images::PhoneImages,
    supervisor: Option<hisyocode_core::agent::Supervisor>,
    lsp_pool: Arc<std::sync::OnceLock<hisyocode_core::lsp::LspPool>>,
    owns_supervisor: bool,
    remotes: Option<crate::mcp::RemoteCall>,
    clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
    mcp_auth: crate::mcp::mcp_auth::Authorization,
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

    fn desktop_shutdown_blockers_locked(&self, work: &DesktopWork) -> Option<String> {
        let mut parts = Vec::new();
        if work.requests != 0 {
            parts.push(format!("requests={}", work.requests));
        }
        if let Some(sup) = self.supervisor.as_ref() {
            if let Some(active) = sup.active_work_summary() {
                parts.push(active);
            } else if sup.has_active_work() {
                parts.push("active=unknown".to_owned());
            }
        }
        (!parts.is_empty()).then(|| parts.join(" "))
    }

    fn request_desktop_shutdown(&self, id: String, link_id: Option<&str>) -> RpcResponse {
        let Some(link) = &self.desktop_link else {
            return crate::fail(id, "desktop background only");
        };
        if link_id != Some(link.id.as_str()) {
            return crate::fail(id, UNAUTHORIZED);
        }
        let (already_requested, blockers) = {
            let mut work = lock(&self.desktop_work);
            let already = work.shutdown_requested;
            work.shutdown_requested = true;
            let blockers = self.desktop_shutdown_blockers_locked(&work);
            (already, blockers)
        };
        let already = if already_requested { "true" } else { "false" };
        let blockers = blockers.as_deref().unwrap_or("none");
        hisyocode_core::dlog::kv(
            "desktop_background.shutdown_requested",
            &[("already_requested", already), ("blockers", blockers)],
        );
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DesktopShutdownCheck {
    NotRequested,
    Deferred(String),
    Ready,
}

impl<I, B> Server<I, B> {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub(crate) fn check_desktop_shutdown(&self) -> DesktopShutdownCheck {
        if self.shared.desktop_link.is_none() {
            return DesktopShutdownCheck::NotRequested;
        }
        let work = lock(&self.shared.desktop_work);
        if !work.shutdown_requested {
            return DesktopShutdownCheck::NotRequested;
        }
        if let Some(blockers) = self.shared.desktop_shutdown_blockers_locked(&work) {
            return DesktopShutdownCheck::Deferred(blockers);
        }
        // Commit the transport shutdown while no accepted request is in flight.
        self.stop.store(true, Ordering::SeqCst);
        DesktopShutdownCheck::Ready
    }

    #[cfg(test)]
    pub(crate) fn stop_desktop_when_idle(&self) -> bool {
        matches!(self.check_desktop_shutdown(), DesktopShutdownCheck::Ready)
    }

    pub(crate) fn shutdown_owned_supervisor(&self) {
        if self.shared.owns_supervisor {
            if let Some(supervisor) = &self.shared.supervisor {
                supervisor.shutdown();
            }
        }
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
        for (_, handle) in self.listeners.drain(..) {
            handle.thread().unpark();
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
        Self::bind_with_mcp(addr, issuer, backend, clock, crate::mcp::mcp_auth::Authorization::memory())
    }

    pub fn bind_with_mcp(
        addr: SocketAddr,
        issuer: I,
        backend: B,
        clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
        mcp_auth: crate::mcp::mcp_auth::Authorization,
    ) -> Result<Self, &'static str> {
        Self::bind_with_links(addr, issuer, backend, clock, mcp_auth, None)
    }

    pub fn bind_with_links(
        addr: SocketAddr, issuer: I, backend: B,
        clock: Arc<dyn Fn() -> SystemTime + Send + Sync>,
        mcp_auth: crate::mcp::mcp_auth::Authorization,
        desktop_link: Option<hisyocode_core::text::links::Link>,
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
        let (rpc, jobs) = mpsc::sync_channel::<Job<B>>(16);
        if desktop_link.is_some() {
            if let Some(supervisor) = backend.supervisor() {
                supervisor.enable_subscription_journal();
            }
        }
        let lsp_pool = Arc::new(std::sync::OnceLock::new());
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
            phone_images: crate::phone::phone_images::PhoneImages::default(),
            supervisor: backend.supervisor().map(|supervisor| supervisor.handle()),
            lsp_pool: Arc::clone(&lsp_pool),
            owns_supervisor: backend.supervisor().is_some_and(hisyocode_core::agent::Supervisor::is_owner),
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
                let mut loopback = Loopback::with_lsp_pool(backend, lsp_pool);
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
        if server.listen(listener, local_addr).is_err() {
            server.shutdown();
            return Err(BIND_FAILED);
        }
        Ok(server)
    }

    fn listen(&mut self, listener: TcpListener, addr: SocketAddr) -> std::io::Result<()> {
        listener.set_nonblocking(true)?;
        let stop = self.stop.clone();
        let shared = self.shared.clone();
        let conns = self.conns.clone();
        let accept = thread::spawn(move || accept_loop(listener, stop, shared, conns));
        self.listeners.push((addr, accept));
        Ok(())
    }

    pub(crate) fn listen_on_loopback(&mut self) -> std::io::Result<()> {
        let addr = SocketAddr::from(([127, 0, 0, 1], self.local_addr.port()));
        if self.local_addr != addr {
            let listener = TcpListener::bind(addr)?;
            self.listen(listener, addr)?;
        }
        Ok(())
    }

    pub fn has_v4_loopback(&self) -> bool {
        self.listeners.iter().any(|(addr, _)| addr.ip() == IpAddr::V4(Ipv4Addr::LOCALHOST))
    }

    pub fn issue_code(&self, ttl: Duration) -> PairingCode {
        lock(&self.shared.pair).pairing.issue((self.shared.clock)(), ttl)
    }

    #[cfg(test)]
    pub(crate) fn read_ticket_for_test(&self) -> Ticket {
        let now = (self.shared.clock)();
        lock(&self.shared.pair).pairing.one_shot_ticket_for_test(now, TokenScope::Read)
    }

    pub fn redeem(&self, code: &PairingCode) -> Result<Ticket, RedeemError> {
        lock(&self.shared.pair).pairing.redeem(code, (self.shared.clock)())
    }

    pub(crate) fn phone_tick(&self) -> (Vec<crate::phone::phone_push::Notice>, crate::phone::phone_push::ActivityStates) {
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
                if stream.set_nonblocking(false).is_err() {
                    continue;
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
                ErrorKind::Interrupted | ErrorKind::ConnectionReset | ErrorKind::ConnectionAborted => {
                    continue
                }
                ErrorKind::WouldBlock | ErrorKind::TimedOut => thread::park_timeout(ACCEPT_POLL),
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
            &shared.automation_rate, crate::phone::guest_web::rate_limit_peer(peer, &request), (shared.clock)());
        return;
    }
    if crate::phone::guest_web::handles(&request.path) {
        crate::phone::guest_web::serve(&mut stream, &request, shared.phone_home.as_deref(),
            crate::phone::guest_web::rate_limit_peer(peer, &request), &shared.guest_fails, || (shared.clock)(), |link| {
                shared.call(move |loopback, _| crate::phone::guest_web::thread(&loopback.backend, &link))
                    .ok_or_else(|| BACKEND_UNAVAILABLE.to_owned())?
            });
        return;
    }
    let protected = request.is_websocket_upgrade() || request.path == PAIR_PATH
        || request.path == "/rpc" || request.path.starts_with("/phone")
        || crate::mcp::mcp_http::handles(&request.path);
    if protected {
        use hisyocode_core::remote::guest_links::is_guest_credential;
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
            crate::phone::guest_web::unauthorized(&mut stream);
            return;
        }
    }
    if crate::mcp::mcp_http::handles(&request.path) {
        crate::mcp::mcp_http::serve(&mut stream, &request, peer, &shared.mcp_auth,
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
                    crate::phone::phone_web::secure_origin(header("origin"), header("host"), header("sec-fetch-site"))?;
                    Some((crate::phone::phone_web::token(header("cookie")?)?, DeviceKind::Web))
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
    hisyocode_core::text::links::verify(token).ok().flatten()
}

fn links_for_listener<I, B>(shared: &Shared<I, B>) -> Option<Vec<hisyocode_core::text::links::Link>> {
    match shared.desktop_link.as_ref() {
        Some(link) => Some(vec![link.clone()]),
        None => hisyocode_core::text::links::list().ok(),
    }
}

fn linked_id_active<I, B>(shared: &Shared<I, B>, id: &str) -> bool {
    links_for_listener(shared).is_some_and(|links| links.iter().any(|link| link.id == id))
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

pub(crate) fn write_method(method: &str) -> bool {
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
            | "lsp.control"
            | "lsp.install"
            | "app.update"
            | crate::DESKTOP_SHUTDOWN_WHEN_IDLE
            | crate::SUPERVISOR_CALL
    ) || crate::phone::phone_rpc::PHONE_WRITES.contains(&method)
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
    if crate::rpc::lsp_rpc::is_lsp_method(&request.method) {
        return dispatch_lsp(shared, request);
    }
    call_loopback(shared, request)
}

fn dispatch_lsp<I, B: Backend + 'static>(
    shared: &Shared<I, B>,
    request: RpcRequest,
) -> RpcResponse {
    let home = shared
        .phone_home
        .clone()
        .unwrap_or_else(hisyocode_core::sys::home_dir);
    crate::rpc::lsp_rpc::dispatch_with_roots(
        &shared.lsp_pool,
        &home,
        shared.supervisor.as_ref(),
        || {
            shared
                .call(|loopback, _| {
                    crate::rpc::lsp_rpc::collect_session_roots(&loopback.backend().sessions())
                })
                .unwrap_or_default()
        },
        request.id,
        &request.method,
        request.body,
    )
}

fn update_linked_app<I, B>(shared: &Shared<I, B>, id: String) -> RpcResponse {
    if shared.desktop_link.is_some() {
        return crate::fail(id, "バックグラウンドは画面と別に更新してください");
    }
    crate::app_update(id)
}

fn delegate_rpc(supervisor: Option<&hisyocode_core::agent::Supervisor>, request: RpcRequest) -> RpcResponse {
    crate::rpc::agent_rpc::dispatch(supervisor, request.id, &request.method, request.body)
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
mod tests;
