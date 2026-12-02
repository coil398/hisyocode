//! Pairs one environment socket with one client socket per room and forwards opaque binary frames.

#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

mod launch;

pub use launch::{parse_launch, start, Launch, Running};

use std::collections::HashMap;
use std::io::{ErrorKind, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tungstenite::http::StatusCode;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{accept_hdr_with_config, Message, WebSocket};

const BAD_REQUEST: &str = "bad request";
const UNAUTHORIZED: &str = "unauthorized";
const ROLE_OCCUPIED: &str = "role occupied";
const ROOM_LIMIT: &str = "room limit";
const TOO_MANY: &str = "too many connections";
const REFUSED_ADDRESS: &str = "refused address";
const BIND_FAILED: &str = "bind failed";
const TURN_WAIT: Duration = Duration::from_millis(5);
type MonotonicClock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// Limits for a relay process. Room admission reads `max_rooms` and `max_queued_frames`.
///
/// Defaults are provisional (仮): `max_rooms` 1024, `max_frame_bytes` 64 KiB,
/// `max_queued_frames` 64, `idle_timeout` 60s, `max_conns_per_ip` 16.
#[derive(Clone, Copy, Debug)]
pub struct RelayConfig {
    pub max_rooms: usize,
    pub max_frame_bytes: usize,
    pub socket_timeout: Duration,
    /// Frames waiting on one seat before the sender is closed. Provisional cap (仮): 64.
    pub max_queued_frames: usize,
    /// Close a connection that sends no frame for this long. Any client frame resets it.
    /// Provisional (仮): 60s.
    pub idle_timeout: Duration,
    /// Concurrent connections from one source IP. The next handshake is HTTP 429
    /// `too many connections`, before room admission. Provisional cap (仮): 16.
    pub max_conns_per_ip: usize,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            max_rooms: 1024,
            max_frame_bytes: 64 * 1024,
            socket_timeout: Duration::from_secs(2),
            max_queued_frames: 64,
            idle_timeout: Duration::from_secs(60),
            max_conns_per_ip: 16,
        }
    }
}

/// Entry token. `Debug` is the byte length only.
pub struct RelayToken {
    bytes: Vec<u8>,
}

impl std::fmt::Debug for RelayToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RelayToken(len={})", self.bytes.len())
    }
}

impl RelayToken {
    pub fn from_bytes(bytes: impl AsRef<[u8]>) -> Self {
        Self {
            bytes: bytes.as_ref().to_vec(),
        }
    }

    /// 32 OS-random bytes, hex encoded.
    pub fn generate() -> Self {
        Self {
            bytes: random_hex(32),
        }
    }
}

/// Token check passed into `admit`. `TokenAdmission` is the only implementation.
pub trait Admission: Send + Sync {
    fn check(&self, presented: Option<&[u8]>) -> bool;
}

/// SHA-256 digests of the tokens the operator accepts. Raw tokens are not stored.
pub struct TokenAdmission {
    digests: Vec<[u8; 32]>,
}

impl std::fmt::Debug for TokenAdmission {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TokenAdmission(count={})", self.digests.len())
    }
}

impl TokenAdmission {
    pub fn from_tokens(tokens: &[RelayToken]) -> Self {
        let digests = tokens.iter().map(|token| digest_of(&token.bytes)).collect();
        Self { digests }
    }

    /// SHA-256 digests as 64 lowercase hex characters. Raw tokens are not accepted.
    pub fn from_hex_digests<I, S>(hexes: I) -> Result<Self, &'static str>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        let mut digests = Vec::new();
        for hex in hexes {
            digests.push(decode_digest(hex.as_ref())?);
        }
        Ok(Self { digests })
    }
}

fn decode_digest(hex: &str) -> Result<[u8; 32], &'static str> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return Err("invalid digest");
    }
    let mut digest = [0u8; 32];
    for (index, chunk) in bytes.chunks(2).enumerate() {
        let hi = match hex_val(chunk[0]) {
            Some(value) => value,
            None => return Err("invalid digest"),
        };
        let lo = match hex_val(chunk[1]) {
            Some(value) => value,
            None => return Err("invalid digest"),
        };
        digest[index] = (hi << 4) | lo;
    }
    Ok(digest)
}

impl Admission for TokenAdmission {
    fn check(&self, presented: Option<&[u8]>) -> bool {
        let Some(presented) = presented else {
            return false;
        };
        let digest = digest_of(presented);
        let mut matched = subtle::Choice::from(0);
        for known in &self.digests {
            matched |= digest.as_slice().ct_eq(known.as_slice());
        }
        matched.unwrap_u8() == 1
    }
}

fn digest_of(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_slice());
    out
}

fn random_hex(nbytes: usize) -> Vec<u8> {
    let mut raw = vec![0u8; nbytes];
    read_entropy(&mut raw);
    let mut out = Vec::with_capacity(raw.len() * 2);
    const HEX: &[u8; 16] = b"0123456789abcdef";
    for byte in raw {
        out.push(HEX[(byte >> 4) as usize]);
        out.push(HEX[(byte & 0x0f) as usize]);
    }
    out
}

#[cfg(unix)]
fn read_entropy(buf: &mut [u8]) {
    use std::io::Read;
    let mut file = std::fs::File::open("/dev/urandom").unwrap_or_else(|_| panic!("entropy"));
    file.read_exact(buf).unwrap_or_else(|_| panic!("entropy"));
}

#[cfg(windows)]
fn read_entropy(buf: &mut [u8]) {
    #[link(name = "advapi32")]
    extern "system" {
        fn SystemFunction036(random_buffer: *mut u8, random_buffer_length: u32) -> u8;
    }
    // SAFETY: `buf` is a valid mutable slice and its length fits in `u32` (callers pass 32 bytes).
    let ok = unsafe { SystemFunction036(buf.as_mut_ptr(), buf.len() as u32) };
    if ok == 0 {
        panic!("entropy");
    }
}

#[cfg(not(any(unix, windows)))]
fn read_entropy(buf: &mut [u8]) {
    let _ = buf;
    panic!("entropy");
}

/// Loopback or LAN WebSocket relay. Frame bytes are forwarded or dropped, never stored.
pub struct Relay {
    local_addr: SocketAddr,
    inner: Arc<Inner>,
    conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
    accept: Option<JoinHandle<()>>,
}

struct Inner {
    config: RelayConfig,
    clock: MonotonicClock,
    admission: Arc<dyn Admission>,
    state: Mutex<State>,
    ip_counts: Mutex<HashMap<IpAddr, usize>>,
    stop: AtomicBool,
}

/// One counted connection. Drop releases the source IP, including after an HTTP error.
struct IpPermit {
    inner: Arc<Inner>,
    ip: IpAddr,
}

impl Drop for IpPermit {
    fn drop(&mut self) {
        let mut counts = lock(&self.inner.ip_counts);
        let Some(count) = counts.get_mut(&self.ip) else {
            return;
        };
        if *count <= 1 {
            counts.remove(&self.ip);
        } else {
            *count -= 1;
        }
    }
}

struct State {
    rooms: HashMap<RoomId, Room>,
    next_seat: u64,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
struct RoomId([u8; 16]);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Environment,
    Client,
}

struct Seat {
    id: u64,
    tx: SyncSender<Vec<u8>>,
}

struct Room {
    environment: Option<Seat>,
    client: Option<Seat>,
}

impl Room {
    fn vacant() -> Self {
        Self {
            environment: None,
            client: None,
        }
    }

    fn seat_mut(&mut self, role: Role) -> &mut Option<Seat> {
        match role {
            Role::Environment => &mut self.environment,
            Role::Client => &mut self.client,
        }
    }

    fn peer(&self, role: Role) -> Option<SyncSender<Vec<u8>>> {
        let seat = match role {
            Role::Environment => self.client.as_ref(),
            Role::Client => self.environment.as_ref(),
        };
        seat.map(|seat| seat.tx.clone())
    }

    fn is_empty(&self) -> bool {
        self.environment.is_none() && self.client.is_none()
    }
}

enum AdmitError {
    Unauthorized,
    Occupied,
    Full,
}

struct Joined {
    inner: Arc<Inner>,
    room: RoomId,
    role: Role,
    seat: u64,
    rx: Receiver<Vec<u8>>,
}

impl Drop for Joined {
    fn drop(&mut self) {
        let mut state = lock(&self.inner.state);
        let remove = if let Some(room) = state.rooms.get_mut(&self.room) {
            let seat = room.seat_mut(self.role);
            if seat.as_ref().is_some_and(|seat| seat.id == self.seat) {
                *seat = None;
            }
            room.is_empty()
        } else {
            false
        };
        if remove {
            state.rooms.remove(&self.room);
        }
    }
}

impl Relay {
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    pub fn bind(
        addr: SocketAddr,
        config: RelayConfig,
        admission: impl Admission + 'static,
    ) -> Result<Self, &'static str> {
        Self::bind_with_clock(addr, config, admission, Arc::new(Instant::now))
    }

    fn bind_with_clock(
        addr: SocketAddr,
        config: RelayConfig,
        admission: impl Admission + 'static,
        clock: MonotonicClock,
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
        let inner = Arc::new(Inner {
            config,
            clock,
            admission: Arc::new(admission),
            state: Mutex::new(State {
                rooms: HashMap::new(),
                next_seat: 0,
            }),
            ip_counts: Mutex::new(HashMap::new()),
            stop: AtomicBool::new(false),
        });
        let conns = Arc::new(Mutex::new(Vec::new()));
        let accept = thread::spawn({
            let inner = Arc::clone(&inner);
            let conns = Arc::clone(&conns);
            move || accept_loop(listener, inner, conns)
        });
        Ok(Self {
            local_addr,
            inner,
            conns,
            accept: Some(accept),
        })
    }

    pub fn shutdown(&mut self) {
        self.inner.stop.store(true, Ordering::SeqCst);
        let wake = self
            .inner
            .config
            .socket_timeout
            .max(Duration::from_millis(50));
        let _ = TcpStream::connect_timeout(&self.local_addr, wake);
        if let Some(handle) = self.accept.take() {
            let _ = handle.join();
        }
        let handles = lock(&self.conns).drain(..).collect::<Vec<_>>();
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn address_allowed(addr: SocketAddr) -> bool {
    match addr.ip() {
        IpAddr::V4(ip) => ip.is_loopback() || is_rfc1918(ip) || is_v4_link_local(ip),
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

fn socket_config(max_frame_bytes: usize) -> WebSocketConfig {
    WebSocketConfig::default()
        .write_buffer_size(0)
        .max_message_size(Some(max_frame_bytes))
        .max_frame_size(Some(max_frame_bytes))
}

const MAX_REJECT_THREADS: usize = 16;

struct RejectGuard(Arc<AtomicUsize>);

impl Drop for RejectGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn accept_loop(listener: TcpListener, inner: Arc<Inner>, conns: Arc<Mutex<Vec<JoinHandle<()>>>>) {
    let rejecting = Arc::new(AtomicUsize::new(0));
    loop {
        if inner.stop.load(Ordering::SeqCst) {
            break;
        }
        reap(&conns);
        match listener.accept() {
            Ok((stream, peer)) => {
                if inner.stop.load(Ordering::SeqCst) {
                    break;
                }
                let peer_ip = peer.ip();
                let Some(permit) = try_permit(&inner, peer_ip) else {
                    spawn_too_many(stream, &rejecting, &conns, inner.config.socket_timeout);
                    continue;
                };
                if !prepare_socket(&stream, inner.config.socket_timeout) {
                    continue;
                }
                let inner = Arc::clone(&inner);
                let handle = thread::spawn(move || session(stream, permit, inner));
                lock(&conns).push(handle);
            }
            Err(err) => match err.kind() {
                ErrorKind::Interrupted | ErrorKind::WouldBlock | ErrorKind::TimedOut => continue,
                _ => break,
            },
        }
    }
}

fn spawn_too_many(
    mut stream: TcpStream,
    rejecting: &Arc<AtomicUsize>,
    conns: &Mutex<Vec<JoinHandle<()>>>,
    socket_timeout: Duration,
) {
    if rejecting
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < MAX_REJECT_THREADS).then_some(n + 1)
        })
        .is_err()
    {
        return;
    }
    let guard = RejectGuard(Arc::clone(rejecting));
    let timeout = socket_timeout.min(Duration::from_millis(500));
    let handle = thread::spawn(move || {
        let _guard = guard;
        if !prepare_socket(&stream, timeout) {
            return;
        }
        let mut buf = [0u8; 4096];
        let mut filled = 0;
        let deadline = Instant::now() + timeout;
        while filled < buf.len() && Instant::now() < deadline {
            match stream.read(&mut buf[filled..]) {
                Ok(0) => break,
                Ok(n) => {
                    filled += n;
                    if buf[..filled].windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                Err(err) if err.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let res = format!(
            "HTTP/1.1 429 Too Many Requests\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            TOO_MANY.len(),
            TOO_MANY
        );
        let _ = stream.write_all(res.as_bytes());
        let _ = stream.shutdown(Shutdown::Both);
    });
    lock(conns).push(handle);
}

fn prepare_socket(stream: &TcpStream, timeout: Duration) -> bool {
    stream.set_read_timeout(Some(timeout)).is_ok()
        && stream.set_write_timeout(Some(timeout)).is_ok()
        && stream.set_nodelay(true).is_ok()
}

fn reap(conns: &Mutex<Vec<JoinHandle<()>>>) {
    let pending = std::mem::take(&mut *lock(conns));
    let mut alive = Vec::with_capacity(pending.len());
    for handle in pending {
        if handle.is_finished() {
            let _ = handle.join();
        } else {
            alive.push(handle);
        }
    }
    lock(conns).extend(alive);
}

fn session(stream: TcpStream, _permit: IpPermit, inner: Arc<Inner>) {
    let slot = Arc::new(Mutex::new(None));
    let handshake = {
        let slot = Arc::clone(&slot);
        let inner = Arc::clone(&inner);
        let config = socket_config(inner.config.max_frame_bytes);
        accept_hdr_with_config(
            stream,
            move |request: &Request, response: Response| {
                decide(&inner, &slot, request, response)
            },
            Some(config),
        )
    };
    let joined = lock(&slot).take();
    let socket = match handshake {
        Ok(socket) => socket,
        Err(_) => return,
    };
    let Some(joined) = joined else {
        return;
    };
    let _ = socket.get_ref().set_nonblocking(true);
    drive(socket, joined);
}

fn try_permit(inner: &Arc<Inner>, ip: IpAddr) -> Option<IpPermit> {
    let mut counts = lock(&inner.ip_counts);
    let count = counts.get(&ip).copied().unwrap_or(0);
    if count >= inner.config.max_conns_per_ip {
        return None;
    }
    counts.insert(ip, count + 1);
    drop(counts);
    Some(IpPermit {
        inner: Arc::clone(inner),
        ip,
    })
}

fn decide(
    inner: &Arc<Inner>,
    slot: &Mutex<Option<Joined>>,
    request: &Request,
    response: Response,
) -> Result<Response, ErrorResponse> {
    let (room, role) = match classify(request) {
        Some(parsed) => parsed,
        None => return Err(reject(StatusCode::BAD_REQUEST, BAD_REQUEST)),
    };
    let token_ok = inner.admission.check(presented_token(request));
    let mut state = lock(&inner.state);
    match admit(
        &mut state,
        inner.config.max_rooms,
        inner.config.max_queued_frames,
        token_ok,
        room,
        role,
    ) {
        Ok((seat, rx)) => {
            *lock(slot) = Some(Joined {
                inner: Arc::clone(inner),
                room,
                role,
                seat,
                rx,
            });
            Ok(response)
        }
        Err(AdmitError::Unauthorized) => Err(reject(StatusCode::UNAUTHORIZED, UNAUTHORIZED)),
        Err(AdmitError::Occupied) => Err(reject(StatusCode::CONFLICT, ROLE_OCCUPIED)),
        Err(AdmitError::Full) => Err(reject(StatusCode::SERVICE_UNAVAILABLE, ROOM_LIMIT)),
    }
}

fn presented_token(request: &Request) -> Option<&[u8]> {
    request
        .headers()
        .get("x-hisyocode-relay-token")
        .map(|value| value.as_bytes())
}

fn classify(request: &Request) -> Option<(RoomId, Role)> {
    if request.uri().query().is_some() {
        return None;
    }
    let room = parse_room(request.uri().path())?;
    let role = parse_role(request)?;
    Some((room, role))
}

fn parse_room(path: &str) -> Option<RoomId> {
    let hex = path.strip_prefix("/room/")?;
    if hex.len() != 32 {
        return None;
    }
    let mut raw = [0u8; 16];
    let bytes = hex.as_bytes();
    for (index, chunk) in bytes.chunks(2).enumerate() {
        let hi = hex_val(chunk[0])?;
        let lo = hex_val(chunk[1])?;
        raw[index] = (hi << 4) | lo;
    }
    Some(RoomId(raw))
}

fn hex_val(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        _ => None,
    }
}

fn parse_role(request: &Request) -> Option<Role> {
    let value = request.headers().get("x-hisyocode-role")?.to_str().ok()?;
    match value {
        "environment" => Some(Role::Environment),
        "client" => Some(Role::Client),
        _ => None,
    }
}

/// Token check, then the room table. A failed check does not read or write rooms.
fn admit(
    state: &mut State,
    max_rooms: usize,
    max_queued_frames: usize,
    token_ok: bool,
    room_id: RoomId,
    role: Role,
) -> Result<(u64, Receiver<Vec<u8>>), AdmitError> {
    if !token_ok {
        return Err(AdmitError::Unauthorized);
    }
    let exists = state.rooms.contains_key(&room_id);
    if !exists && state.rooms.len() >= max_rooms {
        return Err(AdmitError::Full);
    }
    let room = state.rooms.entry(room_id).or_insert_with(Room::vacant);
    if room.seat_mut(role).is_some() {
        return Err(AdmitError::Occupied);
    }
    let seat_id = state.next_seat;
    state.next_seat = state.next_seat.wrapping_add(1);
    let (tx, rx) = mpsc::sync_channel(max_queued_frames);
    *room.seat_mut(role) = Some(Seat { id: seat_id, tx });
    Ok((seat_id, rx))
}

fn reject(status: StatusCode, body: &'static str) -> ErrorResponse {
    let mut response = ErrorResponse::new(Some(body.to_string()));
    *response.status_mut() = status;
    response
}

fn drive(mut socket: WebSocket<TcpStream>, joined: Joined) {
    let timeout = joined.inner.config.socket_timeout;
    let idle_timeout = joined.inner.config.idle_timeout;
    let clock = &joined.inner.clock;
    let mut last_frame = clock();
    loop {
        if joined.inner.stop.load(Ordering::SeqCst) {
            break;
        }
        if clock().saturating_duration_since(last_frame) >= idle_timeout {
            let _ = socket.close(None);
            let _ = flush_socket(&mut socket, timeout);
            break;
        }
        if !flush_inbound(&mut socket, &joined.rx, timeout) {
            break;
        }
        match socket.read() {
            Ok(Message::Binary(bytes)) => {
                last_frame = clock();
                if !forward(
                    &joined.inner,
                    joined.room,
                    joined.role,
                    bytes.as_ref().to_vec(),
                ) {
                    let _ = socket.close(None);
                    let _ = flush_socket(&mut socket, timeout);
                    break;
                }
            }
            Ok(Message::Text(_)) | Ok(Message::Frame(_)) => {
                let _ = socket.close(None);
                let _ = flush_socket(&mut socket, timeout);
                break;
            }
            Ok(Message::Ping(_)) => {
                last_frame = clock();
                if !flush_socket(&mut socket, timeout) {
                    break;
                }
            }
            Ok(Message::Pong(_)) => last_frame = clock(),
            Ok(Message::Close(_)) => break,
            Err(tungstenite::Error::Io(err)) if is_block(&err) => {
                match joined.rx.recv_timeout(turn_wait(timeout)) {
                    Ok(bytes) => {
                        if !send_message(&mut socket, Message::binary(bytes), timeout) {
                            break;
                        }
                    }
                    Err(RecvTimeoutError::Timeout) => {}
                    Err(RecvTimeoutError::Disconnected) => break,
                }
            }
            Err(tungstenite::Error::Capacity(_)) => {
                let _ = socket.close(None);
                break;
            }
            Err(_) => break,
        }
    }
}

fn turn_wait(timeout: Duration) -> Duration {
    if timeout < TURN_WAIT {
        timeout
    } else {
        TURN_WAIT
    }
}

fn forward(inner: &Inner, room: RoomId, role: Role, bytes: Vec<u8>) -> bool {
    let peer = {
        let state = lock(&inner.state);
        state.rooms.get(&room).and_then(|entry| entry.peer(role))
    };
    let Some(peer) = peer else {
        return true;
    };
    !matches!(peer.try_send(bytes), Err(TrySendError::Full(_)))
}

fn flush_inbound(
    socket: &mut WebSocket<TcpStream>,
    rx: &Receiver<Vec<u8>>,
    timeout: Duration,
) -> bool {
    while let Ok(bytes) = rx.try_recv() {
        if !send_message(socket, Message::binary(bytes), timeout) {
            return false;
        }
    }
    true
}

fn send_message(socket: &mut WebSocket<TcpStream>, message: Message, timeout: Duration) -> bool {
    match socket.write(message) {
        Ok(()) => flush_socket(socket, timeout),
        Err(tungstenite::Error::Io(err)) if is_block(&err) => flush_socket(socket, timeout),
        Err(tungstenite::Error::WriteBufferFull(_)) => false,
        Err(_) => false,
    }
}

fn flush_socket(socket: &mut WebSocket<TcpStream>, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        match socket.flush() {
            Ok(()) => return true,
            Err(tungstenite::Error::Io(err)) if is_block(&err) => {
                if Instant::now() >= deadline {
                    return false;
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(_) => return false,
        }
    }
}

fn is_block(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv6Addr;
    use tungstenite::client::IntoClientRequest;
    use tungstenite::http::HeaderValue;
    use tungstenite::HandshakeError;

    const CLIENT_TIMEOUT: Duration = Duration::from_millis(700);
    const TEST_TOKEN: &[u8] = b"relay-test-token";

    fn test_config(max_rooms: usize, max_frame_bytes: usize) -> RelayConfig {
        RelayConfig {
            max_rooms,
            max_frame_bytes,
            socket_timeout: Duration::from_millis(200),
            max_queued_frames: 64,
            idle_timeout: Duration::from_secs(60),
            max_conns_per_ip: 16,
        }
    }

    fn test_admission() -> TokenAdmission {
        TokenAdmission::from_tokens(&[RelayToken::from_bytes(TEST_TOKEN)])
    }

    fn start(config: RelayConfig) -> Relay {
        match Relay::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            config,
            test_admission(),
        ) {
            Ok(relay) => relay,
            Err(_) => panic!("mismatch"),
        }
    }

    fn room_path(n: u8) -> String {
        let mut chars = [b'a'; 32];
        const HEX: &[u8; 16] = b"0123456789abcdef";
        chars[30] = HEX[(n >> 4) as usize];
        chars[31] = HEX[(n & 0x0f) as usize];
        match std::str::from_utf8(&chars) {
            Ok(hex) => format!("/room/{hex}"),
            Err(_) => panic!("mismatch"),
        }
    }

    fn dial(
        port: u16,
        path: &str,
        role: Option<&str>,
    ) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
        dial_with(port, path, role, Some(TEST_TOKEN))
    }

    fn dial_with(
        port: u16,
        path: &str,
        role: Option<&str>,
        token: Option<&[u8]>,
    ) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
        let url = format!("ws://127.0.0.1:{port}{path}");
        let mut request = match url.into_client_request() {
            Ok(request) => request,
            Err(_) => panic!("mismatch"),
        };
        if let Some(role) = role {
            let value = match HeaderValue::from_str(role) {
                Ok(value) => value,
                Err(_) => panic!("mismatch"),
            };
            request.headers_mut().insert("x-hisyocode-role", value);
        }
        if let Some(token) = token {
            let value = match HeaderValue::from_bytes(token) {
                Ok(value) => value,
                Err(_) => panic!("mismatch"),
            };
            request.headers_mut().insert("x-hisyocode-relay-token", value);
        }
        let stream = match TcpStream::connect(SocketAddr::from((Ipv4Addr::LOCALHOST, port))) {
            Ok(stream) => stream,
            Err(_) => panic!("mismatch"),
        };
        if !prepare_socket(&stream, CLIENT_TIMEOUT) {
            panic!("mismatch");
        }
        let config = WebSocketConfig::default()
            .write_buffer_size(0)
            .max_message_size(Some(1024 * 1024))
            .max_frame_size(Some(1024 * 1024));
        match tungstenite::client::client_with_config(request, stream, Some(config)) {
            Ok((socket, _)) => Ok(socket),
            Err(HandshakeError::Failure(err)) => Err(err),
            Err(HandshakeError::Interrupted(_)) => panic!("mismatch"),
        }
    }

    fn expect_http(
        result: Result<WebSocket<TcpStream>, tungstenite::Error>,
        status: u16,
        body: &str,
    ) {
        let response = match result {
            Err(tungstenite::Error::Http(response)) => response,
            _ => panic!("mismatch"),
        };
        assert_eq!(response.status().as_u16(), status);
        assert_eq!(response.body().as_deref(), Some(body.as_bytes()));
    }

    fn read_bin(socket: &mut WebSocket<TcpStream>) -> Vec<u8> {
        loop {
            match socket.read() {
                Ok(Message::Binary(bytes)) => return bytes.as_ref().to_vec(),
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => continue,
                _ => panic!("mismatch"),
            }
        }
    }

    fn expect_idle(socket: &mut WebSocket<TcpStream>) {
        match socket.read() {
            Err(tungstenite::Error::Io(err))
                if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {}
            _ => panic!("mismatch"),
        }
    }

    fn expect_closed(socket: &mut WebSocket<TcpStream>) {
        match socket.read() {
            Ok(Message::Close(_)) => {}
            Err(tungstenite::Error::Io(err))
                if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) =>
            {
                panic!("mismatch");
            }
            Err(_) => {}
            Ok(_) => panic!("mismatch"),
        }
    }

    fn wait_dial(port: u16, path: &str, role: &str) -> WebSocket<TcpStream> {
        let start = Instant::now();
        loop {
            match dial(port, path, Some(role)) {
                Ok(socket) => return socket,
                Err(tungstenite::Error::Http(response))
                    if matches!(response.status().as_u16(), 409 | 503)
                        && start.elapsed() < Duration::from_secs(2) => {}
                _ => panic!("mismatch"),
            }
        }
    }

    fn send_bin(socket: &mut WebSocket<TcpStream>, bytes: &[u8]) {
        if socket.send(Message::binary(bytes.to_vec())).is_err() {
            panic!("mismatch");
        }
    }

    #[test]
    fn forwards_binary_both_ways() {
        let relay = start(test_config(8, 1024));
        let port = relay.local_addr().port();
        let path = room_path(1);
        let mut env = match dial(port, &path, Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let mut client = match dial(port, &path, Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let from_env = b"opaque-from-env";
        send_bin(&mut env, from_env);
        assert_eq!(read_bin(&mut client), from_env);
        let from_client = [0u8, 255, 16, 32, 7, 9];
        send_bin(&mut client, &from_client);
        assert_eq!(read_bin(&mut env), from_client);
    }

    #[test]
    fn rooms_do_not_cross() {
        let relay = start(test_config(8, 1024));
        let port = relay.local_addr().port();
        let path_a = room_path(1);
        let path_b = room_path(2);
        let mut a_env = match dial(port, &path_a, Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let mut a_client = match dial(port, &path_a, Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let mut b_env = match dial(port, &path_b, Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let mut b_client = match dial(port, &path_b, Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let marker_a = b"room-a-marker";
        send_bin(&mut a_env, marker_a);
        assert_eq!(read_bin(&mut a_client), marker_a);
        expect_idle(&mut b_client);
        let marker_b = b"room-b-marker";
        send_bin(&mut b_env, marker_b);
        assert_eq!(read_bin(&mut b_client), marker_b);
        expect_idle(&mut a_client);
    }

    #[test]
    fn occupied_role_is_conflict_until_it_disconnects() {
        let relay = start(test_config(8, 1024));
        let port = relay.local_addr().port();
        let path = room_path(3);
        let mut env = match dial(port, &path, Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let client = match dial(port, &path, Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        expect_http(
            dial(port, &path, Some("client")),
            409,
            ROLE_OCCUPIED,
        );
        drop(client);
        let mut client = wait_dial(port, &path, "client");
        let marker = b"after-rejoin";
        send_bin(&mut env, marker);
        assert_eq!(read_bin(&mut client), marker);
    }

    #[test]
    fn bad_room_query_and_role_are_rejected() {
        let relay = start(test_config(8, 1024));
        let port = relay.local_addr().port();
        let path = room_path(4);
        expect_http(dial(port, "/room/abc", Some("client")), 400, BAD_REQUEST);
        expect_http(
            dial(
                port,
                "/room/ABCDEF0123456789ABCDEF0123456789",
                Some("client"),
            ),
            400,
            BAD_REQUEST,
        );
        expect_http(
            dial(port, &format!("{path}?x=1"), Some("environment")),
            400,
            BAD_REQUEST,
        );
        expect_http(dial(port, &path, None), 400, BAD_REQUEST);
        expect_http(dial(port, &path, Some("peer")), 400, BAD_REQUEST);
    }

    #[test]
    fn text_frame_closes_that_connection() {
        let relay = start(test_config(8, 1024));
        let port = relay.local_addr().port();
        let path = room_path(5);
        let mut env = match dial(port, &path, Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let mut client = match dial(port, &path, Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        if env.send(Message::text("not-binary")).is_err() {
            panic!("mismatch");
        }
        expect_closed(&mut env);
        expect_idle(&mut client);
        drop(env);
        let mut env = wait_dial(port, &path, "environment");
        let marker = b"client-still-up";
        send_bin(&mut client, marker);
        assert_eq!(read_bin(&mut env), marker);
    }

    #[test]
    fn oversized_frame_closes_that_connection() {
        let relay = start(test_config(8, 32));
        let port = relay.local_addr().port();
        let path = room_path(6);
        let mut env = match dial(port, &path, Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let mut client = match dial(port, &path, Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let fits = vec![1u8; 32];
        send_bin(&mut env, &fits);
        assert_eq!(read_bin(&mut client), fits);
        let over = vec![2u8; 33];
        let _ = env.send(Message::binary(over));
        expect_closed(&mut env);
        expect_idle(&mut client);
    }

    #[test]
    fn frames_sent_before_peer_joins_are_not_kept() {
        let relay = start(test_config(8, 1024));
        let port = relay.local_addr().port();
        let path = room_path(7);
        let mut env = match dial(port, &path, Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        send_bin(&mut env, b"PLAINTEXT-MARKER-7f3a");
        thread::sleep(Duration::from_millis(250));
        let mut client = match dial(port, &path, Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        expect_idle(&mut client);
        let fresh = b"after-join";
        send_bin(&mut env, fresh);
        assert_eq!(read_bin(&mut client), fresh);
    }

    #[test]
    fn bind_refuses_unspecified_and_public_and_accepts_loopback() {
        let config = RelayConfig::default();
        match Relay::bind(
            SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
            config,
            test_admission(),
        ) {
            Err(err) => assert_eq!(err, REFUSED_ADDRESS),
            Ok(_) => panic!("mismatch"),
        }
        match Relay::bind(
            SocketAddr::from(([8, 8, 8, 8], 0)),
            config,
            test_admission(),
        ) {
            Err(err) => assert_eq!(err, REFUSED_ADDRESS),
            Ok(_) => panic!("mismatch"),
        }
        match Relay::bind(
            SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
            config,
            test_admission(),
        ) {
            Err(err) => assert_eq!(err, REFUSED_ADDRESS),
            Ok(_) => panic!("mismatch"),
        }
        let relay = match Relay::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            config,
            test_admission(),
        ) {
            Ok(relay) => relay,
            Err(_) => panic!("mismatch"),
        };
        assert!(relay.local_addr().ip().is_loopback());
        assert_ne!(relay.local_addr().port(), 0);
    }

    #[test]
    fn room_cap_rejects_a_new_room() {
        let relay = start(test_config(2, 1024));
        let port = relay.local_addr().port();
        let first = match dial(port, &room_path(1), Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let second = match dial(port, &room_path(2), Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        expect_http(
            dial(port, &room_path(3), Some("environment")),
            503,
            ROOM_LIMIT,
        );
        let _client = match dial(port, &room_path(1), Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        drop(second);
        let _third = wait_dial(port, &room_path(3), "environment");
        drop(first);
    }

    #[test]
    fn full_queue_closes_the_sender() {
        let relay = start(RelayConfig {
            max_rooms: 4,
            max_frame_bytes: 64 * 1024,
            socket_timeout: Duration::from_secs(5),
            max_queued_frames: 1,
            idle_timeout: Duration::from_secs(60),
            max_conns_per_ip: 16,
        });
        let port = relay.local_addr().port();
        let path = room_path(10);
        let mut env = match dial(port, &path, Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let client = match dial(port, &path, Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        // The client never reads. Once the kernel buffers on both sides of the
        // relay->client socket are full (well under 64 MiB on every OS), the relay's
        // writer blocks and the one-slot seat queue overflows.
        let payload = vec![9u8; 60 * 1024];
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut closed = false;
        let mut sent = 0;
        while sent < 1100 && Instant::now() < deadline {
            sent += 1;
            match env.send(Message::binary(payload.clone())) {
                Ok(()) => {}
                Err(tungstenite::Error::Io(err)) if is_block(&err) => break,
                Err(_) => {
                    closed = true;
                    break;
                }
            }
        }
        if !closed {
            match env.read() {
                Ok(Message::Close(_)) => closed = true,
                Ok(Message::Ping(_)) | Ok(Message::Pong(_)) => {}
                Ok(_) => panic!("mismatch"),
                Err(tungstenite::Error::Io(err)) if is_block(&err) => {}
                Err(_) => closed = true,
            }
        }
        if !closed {
            panic!("mismatch");
        }
        drop(client);
        drop(env);
    }

    #[test]
    fn token_is_required_before_the_room_table() {
        let relay = start(test_config(0, 1024));
        let port = relay.local_addr().port();
        let path = room_path(12);
        expect_http(
            dial_with(port, &path, Some("environment"), None),
            401,
            UNAUTHORIZED,
        );
        expect_http(
            dial_with(port, &path, Some("environment"), Some(b"not-the-token")),
            401,
            UNAUTHORIZED,
        );
        let query = format!(
            "{path}?token={}",
            match std::str::from_utf8(TEST_TOKEN) {
                Ok(text) => text,
                Err(_) => panic!("mismatch"),
            }
        );
        expect_http(
            dial_with(port, &query, Some("environment"), None),
            400,
            BAD_REQUEST,
        );
        expect_http(
            dial_with(port, &query, Some("environment"), Some(TEST_TOKEN)),
            400,
            BAD_REQUEST,
        );
        expect_http(dial(port, &path, Some("environment")), 503, ROOM_LIMIT);
    }

    #[test]
    fn two_configured_tokens_both_forward() {
        let first = b"token-alpha-fixed";
        let second = b"token-bravo-fixed";
        let admission = TokenAdmission::from_tokens(&[
            RelayToken::from_bytes(first),
            RelayToken::from_bytes(second),
        ]);
        let relay = match Relay::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            test_config(8, 1024),
            admission,
        ) {
            Ok(relay) => relay,
            Err(_) => panic!("mismatch"),
        };
        let port = relay.local_addr().port();
        let path = room_path(11);
        let mut env = match dial_with(port, &path, Some("environment"), Some(first)) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let mut client = match dial_with(port, &path, Some("client"), Some(second)) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let marker = b"both-tokens";
        send_bin(&mut env, marker);
        assert_eq!(read_bin(&mut client), marker);
    }

    #[test]
    fn idle_timeout_closes_silence_and_frames_keep_the_connection() {
        let now = Arc::new(Mutex::new(Instant::now()));
        let relay_now = Arc::clone(&now);
        let relay = Relay::bind_with_clock(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            RelayConfig {
                socket_timeout: Duration::from_millis(20),
                idle_timeout: Duration::from_millis(200),
                ..test_config(4, 1024)
            },
            test_admission(),
            Arc::new(move || *lock(&relay_now)),
        )
        .unwrap();
        let port = relay.local_addr().port();
        let mut silent = match dial(port, &room_path(20), Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        if silent
            .get_ref()
            .set_read_timeout(Some(Duration::from_secs(2)))
            .is_err()
        {
            panic!("mismatch");
        }
        if silent.send(Message::Ping(Vec::new().into())).is_err() {
            panic!("mismatch");
        }
        if !matches!(silent.read(), Ok(Message::Pong(_))) {
            panic!("mismatch");
        }
        *lock(&now) += Duration::from_millis(201);
        expect_closed(&mut silent);

        let mut active = match dial(port, &room_path(21), Some("environment")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        let mut peer = match dial(port, &room_path(21), Some("client")) {
            Ok(socket) => socket,
            Err(_) => panic!("mismatch"),
        };
        for tick in 0u8..6 {
            send_bin(&mut active, &[tick]);
            let received = match peer.read() {
                Ok(Message::Binary(bytes)) => bytes.as_ref().to_vec(),
                Ok(message) => panic!("unexpected message at tick {tick}: {message:?}"),
                Err(error) => panic!("read failed at tick {tick}: {error:?}"),
            };
            assert_eq!(received, [tick]);
            send_bin(&mut peer, &[tick]);
            assert_eq!(read_bin(&mut active), [tick]);
            *lock(&now) += Duration::from_millis(100);
        }
        send_bin(&mut peer, b"still-open");
        assert_eq!(read_bin(&mut active), b"still-open");
    }

    #[test]
    fn same_ip_over_the_cap_is_rejected_until_one_closes() {
        let relay = start(RelayConfig {
            max_conns_per_ip: 2,
            ..test_config(8, 1024)
        });
        let port = relay.local_addr().port();
        expect_http(
            dial_with(port, &room_path(30), Some("environment"), Some(b"nope")),
            401,
            UNAUTHORIZED,
        );
        let first = dial_when_ip_allows(port, &room_path(30), "environment");
        let second = dial_when_ip_allows(port, &room_path(31), "environment");
        expect_http(
            dial(port, &room_path(32), Some("environment")),
            429,
            TOO_MANY,
        );
        drop(first);
        let _reopened = dial_when_ip_allows(port, &room_path(32), "environment");
        drop(second);
    }

    fn dial_when_ip_allows(port: u16, path: &str, role: &str) -> WebSocket<TcpStream> {
        let start = Instant::now();
        loop {
            match dial(port, path, Some(role)) {
                Ok(socket) => return socket,
                Err(tungstenite::Error::Http(response))
                    if response.status().as_u16() == 429
                        && start.elapsed() < Duration::from_secs(2) =>
                {
                    thread::sleep(Duration::from_millis(10));
                }
                _ => panic!("mismatch"),
            }
        }
    }

    #[test]
    fn debug_hides_the_token() {
        let secret = b"fixed-test-token-value";
        let token = RelayToken::from_bytes(secret);
        let admission = TokenAdmission::from_tokens(std::slice::from_ref(&token));
        let config = RelayConfig::default();
        let token_debug = format!("{token:?}");
        let admission_debug = format!("{admission:?}");
        let config_debug = format!("{config:?}");
        if token_debug != format!("RelayToken(len={})", secret.len()) {
            panic!("mismatch");
        }
        if admission_debug != "TokenAdmission(count=1)" {
            panic!("mismatch");
        }
        if !hides(&token_debug, secret)
            || !hides(&admission_debug, secret)
            || !hides(&config_debug, secret)
        {
            panic!("mismatch");
        }
        let generated = RelayToken::generate();
        let again = RelayToken::generate();
        if generated.bytes.len() != 64 || again.bytes.len() != 64 {
            panic!("mismatch");
        }
        if generated.bytes.iter().any(|byte| !is_hex(*byte)) || generated.bytes == again.bytes {
            panic!("mismatch");
        }
        let generated_debug = format!("{generated:?}");
        if generated_debug != "RelayToken(len=64)" || !hides(&generated_debug, &generated.bytes) {
            panic!("mismatch");
        }
    }

    fn is_hex(byte: u8) -> bool {
        matches!(byte, b'0'..=b'9' | b'a'..=b'f')
    }

    fn hides(rendered: &str, secret: &[u8]) -> bool {
        if let Ok(text) = std::str::from_utf8(secret) {
            if rendered.contains(text) {
                return false;
            }
        }
        let mut hex = String::with_capacity(secret.len() * 2);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in secret {
            hex.push(HEX[(byte >> 4) as usize] as char);
            hex.push(HEX[(byte & 0x0f) as usize] as char);
        }
        !rendered.contains(&hex)
    }
}
