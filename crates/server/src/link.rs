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
}

impl LinkError {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Transport => "transport",
            Self::E2e(err) => err.as_str(),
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
mod tests;
