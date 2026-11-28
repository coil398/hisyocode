//! WebSocket client to a caller-supplied relay address. The relay sees ciphertext only.

use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::protocol::WebSocketConfig;
use tungstenite::{Message, WebSocket};

use crate::e2e::{is_hello, Channel, E2eError, Frame, Handshake, Identity, PairMode, PinStore, Role};
use crate::{RpcRequest, RpcResponse};

const IO_TIMEOUT: Duration = Duration::from_millis(500);
const HANDSHAKE_LIMIT: Duration = Duration::from_secs(3);
const CONFIRM: &[u8] = &[0x01];

/// Socket or handshake failure. The label has no address, key, or payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkError {
    Transport,
    E2e(E2eError),
    /// ペアリングコードが使えない（使用済み・期限切れ・不明）。接続前に止める。
    Code(crate::pairing::RedeemError),
}

impl LinkError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::E2e(err) => err.as_str(),
            Self::Code(err) => err.as_str(),
        }
    }
}

impl std::fmt::Display for LinkError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

enum ReadOne {
    Bin(Vec<u8>),
    Wait,
    Dead,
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

    /// 32 OS-random bytes, hex encoded, drawn from the pairing issuer.
    pub fn generate() -> Self {
        let mut raw = [0u8; 32];
        crate::pairing::read_entropy(&mut raw);
        let mut bytes = Vec::with_capacity(raw.len() * 2);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in raw {
            bytes.push(HEX[(byte >> 4) as usize]);
            bytes.push(HEX[(byte & 0x0f) as usize]);
        }
        Self { bytes }
    }

    #[cfg(test)]
    pub(crate) fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Encrypted session over a relay WebSocket. `Debug` is the role only.
pub struct RelayLink {
    role: Role,
    channel: Channel,
    socket: WebSocket<TcpStream>,
    peer_hello: Vec<u8>,
}

impl std::fmt::Debug for RelayLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "RelayLink(role={:?})", self.role)
    }
}

impl RelayLink {
    pub fn connect(
        relay_addr: SocketAddr,
        room: &[u8],
        token: &RelayToken,
        role: Role,
        identity: &Identity,
        pins: &mut impl PinStore,
        mode: PairMode<'_>,
    ) -> Result<Self, LinkError> {
        if room.len() != 16 {
            return Err(LinkError::E2e(E2eError::Malformed));
        }
        let mut socket = dial(relay_addr, room, token, role)?;
        let handshake = Handshake::new(role, identity);
        let hello = handshake.hello(mode);
        let peer_hello = exchange_hello(&mut socket, &hello)?;
        let opened = handshake
            .accept(identity, &peer_hello, room, mode, pins)
            .map_err(LinkError::E2e)?;
        let mut link = Self {
            role,
            channel: opened.channel,
            socket,
            peer_hello,
        };
        if matches!(mode, PairMode::Pair(_)) {
            link.confirm()?;
            pins.put(room, opened.peer_identity)
                .map_err(|_| LinkError::Transport)?;
        }
        Ok(link)
    }

    /// 環境側の初回ペア。接続より先にコードを使用済みにする（`/pair` と共通の表）。
    /// `claim` が拒んだら relay へは繋がない。
    pub fn pair_environment(
        relay_addr: SocketAddr,
        room: &[u8],
        token: &RelayToken,
        identity: &Identity,
        pins: &mut impl PinStore,
        code: &crate::pairing::PairingCode,
        claim: impl FnOnce(&crate::pairing::PairingCode) -> Result<(), crate::pairing::RedeemError>,
    ) -> Result<Self, LinkError> {
        claim(code).map_err(LinkError::Code)?;
        Self::connect(
            relay_addr,
            room,
            token,
            Role::Environment,
            identity,
            pins,
            PairMode::Pair(code),
        )
    }

    pub fn send(&mut self, plaintext: &[u8]) -> Result<(), LinkError> {
        let frame = self.channel.seal(plaintext).map_err(LinkError::E2e)?;
        write_bin(&mut self.socket, &frame.encode())
    }

    pub fn recv(&mut self) -> Result<Vec<u8>, LinkError> {
        let deadline = Instant::now() + HANDSHAKE_LIMIT;
        loop {
            if Instant::now() >= deadline {
                return Err(LinkError::Transport);
            }
            match read_one(&mut self.socket) {
                ReadOne::Bin(bytes) if is_hello(&bytes) => {}
                ReadOne::Bin(bytes) => {
                    let frame = Frame::decode(&bytes).map_err(LinkError::E2e)?;
                    return self.channel.open(&frame).map_err(LinkError::E2e);
                }
                ReadOne::Wait => {}
                ReadOne::Dead => return Err(LinkError::Transport),
            }
        }
    }

    /// Recv until a frame, the socket dies, a new peer hello arrives, or `stop` is set.
    /// Idle timeout is not fatal.
    pub(crate) fn recv_wait(&mut self, stop: &AtomicBool) -> Result<Vec<u8>, LinkError> {
        const PING_INTERVAL: Duration = Duration::from_secs(30);
        let mut last_ping = Instant::now();
        loop {
            if stop.load(Ordering::SeqCst) {
                return Err(LinkError::Transport);
            }
            match read_one(&mut self.socket) {
                // The handshake leaves duplicate hellos in flight. A different hello is a peer
                // that restarted. This link's keys are stale, so end it and let the caller
                // rejoin the room for a fresh handshake.
                ReadOne::Bin(bytes) if is_hello(&bytes) => {
                    if bytes != self.peer_hello {
                        return Err(LinkError::Transport);
                    }
                    last_ping = Instant::now();
                }
                ReadOne::Bin(bytes) => {
                    let frame = Frame::decode(&bytes).map_err(LinkError::E2e)?;
                    return self.channel.open(&frame).map_err(LinkError::E2e);
                }
                ReadOne::Wait => {
                    if last_ping.elapsed() >= PING_INTERVAL {
                        if self.socket.send(Message::Ping(Default::default())).is_err() {
                            return Err(LinkError::Transport);
                        }
                        last_ping = Instant::now();
                    }
                }
                ReadOne::Dead => return Err(LinkError::Transport),
            }
        }
    }

    fn confirm(&mut self) -> Result<(), LinkError> {
        let frame = self.channel.seal(CONFIRM).map_err(LinkError::E2e)?;
        write_bin(&mut self.socket, &frame.encode())?;
        let deadline = Instant::now() + HANDSHAKE_LIMIT;
        loop {
            if Instant::now() >= deadline {
                return Err(LinkError::Transport);
            }
            match read_one(&mut self.socket) {
                ReadOne::Bin(bytes) if is_hello(&bytes) => {}
                ReadOne::Bin(bytes) => {
                    let frame = Frame::decode(&bytes).map_err(LinkError::E2e)?;
                    let plain = self.channel.open(&frame).map_err(LinkError::E2e)?;
                    if plain.as_slice() != CONFIRM {
                        return Err(LinkError::E2e(E2eError::Tampered));
                    }
                    return Ok(());
                }
                ReadOne::Wait => {}
                ReadOne::Dead => return Err(LinkError::Transport),
            }
        }
    }
}

/// RpcRequest / RpcResponse over an established RelayLink.
pub struct RelayClient {
    link: RelayLink,
}

impl RelayClient {
    pub fn new(link: RelayLink) -> Self {
        Self { link }
    }

    pub fn call(&mut self, request: RpcRequest) -> Result<RpcResponse, LinkError> {
        let bytes = match serde_json::to_vec(&request) {
            Ok(bytes) => bytes,
            Err(_) => return Err(LinkError::E2e(E2eError::Malformed)),
        };
        self.link.send(&bytes)?;
        let reply = self.link.recv()?;
        match serde_json::from_slice(&reply) {
            Ok(response) => Ok(response),
            Err(_) => Err(LinkError::E2e(E2eError::Malformed)),
        }
    }
}

fn exchange_hello(socket: &mut WebSocket<TcpStream>, hello: &[u8; 66]) -> Result<Vec<u8>, LinkError> {
    let deadline = Instant::now() + HANDSHAKE_LIMIT;
    write_bin(socket, hello)?;
    let mut sent = Instant::now();
    loop {
        if Instant::now() >= deadline {
            return Err(LinkError::Transport);
        }
        match read_one(socket) {
            ReadOne::Bin(bytes) if is_hello(&bytes) => {
                write_bin(socket, hello)?;
                return Ok(bytes);
            }
            ReadOne::Bin(_) => return Err(LinkError::E2e(E2eError::Malformed)),
            ReadOne::Wait => {
                if sent.elapsed() >= IO_TIMEOUT {
                    write_bin(socket, hello)?;
                    sent = Instant::now();
                }
            }
            ReadOne::Dead => return Err(LinkError::Transport),
        }
    }
}

fn dial(
    addr: SocketAddr,
    room: &[u8],
    token: &RelayToken,
    role: Role,
) -> Result<WebSocket<TcpStream>, LinkError> {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match dial_once(addr, room, token, role) {
            DialOnce::Ready(socket) => return Ok(socket),
            DialOnce::Occupied if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            DialOnce::Occupied | DialOnce::Failed => return Err(LinkError::Transport),
        }
    }
}

enum DialOnce {
    Ready(WebSocket<TcpStream>),
    Occupied,
    Failed,
}

fn dial_once(addr: SocketAddr, room: &[u8], token: &RelayToken, role: Role) -> DialOnce {
    let url = format!("ws://{addr}/room/{}", room_hex(room));
    let mut request = match url.into_client_request() {
        Ok(request) => request,
        Err(_) => return DialOnce::Failed,
    };
    let name = match role {
        Role::Environment => "environment",
        Role::Client => "client",
    };
    let token_value = match HeaderValue::from_bytes(&token.bytes) {
        Ok(value) => value,
        Err(_) => return DialOnce::Failed,
    };
    request
        .headers_mut()
        .insert("x-hisyocode-role", HeaderValue::from_static(name));
    request
        .headers_mut()
        .insert("x-hisyocode-relay-token", token_value);
    let stream = match TcpStream::connect_timeout(&addr, IO_TIMEOUT) {
        Ok(stream) => stream,
        Err(_) => return DialOnce::Failed,
    };
    if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_nodelay(true).is_err()
    {
        return DialOnce::Failed;
    }
    let config = WebSocketConfig::default()
        .write_buffer_size(0)
        .max_message_size(Some(256 * 1024))
        .max_frame_size(Some(256 * 1024));
    match tungstenite::client::client_with_config(request, stream, Some(config)) {
        Ok((socket, _)) => DialOnce::Ready(socket),
        Err(tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response)))
            if response.status().as_u16() == 409 =>
        {
            DialOnce::Occupied
        }
        Err(_) => DialOnce::Failed,
    }
}

fn room_hex(room: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(room.len() * 2);
    for byte in room {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0f) as usize] as char);
    }
    out
}

fn write_bin(socket: &mut WebSocket<TcpStream>, bytes: &[u8]) -> Result<(), LinkError> {
    match socket.send(Message::binary(bytes.to_vec())) {
        Ok(()) => Ok(()),
        Err(_) => Err(LinkError::Transport),
    }
}

fn read_one(socket: &mut WebSocket<TcpStream>) -> ReadOne {
    match socket.read() {
        Ok(Message::Binary(bytes)) => ReadOne::Bin(bytes.as_ref().to_vec()),
        Ok(Message::Ping(_)) => {
            let _ = socket.flush();
            ReadOne::Wait
        }
        Ok(Message::Pong(_)) => ReadOne::Wait,
        Ok(Message::Close(_)) => ReadOne::Dead,
        Ok(_) => ReadOne::Dead,
        Err(tungstenite::Error::Io(err)) if is_block(&err) => ReadOne::Wait,
        Err(_) => ReadOne::Dead,
    }
}

fn is_block(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{fixture_session, Backend, MemoryBackend};
    use crate::e2e::{FilePins, MemoryPins, PinStore};
    use crate::pairing::{Issuer, OsIssuer, PairingCode};
    use crate::serve_relay;
    use hisyocode_core::permit::DecideReq;
    use hisyocode_core::send::SendReq;
    use hisyocode_core::session::{AgentKind, Session, SessionId};
    use hisyocode_relay::{Relay, RelayConfig, RelayToken as ConfiguredToken, TokenAdmission};
    use std::io::{Read, Write};
    use std::net::{Ipv4Addr, TcpListener};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::{self, Receiver};
    use std::sync::{Arc, Mutex};
    use std::thread::{self, JoinHandle};

    const JOIN_LIMIT: Duration = Duration::from_secs(8);
    const LINK_TOKEN: &[u8] = b"link-test-token";

    fn link_token() -> RelayToken {
        RelayToken::from_bytes(LINK_TOKEN)
    }
    const ENV_MSGS: [&[u8]; 3] = [b"env-body-alpha", b"env-body-bravo", b"env-body-charlie"];
    const CLIENT_MSGS: [&[u8]; 3] = [
        b"client-body-alpha",
        b"client-body-bravo",
        b"client-body-charlie",
    ];

    enum OwnedMode {
        Pair(PairingCode),
        Reconnect,
    }

    struct Report<P> {
        identity: Identity,
        pins: P,
        debug: String,
        got: Result<Vec<Vec<u8>>, LinkError>,
    }

    fn fresh_code() -> PairingCode {
        let mut issuer = OsIssuer;
        issuer.code()
    }

    fn room(n: u8) -> [u8; 16] {
        let mut raw = [0x21; 16];
        raw[15] = n;
        raw
    }

    fn start_relay() -> Relay {
        let configured = ConfiguredToken::from_bytes(LINK_TOKEN);
        let admission = TokenAdmission::from_tokens(std::slice::from_ref(&configured));
        match Relay::bind(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            RelayConfig::default(),
            admission,
        ) {
            Ok(relay) => relay,
            Err(_) => panic!("mismatch"),
        }
    }

    fn spawn_side<P>(
        addr: SocketAddr,
        room: [u8; 16],
        role: Role,
        identity: Identity,
        mut pins: P,
        mode: OwnedMode,
        outgoing: Vec<Vec<u8>>,
        incoming: usize,
    ) -> (Receiver<Report<P>>, JoinHandle<()>)
    where
        P: PinStore + Send + 'static,
    {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            let result = (|| {
                let paired = match &mode {
                    OwnedMode::Pair(code) => PairMode::Pair(code),
                    OwnedMode::Reconnect => PairMode::Reconnect,
                };
                let token = link_token();
                let mut link =
                    RelayLink::connect(addr, &room, &token, role, &identity, &mut pins, paired)?;
                let debug = format!("{link:?}");
                let mut got = Vec::with_capacity(incoming);
                for msg in &outgoing {
                    link.send(msg)?;
                }
                for _ in 0..incoming {
                    got.push(link.recv()?);
                }
                Ok((debug, got))
            })();
            let (debug, got) = match result {
                Ok((debug, got)) => (debug, Ok(got)),
                Err(err) => (String::new(), Err(err)),
            };
            let _ = tx.send(Report {
                identity,
                pins,
                debug,
                got,
            });
        });
        (rx, handle)
    }

    fn take<P>(rx: Receiver<Report<P>>, handle: JoinHandle<()>) -> Report<P> {
        match rx.recv_timeout(JOIN_LIMIT) {
            Ok(report) => {
                let _ = handle.join();
                report
            }
            Err(_) => panic!("timeout"),
        }
    }

    fn owned_bytes(msgs: &[&[u8]]) -> Vec<Vec<u8>> {
        msgs.iter().map(|msg| msg.to_vec()).collect()
    }

    fn expect_messages(got: &[Vec<u8>], want: &[&[u8]]) {
        if got.len() != want.len() {
            panic!("mismatch");
        }
        for (got, want) in got.iter().zip(want.iter()) {
            if got.as_slice() != *want {
                panic!("mismatch");
            }
        }
    }

    fn hex(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            out.push(HEX[(byte >> 4) as usize] as char);
            out.push(HEX[(byte & 0x0f) as usize] as char);
        }
        out
    }

    fn run_exchange<E, C>(
        env_addr: SocketAddr,
        client_addr: SocketAddr,
        room: [u8; 16],
        env_id: Identity,
        client_id: Identity,
        env_pins: E,
        client_pins: C,
        env_mode: OwnedMode,
        client_mode: OwnedMode,
        env_out: &[&[u8]],
        client_out: &[&[u8]],
    ) -> (Report<E>, Report<C>)
    where
        E: PinStore + Send + 'static,
        C: PinStore + Send + 'static,
    {
        let (env_rx, env_handle) = spawn_side(
            env_addr,
            room,
            Role::Environment,
            env_id,
            env_pins,
            env_mode,
            owned_bytes(env_out),
            client_out.len(),
        );
        let (client_rx, client_handle) = spawn_side(
            client_addr,
            room,
            Role::Client,
            client_id,
            client_pins,
            client_mode,
            owned_bytes(client_out),
            env_out.len(),
        );
        let env = take(env_rx, env_handle);
        let client = take(client_rx, client_handle);
        (env, client)
    }

    #[test]
    fn pair_over_relay_exchanges_and_pins() {
        let relay = start_relay();
        let addr = relay.local_addr();
        let room = room(1);
        let code = fresh_code();
        let (env, client) = run_exchange(
            addr,
            addr,
            room,
            Identity::new(),
            Identity::new(),
            MemoryPins::default(),
            MemoryPins::default(),
            OwnedMode::Pair(code.clone()),
            OwnedMode::Pair(code),
            &ENV_MSGS,
            &CLIENT_MSGS,
        );
        let env_got = match env.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        let client_got = match client.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        expect_messages(&env_got, &CLIENT_MSGS);
        expect_messages(&client_got, &ENV_MSGS);
        if env.pins.get(&room) != Some(client.identity.public()) {
            panic!("mismatch");
        }
        if client.pins.get(&room) != Some(env.identity.public()) {
            panic!("mismatch");
        }
        if env.debug != "RelayLink(role=Environment)" || client.debug != "RelayLink(role=Client)" {
            panic!("redaction");
        }
        let banned = [
            hex(env.identity.public().as_bytes()),
            hex(client.identity.public().as_bytes()),
        ];
        for secret in &banned {
            if env.debug.contains(secret) || client.debug.contains(secret) {
                panic!("redaction");
            }
        }
    }

    #[test]
    fn reconnect_with_pins_exchanges_without_a_code() {
        let relay = start_relay();
        let addr = relay.local_addr();
        let room = room(2);
        let code = fresh_code();
        let (env, client) = run_exchange(
            addr,
            addr,
            room,
            Identity::new(),
            Identity::new(),
            MemoryPins::default(),
            MemoryPins::default(),
            OwnedMode::Pair(code.clone()),
            OwnedMode::Pair(code),
            &ENV_MSGS,
            &CLIENT_MSGS,
        );
        if env.got.is_err() || client.got.is_err() {
            panic!("mismatch");
        }
        let (env, client) = run_exchange(
            addr,
            addr,
            room,
            env.identity,
            client.identity,
            env.pins,
            client.pins,
            OwnedMode::Reconnect,
            OwnedMode::Reconnect,
            &[b"env-again"],
            &[b"client-again"],
        );
        let env_got = match env.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        let client_got = match client.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        expect_messages(&env_got, &[b"client-again"]);
        expect_messages(&client_got, &[b"env-again"]);
    }

    struct ScratchDir(std::path::PathBuf);

    impl ScratchDir {
        fn new() -> Self {
            use std::sync::atomic::{AtomicU64, Ordering};
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let path =
                std::env::temp_dir().join(format!("hisyocode-file-pins-{}-{n}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    type Ledger = std::sync::Arc<std::sync::Mutex<crate::pairing::Pairing<OsIssuer>>>;

    fn claim_with(ledger: &Ledger, code: &PairingCode) -> Result<(), crate::pairing::RedeemError> {
        ledger
            .lock()
            .unwrap()
            .claim_for_relay(code, std::time::SystemTime::now())
    }

    fn pair_env_and_client(
        addr: SocketAddr,
        room: [u8; 16],
        env_dir: &std::path::Path,
        client_dir: &std::path::Path,
        code: PairingCode,
        ledger: Ledger,
    ) -> (Result<Vec<u8>, LinkError>, Result<Vec<u8>, LinkError>) {
        let env_dir = env_dir.to_path_buf();
        let client_dir = client_dir.to_path_buf();
        let env_code = code.clone();
        let env = thread::spawn(move || {
            let identity = Identity::load_or_create(&env_dir).unwrap();
            let mut pins = FilePins::new(&env_dir);
            let mut link = RelayLink::pair_environment(
                addr,
                &room,
                &link_token(),
                &identity,
                &mut pins,
                &env_code,
                |code| claim_with(&ledger, code),
            )?;
            link.send(b"env-hello")?;
            link.recv()
        });
        let client = thread::spawn(move || {
            let identity = Identity::load_or_create(&client_dir).unwrap();
            let mut pins = FilePins::new(&client_dir);
            let mut link = RelayLink::connect(
                addr,
                &room,
                &link_token(),
                Role::Client,
                &identity,
                &mut pins,
                PairMode::Pair(&code),
            )?;
            link.send(b"client-hello")?;
            link.recv()
        });
        (env.join().unwrap(), client.join().unwrap())
    }

    fn pair_env_only(
        addr: SocketAddr,
        room: [u8; 16],
        env_dir: &std::path::Path,
        code: &PairingCode,
        ledger: &Ledger,
    ) -> Result<RelayLink, LinkError> {
        let identity = Identity::load_or_create(env_dir).unwrap();
        let mut pins = FilePins::new(env_dir);
        RelayLink::pair_environment(
            addr,
            &room,
            &link_token(),
            &identity,
            &mut pins,
            code,
            |code| claim_with(ledger, code),
        )
    }

    #[test]
    fn relay_pair_spends_the_shared_code_and_repair_needs_a_new_one() {
        use crate::pairing::RedeemError;
        use std::time::{Duration, SystemTime};
        let relay = start_relay();
        let addr = relay.local_addr();
        let room = room(9);
        let env_dir = ScratchDir::new();
        let client_dir = ScratchDir::new();
        let ledger: Ledger = std::sync::Arc::new(std::sync::Mutex::new(
            crate::pairing::Pairing::new(OsIssuer, Duration::from_secs(60)),
        ));
        let issue = |ledger: &Ledger| {
            ledger
                .lock()
                .unwrap()
                .issue(SystemTime::now(), Duration::from_secs(60))
        };

        let first = issue(&ledger);
        let (env, client) = pair_env_and_client(
            addr,
            room,
            env_dir.path(),
            client_dir.path(),
            first.clone(),
            ledger.clone(),
        );
        assert_eq!(env.unwrap(), b"client-hello".to_vec());
        assert_eq!(client.unwrap(), b"env-hello".to_vec());
        // relay で使ったコードは /pair でも使えない。
        assert!(matches!(
            ledger.lock().unwrap().redeem(&first, SystemTime::now()),
            Err(RedeemError::AlreadyUsed)
        ));

        // 再ペアリング: 環境側の pin だけを消す。
        FilePins::new(env_dir.path()).revoke(&room).unwrap();
        assert!(FilePins::new(env_dir.path()).get(&room).is_none());
        assert!(FilePins::new(client_dir.path()).get(&room).is_some());

        // 同じコードは再利用できず、relay へ繋ぐ前に止まる。
        assert!(matches!(
            pair_env_only(addr, room, env_dir.path(), &first, &ledger),
            Err(LinkError::Code(RedeemError::AlreadyUsed))
        ));

        // /pair で先に使われたコードも relay では通らない。
        let via_http = issue(&ledger);
        assert!(ledger
            .lock()
            .unwrap()
            .redeem(&via_http, SystemTime::now())
            .is_ok());
        assert!(matches!(
            pair_env_only(addr, room, env_dir.path(), &via_http, &ledger),
            Err(LinkError::Code(RedeemError::AlreadyUsed))
        ));
        assert!(FilePins::new(env_dir.path()).get(&room).is_none());

        // 新しいコードなら組み直せる（クライアント側の古い pin は上書き）。
        let second = issue(&ledger);
        let (env, client) = pair_env_and_client(
            addr,
            room,
            env_dir.path(),
            client_dir.path(),
            second,
            ledger.clone(),
        );
        assert_eq!(env.unwrap(), b"client-hello".to_vec());
        assert_eq!(client.unwrap(), b"env-hello".to_vec());
        assert!(FilePins::new(env_dir.path()).get(&room).is_some());
    }

    #[test]
    fn file_pins_reconnect_after_restart_and_fail_after_revoke() {
        let relay = start_relay();
        let addr = relay.local_addr();
        let room = room(7);
        let code = fresh_code();
        let env_dir = ScratchDir::new();
        let client_dir = ScratchDir::new();
        let env_id = Identity::load_or_create(env_dir.path()).unwrap();
        let client_id = Identity::load_or_create(client_dir.path()).unwrap();
        let env_public = env_id.public();
        let client_public = client_id.public();
        let (env, client) = run_exchange(
            addr,
            addr,
            room,
            env_id,
            client_id,
            FilePins::new(env_dir.path()),
            FilePins::new(client_dir.path()),
            OwnedMode::Pair(code.clone()),
            OwnedMode::Pair(code),
            &[b"env-first"],
            &[b"client-first"],
        );
        let env_got = match env.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        let client_got = match client.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        expect_messages(&env_got, &[b"client-first"]);
        expect_messages(&client_got, &[b"env-first"]);

        let env_id = Identity::load_or_create(env_dir.path()).unwrap();
        let client_id = Identity::load_or_create(client_dir.path()).unwrap();
        if env_id.public() != env_public || client_id.public() != client_public {
            panic!("reloaded public key differs");
        }
        let (env, client) = run_exchange(
            addr,
            addr,
            room,
            env_id,
            client_id,
            FilePins::new(env_dir.path()),
            FilePins::new(client_dir.path()),
            OwnedMode::Reconnect,
            OwnedMode::Reconnect,
            &[b"env-again"],
            &[b"client-again"],
        );
        let env_got = match env.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        let client_got = match client.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        expect_messages(&env_got, &[b"client-again"]);
        expect_messages(&client_got, &[b"env-again"]);

        FilePins::new(env_dir.path()).revoke(&room).unwrap();
        FilePins::new(client_dir.path()).revoke(&room).unwrap();
        if FilePins::new(env_dir.path()).get(&room).is_some()
            || FilePins::new(client_dir.path()).get(&room).is_some()
        {
            panic!("mismatch");
        }
        let env_id = Identity::load_or_create(env_dir.path()).unwrap();
        let client_id = Identity::load_or_create(client_dir.path()).unwrap();
        let (env, client) = run_exchange(
            addr,
            addr,
            room,
            env_id,
            client_id,
            FilePins::new(env_dir.path()),
            FilePins::new(client_dir.path()),
            OwnedMode::Reconnect,
            OwnedMode::Reconnect,
            &[],
            &[],
        );
        match (env.got, client.got) {
            (Err(env_err), Err(client_err)) => {
                if env_err.as_str() != "pin mismatch" || client_err.as_str() != "pin mismatch" {
                    panic!("mismatch");
                }
            }
            _ => panic!("mismatch"),
        }
    }

    #[test]
    fn reconnect_rejects_a_different_identity() {
        let relay = start_relay();
        let addr = relay.local_addr();
        let room = room(3);
        let code = fresh_code();
        let (env, _client) = run_exchange(
            addr,
            addr,
            room,
            Identity::new(),
            Identity::new(),
            MemoryPins::default(),
            MemoryPins::default(),
            OwnedMode::Pair(code.clone()),
            OwnedMode::Pair(code),
            &ENV_MSGS,
            &CLIENT_MSGS,
        );
        if env.got.is_err() {
            panic!("mismatch");
        }
        let (env, client) = run_exchange(
            addr,
            addr,
            room,
            env.identity,
            Identity::new(),
            env.pins,
            MemoryPins::default(),
            OwnedMode::Reconnect,
            OwnedMode::Reconnect,
            &[],
            &[],
        );
        match (env.got, client.got) {
            (Err(env_err), Err(client_err)) => {
                if env_err.as_str() != "pin mismatch" || client_err.as_str() != "pin mismatch" {
                    panic!("mismatch");
                }
            }
            _ => panic!("mismatch"),
        }
    }

    #[test]
    fn wrong_pairing_code_fails_and_does_not_pin() {
        let relay = start_relay();
        let addr = relay.local_addr();
        let room = room(5);
        let (env, client) = run_exchange(
            addr,
            addr,
            room,
            Identity::new(),
            Identity::new(),
            MemoryPins::default(),
            MemoryPins::default(),
            OwnedMode::Pair(fresh_code()),
            OwnedMode::Pair(fresh_code()),
            &[b"should-not-arrive"],
            &[b"should-not-arrive"],
        );
        assert_failed_closed(&env, &client, &room);
    }

    #[test]
    fn substituted_hello_keys_fail_closed() {
        let relay = start_relay();
        let room = room(4);
        let proxy = Proxy::start(relay.local_addr(), Some(attacker_keys()));
        let code = fresh_code();
        let (env, client) = run_exchange(
            relay.local_addr(),
            proxy.addr(),
            room,
            Identity::new(),
            Identity::new(),
            MemoryPins::default(),
            MemoryPins::default(),
            OwnedMode::Pair(code.clone()),
            OwnedMode::Pair(code),
            &[b"should-not-arrive"],
            &[b"should-not-arrive"],
        );
        assert_failed_closed(&env, &client, &room);
    }

    fn assert_failed_closed<P: PinStore>(env: &Report<P>, client: &Report<P>, room: &[u8]) {
        match (&env.got, &client.got) {
            (Err(env_err), Err(client_err)) => {
                if env_err.as_str() != "tampered" && client_err.as_str() != "tampered" {
                    panic!("mismatch");
                }
            }
            _ => panic!("mismatch"),
        }
        if env.pins.get(room).is_some() || client.pins.get(room).is_some() {
            panic!("mismatch");
        }
    }

    fn attacker_keys() -> [u8; 64] {
        use x25519_dalek::ReusableSecret;
        let ephemeral = ReusableSecret::random();
        let ephemeral_public = crate::e2e::PublicKey::from(&ephemeral);
        let identity = Identity::new().public();
        let mut keys = [0u8; 64];
        keys[..32].copy_from_slice(ephemeral_public.as_bytes());
        keys[32..].copy_from_slice(identity.as_bytes());
        keys
    }

    #[test]
    fn tap_does_not_see_plaintext_marker() {
        let relay = start_relay();
        let room = room(6);
        let proxy = Proxy::start(relay.local_addr(), None);
        let code = fresh_code();
        let marker_env = b"HISYOCODE-PLAINTEXT-MARKER-7f3a9c";
        let marker_client = b"HISYOCODE-PLAINTEXT-MARKER-b1e04d";
        let (env, client) = run_exchange(
            relay.local_addr(),
            proxy.addr(),
            room,
            Identity::new(),
            Identity::new(),
            MemoryPins::default(),
            MemoryPins::default(),
            OwnedMode::Pair(code.clone()),
            OwnedMode::Pair(code),
            &[marker_env],
            &[marker_client],
        );
        let env_got = match env.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        let client_got = match client.got {
            Ok(got) => got,
            Err(_) => panic!("mismatch"),
        };
        expect_messages(&env_got, &[marker_client]);
        expect_messages(&client_got, &[marker_env]);
        let recorded = proxy.recorded();
        if recorded.windows(marker_env.len()).any(|window| window == marker_env) {
            panic!("mismatch");
        }
        if recorded
            .windows(marker_client.len())
            .any(|window| window == marker_client)
        {
            panic!("mismatch");
        }
    }

    struct Proxy {
        addr: SocketAddr,
        record: Arc<Mutex<Vec<u8>>>,
        stop: Arc<AtomicBool>,
        accept: Option<JoinHandle<()>>,
        conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
    }

    impl Proxy {
        fn start(relay_addr: SocketAddr, rewrite: Option<[u8; 64]>) -> Self {
            let listener = match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))) {
                Ok(listener) => listener,
                Err(_) => panic!("mismatch"),
            };
            let addr = match listener.local_addr() {
                Ok(addr) => addr,
                Err(_) => panic!("mismatch"),
            };
            let record = Arc::new(Mutex::new(Vec::new()));
            let stop = Arc::new(AtomicBool::new(false));
            let conns = Arc::new(Mutex::new(Vec::new()));
            let accept = thread::spawn({
                let record = Arc::clone(&record);
                let stop = Arc::clone(&stop);
                let conns = Arc::clone(&conns);
                move || accept_proxy(listener, relay_addr, rewrite, record, stop, conns)
            });
            Self {
                addr,
                record,
                stop,
                accept: Some(accept),
                conns,
            }
        }

        fn addr(&self) -> SocketAddr {
            self.addr
        }

        fn recorded(&self) -> Vec<u8> {
            match self.record.lock() {
                Ok(guard) => guard.clone(),
                Err(poison) => poison.into_inner().clone(),
            }
        }
    }

    impl Drop for Proxy {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = TcpStream::connect_timeout(&self.addr, Duration::from_millis(200));
            if let Some(handle) = self.accept.take() {
                let _ = handle.join();
            }
            let handles = match self.conns.lock() {
                Ok(mut guard) => guard.drain(..).collect::<Vec<_>>(),
                Err(poison) => poison.into_inner().drain(..).collect(),
            };
            for handle in handles {
                let _ = handle.join();
            }
        }
    }

    fn accept_proxy(
        listener: TcpListener,
        relay_addr: SocketAddr,
        rewrite: Option<[u8; 64]>,
        record: Arc<Mutex<Vec<u8>>>,
        stop: Arc<AtomicBool>,
        conns: Arc<Mutex<Vec<JoinHandle<()>>>>,
    ) {
        let _ = listener.set_nonblocking(true);
        while !stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((client, _)) => {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let record = Arc::clone(&record);
                    let stop = Arc::clone(&stop);
                    let handle = thread::spawn(move || {
                        proxy_conn(client, relay_addr, rewrite, record, stop);
                    });
                    match conns.lock() {
                        Ok(mut guard) => guard.push(handle),
                        Err(poison) => poison.into_inner().push(handle),
                    }
                }
                Err(err) if is_block(&err) => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
    }

    fn proxy_conn(
        mut client: TcpStream,
        relay_addr: SocketAddr,
        rewrite: Option<[u8; 64]>,
        record: Arc<Mutex<Vec<u8>>>,
        stop: Arc<AtomicBool>,
    ) {
        let mut relay = match TcpStream::connect_timeout(&relay_addr, IO_TIMEOUT) {
            Ok(stream) => stream,
            Err(_) => return,
        };
        if !prepare_proxy(&client) || !prepare_proxy(&relay) {
            return;
        }
        let client_header = match read_header(&client, &record) {
            Some(bytes) => bytes,
            None => return,
        };
        if relay.write_all(&client_header).is_err() {
            return;
        }
        let relay_header = match read_header(&relay, &record) {
            Some(bytes) => bytes,
            None => return,
        };
        if client.write_all(&relay_header).is_err() {
            return;
        }
        let client_read = match client.try_clone() {
            Ok(stream) => stream,
            Err(_) => return,
        };
        let relay_write = match relay.try_clone() {
            Ok(stream) => stream,
            Err(_) => return,
        };
        let record_up = Arc::clone(&record);
        let stop_up = Arc::clone(&stop);
        let upward = thread::spawn(move || {
            if let Some(keys) = rewrite {
                rewrite_pipe(client_read, relay_write, record_up, stop_up, keys);
            } else {
                raw_pipe(client_read, relay_write, record_up, stop_up);
            }
        });
        raw_pipe(relay, client, record, stop);
        let _ = upward.join();
    }

    fn prepare_proxy(stream: &TcpStream) -> bool {
        stream.set_read_timeout(Some(IO_TIMEOUT)).is_ok()
            && stream.set_write_timeout(Some(IO_TIMEOUT)).is_ok()
            && stream.set_nodelay(true).is_ok()
    }

    fn read_header(stream: &TcpStream, record: &Mutex<Vec<u8>>) -> Option<Vec<u8>> {
        let mut stream = match stream.try_clone() {
            Ok(stream) => stream,
            Err(_) => return None,
        };
        let mut buf = Vec::new();
        let mut byte = [0u8; 1];
        let deadline = Instant::now() + HANDSHAKE_LIMIT;
        while Instant::now() < deadline {
            match stream.read(&mut byte) {
                Ok(0) => return None,
                Ok(_) => {
                    buf.push(byte[0]);
                    if buf.ends_with(b"\r\n\r\n") {
                        push_record(record, &buf);
                        return Some(buf);
                    }
                    if buf.len() > 8192 {
                        return None;
                    }
                }
                Err(err) if is_block(&err) => {}
                Err(_) => return None,
            }
        }
        None
    }

    fn push_record(record: &Mutex<Vec<u8>>, bytes: &[u8]) {
        match record.lock() {
            Ok(mut guard) => guard.extend_from_slice(bytes),
            Err(poison) => poison.into_inner().extend_from_slice(bytes),
        }
    }

    fn raw_pipe(mut from: TcpStream, mut to: TcpStream, record: Arc<Mutex<Vec<u8>>>, stop: Arc<AtomicBool>) {
        let mut buf = [0u8; 8192];
        while !stop.load(Ordering::SeqCst) {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    push_record(&record, &buf[..n]);
                    if to.write_all(&buf[..n]).is_err() {
                        break;
                    }
                }
                Err(err) if is_block(&err) => {}
                Err(_) => break,
            }
        }
    }

    fn rewrite_pipe(
        mut from: TcpStream,
        mut to: TcpStream,
        record: Arc<Mutex<Vec<u8>>>,
        stop: Arc<AtomicBool>,
        keys: [u8; 64],
    ) {
        let mut incoming = Vec::new();
        let mut buf = [0u8; 8192];
        // Rewrite every hello: the first one may be dropped by the relay before the
        // peer joins, and a real attacker would substitute each resend too.
        while !stop.load(Ordering::SeqCst) {
            match from.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    incoming.extend_from_slice(&buf[..n]);
                    while let Some(mut frame) = take_frame(&mut incoming) {
                        rewrite_hello(&mut frame, &keys);
                        push_record(&record, &frame);
                        if to.write_all(&frame).is_err() {
                            return;
                        }
                    }
                }
                Err(err) if is_block(&err) => {}
                Err(_) => break,
            }
        }
    }

    fn take_frame(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
        if buf.len() < 2 {
            return None;
        }
        let len7 = (buf[1] & 0x7f) as usize;
        let masked = buf[1] & 0x80 != 0;
        let (payload_len, len_size) = match len7 {
            126 => {
                if buf.len() < 4 {
                    return None;
                }
                (u16::from_be_bytes([buf[2], buf[3]]) as usize, 2)
            }
            127 => {
                if buf.len() < 10 {
                    return None;
                }
                let mut raw = [0u8; 8];
                raw.copy_from_slice(&buf[2..10]);
                let n = u64::from_be_bytes(raw);
                if n > 1024 * 1024 {
                    return None;
                }
                (n as usize, 8)
            }
            n => (n, 0),
        };
        let header = 2 + len_size + if masked { 4 } else { 0 };
        let total = header + payload_len;
        if buf.len() < total {
            return None;
        }
        Some(buf.drain(..total).collect())
    }

    fn rewrite_hello(frame: &mut [u8], keys: &[u8; 64]) -> bool {
        if frame.len() < 6 {
            return false;
        }
        let opcode = frame[0] & 0x0f;
        let masked = frame[1] & 0x80 != 0;
        let len7 = (frame[1] & 0x7f) as usize;
        if opcode != 2 || !masked || len7 != 66 || frame.len() != 72 {
            return false;
        }
        let mask = [frame[2], frame[3], frame[4], frame[5]];
        let mut payload = [0u8; 66];
        for (index, byte) in payload.iter_mut().enumerate() {
            *byte = frame[6 + index] ^ mask[index % 4];
        }
        if payload[0] != 0x10 {
            return false;
        }
        payload[2..66].copy_from_slice(keys);
        for (index, byte) in payload.iter().enumerate() {
            frame[6 + index] = byte ^ mask[index % 4];
        }
        true
    }

    struct SharedBackend(Arc<Mutex<MemoryBackend>>);

    impl Backend for SharedBackend {
        fn sessions(&self) -> Vec<Session> {
            lock_backend(&self.0).sessions()
        }

        fn send(&mut self, req: SendReq) -> Result<String, String> {
            lock_backend(&self.0).send(req)
        }

        fn decide(&mut self, req: DecideReq) -> Result<String, String> {
            lock_backend(&self.0).decide(req)
        }
    }

    fn lock_backend(backend: &Mutex<MemoryBackend>) -> std::sync::MutexGuard<'_, MemoryBackend> {
        match backend.lock() {
            Ok(guard) => guard,
            Err(poison) => poison.into_inner(),
        }
    }

    fn rpc(id: &str, method: &str, body: serde_json::Value) -> RpcRequest {
        RpcRequest {
            id: id.to_string(),
            method: method.to_string(),
            body,
        }
    }

    fn pair_links(
        env_addr: SocketAddr,
        client_addr: SocketAddr,
        room: [u8; 16],
        code: PairingCode,
    ) -> (RelayLink, RelayLink) {
        let (env_tx, env_rx) = mpsc::channel();
        let env_code = code.clone();
        let env_h = thread::spawn(move || {
            let mut pins = MemoryPins::default();
            let id = Identity::new();
            let token = link_token();
            let link = RelayLink::connect(
                env_addr,
                &room,
                &token,
                Role::Environment,
                &id,
                &mut pins,
                PairMode::Pair(&env_code),
            );
            let _ = env_tx.send(link);
        });
        let (client_tx, client_rx) = mpsc::channel();
        let client_h = thread::spawn(move || {
            let mut pins = MemoryPins::default();
            let id = Identity::new();
            let token = link_token();
            let link = RelayLink::connect(
                client_addr,
                &room,
                &token,
                Role::Client,
                &id,
                &mut pins,
                PairMode::Pair(&code),
            );
            let _ = client_tx.send(link);
        });
        let env = match env_rx.recv_timeout(JOIN_LIMIT) {
            Ok(Ok(link)) => link,
            _ => panic!("mismatch"),
        };
        let client = match client_rx.recv_timeout(JOIN_LIMIT) {
            Ok(Ok(link)) => link,
            _ => panic!("mismatch"),
        };
        let _ = env_h.join();
        let _ = client_h.join();
        (env, client)
    }

    fn serve_shared(
        env_link: RelayLink,
        backend: MemoryBackend,
    ) -> (
        Arc<Mutex<MemoryBackend>>,
        Arc<AtomicBool>,
        JoinHandle<Result<(), LinkError>>,
    ) {
        let shared = Arc::new(Mutex::new(backend));
        let stop = Arc::new(AtomicBool::new(false));
        let shared_serve = Arc::clone(&shared);
        let stop_serve = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            serve_relay(env_link, SharedBackend(shared_serve), &stop_serve)
        });
        (shared, stop, handle)
    }

    fn stop_serve(
        stop: &AtomicBool,
        handle: JoinHandle<Result<(), LinkError>>,
        client: Option<RelayClient>,
    ) {
        stop.store(true, Ordering::SeqCst);
        drop(client);
        match handle.join() {
            Ok(_) => {}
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

    fn must_call(client: &mut RelayClient, request: RpcRequest) -> RpcResponse {
        match client.call(request) {
            Ok(response) => response,
            Err(_) => panic!("mismatch"),
        }
    }

    #[test]
    fn relay_sessions_list_returns_memory_sessions() {
        let relay = start_relay();
        let room = room(10);
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
        backend.insert_session(fixture_session("s2", "Beta", AgentKind::Claude));
        let (env_link, client_link) =
            pair_links(relay.local_addr(), relay.local_addr(), room, fresh_code());
        let (shared, stop, handle) = serve_shared(env_link, backend);
        let mut client = RelayClient::new(client_link);
        let listed = must_call(
            &mut client,
            rpc("list-1", "sessions.list", serde_json::Value::Null),
        );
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
        stop_serve(&stop, handle, Some(client));
        let _ = shared;
    }

    #[test]
    fn relay_send_records_on_memory_backend() {
        let relay = start_relay();
        let room = room(11);
        let mut backend = MemoryBackend::new();
        backend.set_send_result(Ok("from-memory".to_string()));
        let (env_link, client_link) =
            pair_links(relay.local_addr(), relay.local_addr(), room, fresh_code());
        let (shared, stop, handle) = serve_shared(env_link, backend);
        let mut client = RelayClient::new(client_link);
        let req = SendReq {
            runtime: "codex".to_string(),
            session_id: "s1".to_string(),
            cwd: "/work".to_string(),
            text: "hello-over-relay".to_string(),
            mode: "queue".to_string(),
            client_id: "c1".to_string(),
        };
        let body = match serde_json::to_value(&req) {
            Ok(body) => body,
            Err(_) => panic!("mismatch"),
        };
        let sent = must_call(&mut client, rpc("send-1", "send", body));
        assert_eq!(sent.id, "send-1");
        assert_eq!(sent.error, None);
        assert_eq!(
            sent.body,
            Some(serde_json::Value::String("from-memory".to_string()))
        );
        {
            let recorded = lock_backend(&shared);
            let sends = recorded.recorded_sends();
            assert_eq!(sends.len(), 1);
            assert_eq!(sends[0].runtime, "codex");
            assert_eq!(sends[0].session_id, "s1");
            assert_eq!(sends[0].cwd, "/work");
            assert_eq!(sends[0].text, "hello-over-relay");
            assert_eq!(sends[0].mode, "queue");
            assert_eq!(sends[0].client_id, "c1");
        }
        stop_serve(&stop, handle, Some(client));
    }

    #[test]
    fn relay_decide_records_on_memory_backend() {
        let relay = start_relay();
        let room = room(12);
        let mut backend = MemoryBackend::new();
        backend.set_decide_result(Ok("from-decide".to_string()));
        let (env_link, client_link) =
            pair_links(relay.local_addr(), relay.local_addr(), room, fresh_code());
        let (shared, stop, handle) = serve_shared(env_link, backend);
        let mut client = RelayClient::new(client_link);
        let req = DecideReq {
            runtime: "claude".to_string(),
            session_id: "s2".to_string(),
            cwd: "/work".to_string(),
            action: "deny".to_string(),
            call_id: "call-9".to_string(),
        };
        let body = match serde_json::to_value(&req) {
            Ok(body) => body,
            Err(_) => panic!("mismatch"),
        };
        let decided = must_call(&mut client, rpc("decide-1", "permit.decide", body));
        assert_eq!(decided.id, "decide-1");
        assert_eq!(decided.error, None);
        assert_eq!(
            decided.body,
            Some(serde_json::Value::String("from-decide".to_string()))
        );
        {
            let recorded = lock_backend(&shared);
            let decides = recorded.recorded_decides();
            assert_eq!(decides.len(), 1);
            assert_eq!(decides[0].runtime, "claude");
            assert_eq!(decides[0].session_id, "s2");
            assert_eq!(decides[0].cwd, "/work");
            assert_eq!(decides[0].action, "deny");
            assert_eq!(decides[0].call_id, "call-9");
        }
        stop_serve(&stop, handle, Some(client));
    }

    #[test]
    fn relay_malformed_plaintext_returns_fixed_error_and_keeps_serving() {
        let relay = start_relay();
        let room = room(13);
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
        let (env_link, mut client_link) =
            pair_links(relay.local_addr(), relay.local_addr(), room, fresh_code());
        let (shared, stop, handle) = serve_shared(env_link, backend);
        let garbage = b"{{{{not-a-request";
        if client_link.send(garbage).is_err() {
            panic!("mismatch");
        }
        let reply = match client_link.recv() {
            Ok(reply) => reply,
            Err(_) => panic!("mismatch"),
        };
        let response: RpcResponse = match serde_json::from_slice(&reply) {
            Ok(response) => response,
            Err(_) => panic!("mismatch"),
        };
        assert_eq!(response.id, "");
        assert_eq!(response.body, None);
        assert_eq!(response.error.as_deref(), Some("invalid request"));
        if reply.windows(garbage.len()).any(|window| window == garbage) {
            panic!("mismatch");
        }
        let mut client = RelayClient::new(client_link);
        let listed = must_call(
            &mut client,
            rpc("list-after", "sessions.list", serde_json::Value::Null),
        );
        assert_eq!(listed.id, "list-after");
        assert_eq!(listed.error, None);
        let sessions = sessions_of(&listed);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].id, SessionId("s1".to_string()));
        assert!(lock_backend(&shared).recorded_sends().is_empty());
        stop_serve(&stop, handle, Some(client));
    }

    #[test]
    fn relay_tap_does_not_see_send_text_or_session_title() {
        let relay = start_relay();
        let room = room(14);
        let proxy = Proxy::start(relay.local_addr(), None);
        let title = "TAP-TITLE-MARKER-c3f91a";
        let marker = "TAP-SEND-MARKER-e8b204";
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", title, AgentKind::Codex));
        let (env_link, client_link) =
            pair_links(relay.local_addr(), proxy.addr(), room, fresh_code());
        let (shared, stop, handle) = serve_shared(env_link, backend);
        let mut client = RelayClient::new(client_link);
        let listed = must_call(
            &mut client,
            rpc("list-1", "sessions.list", serde_json::Value::Null),
        );
        let sessions = sessions_of(&listed);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].title.as_deref(), Some(title));
        let req = SendReq {
            runtime: "codex".to_string(),
            session_id: "s1".to_string(),
            cwd: "/work".to_string(),
            text: marker.to_string(),
            mode: "queue".to_string(),
            client_id: "c1".to_string(),
        };
        let body = match serde_json::to_value(&req) {
            Ok(body) => body,
            Err(_) => panic!("mismatch"),
        };
        let sent = must_call(&mut client, rpc("send-1", "send", body));
        assert_eq!(sent.error, None);
        {
            let recorded = lock_backend(&shared);
            assert_eq!(recorded.recorded_sends().len(), 1);
            assert_eq!(recorded.recorded_sends()[0].text, marker);
        }
        let wired = proxy.recorded();
        if wired.windows(title.len()).any(|window| window == title.as_bytes()) {
            panic!("mismatch");
        }
        if wired
            .windows(marker.len())
            .any(|window| window == marker.as_bytes())
        {
            panic!("mismatch");
        }
        stop_serve(&stop, handle, Some(client));
    }

    #[test]
    fn wrong_pairing_code_does_not_reach_backend() {
        let relay = start_relay();
        let addr = relay.local_addr();
        let room = room(15);
        let mut backend = MemoryBackend::new();
        backend.insert_session(fixture_session("s1", "Alpha", AgentKind::Codex));
        let shared = Arc::new(Mutex::new(backend));
        let stop = Arc::new(AtomicBool::new(false));
        let env_code = fresh_code();
        let client_code = fresh_code();
        if env_code.as_bytes() == client_code.as_bytes() {
            panic!("mismatch");
        }
        let env_shared = Arc::clone(&shared);
        let env_stop = Arc::clone(&stop);
        let (env_tx, env_rx) = mpsc::channel();
        let env_h = thread::spawn(move || {
            let mut pins = MemoryPins::default();
            let id = Identity::new();
            let token = link_token();
            match RelayLink::connect(
                addr,
                &room,
                &token,
                Role::Environment,
                &id,
                &mut pins,
                PairMode::Pair(&env_code),
            ) {
                Ok(link) => {
                    let served = serve_relay(link, SharedBackend(env_shared), &env_stop);
                    let _ = env_tx.send(served.map(|_| ()));
                }
                Err(err) => {
                    let _ = env_tx.send(Err(err));
                }
            }
        });
        let (client_tx, client_rx) = mpsc::channel();
        let client_h = thread::spawn(move || {
            let mut pins = MemoryPins::default();
            let id = Identity::new();
            let token = link_token();
            match RelayLink::connect(
                addr,
                &room,
                &token,
                Role::Client,
                &id,
                &mut pins,
                PairMode::Pair(&client_code),
            ) {
                Ok(link) => {
                    let mut client = RelayClient::new(link);
                    let body = serde_json::json!({
                        "runtime": "codex",
                        "sessionId": "s1",
                        "cwd": "/work",
                        "text": "should-not-arrive",
                        "mode": "queue",
                        "clientId": "c1"
                    });
                    let _ = client_tx.send(client.call(rpc("send-bad", "send", body)).map(|_| ()));
                }
                Err(err) => {
                    let _ = client_tx.send(Err(err));
                }
            }
        });
        let client_got = match client_rx.recv_timeout(JOIN_LIMIT) {
            Ok(got) => got,
            Err(_) => panic!("timeout"),
        };
        match client_got {
            Err(_) => {}
            Ok(_) => panic!("mismatch"),
        }
        stop.store(true, Ordering::SeqCst);
        let _ = env_rx.recv_timeout(JOIN_LIMIT);
        let _ = env_h.join();
        let _ = client_h.join();
        let recorded = lock_backend(&shared);
        assert!(recorded.recorded_sends().is_empty());
        assert!(recorded.recorded_decides().is_empty());
    }

    #[test]
    fn relay_token_debug_hides_bytes() {
        let secret = b"fixed-link-token";
        let token = RelayToken::from_bytes(secret);
        let rendered = format!("{token:?}");
        if rendered != format!("RelayToken(len={})", secret.len()) || !hides(&rendered, secret) {
            panic!("mismatch");
        }
        let generated = RelayToken::generate();
        let again = RelayToken::generate();
        if generated.bytes.len() != 64 || again.bytes.len() != 64 {
            panic!("mismatch");
        }
        if generated
            .bytes
            .iter()
            .any(|byte| !matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
            || generated.bytes == again.bytes
        {
            panic!("mismatch");
        }
        let generated_debug = format!("{generated:?}");
        if generated_debug != "RelayToken(len=64)" || !hides(&generated_debug, &generated.bytes) {
            panic!("mismatch");
        }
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
