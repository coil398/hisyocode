//! Relay participation. The server joins as the environment only when configured.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use hisyocode_relay::{Relay, RelayConfig, RelayToken as AdmitToken, TokenAdmission};
use hisyocode_server::backend::MemoryBackend;
use hisyocode_server::e2e::{FilePins, Identity, PairMode, PinStore, Role};
use hisyocode_server::launch::{self, Env};
use hisyocode_server::link::{RelayClient, RelayLink, RelayToken};
use hisyocode_server::pairing::OsIssuer;
use hisyocode_server::RpcRequest;

const TOKEN: &str = "z9-relay-secret-z9";
const ROOM: &str = "0123456789abcdef0123456789abcdef";
const LIMIT: Duration = Duration::from_secs(15);

#[test]
fn relay_disabled_does_not_join_and_still_listens() {
    let relay = match start_relay() {
        Ok(relay) => relay,
        Err(()) => panic!("mismatch"),
    };
    let dir = TempDir::new();
    let pairing = dir.arg("pair");
    let launch = match launch::parse(
        ["--bind", "127.0.0.1:0", "--pairing-file", &pairing],
        &blank(),
    ) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    absent(format!("{launch:?}").as_bytes(), TOKEN);
    let stop = AtomicBool::new(false);
    let mut out = Vec::new();
    let mut seen = None;
    let result = launch::run(
        launch,
        OsIssuer,
        MemoryBackend::new,
        &stop,
        &mut out,
        |server| {
            let addr = server.local_addr();
            if !addr.ip().is_loopback() || addr.port() == 0 {
                panic!("mismatch");
            }
            match TcpStream::connect_timeout(&addr, Duration::from_secs(2)) {
                Ok(stream) => drop(stream),
                Err(_) => panic!("mismatch"),
            }
            let room = match launch::room_id(ROOM) {
                Ok(room) => room,
                Err(_) => panic!("mismatch"),
            };
            let token = RelayToken::from_bytes(TOKEN);
            let client_base = dir.path.join("client-e2e");
            if std::fs::create_dir_all(&client_base).is_err() {
                panic!("mismatch");
            }
            match connect_client(relay.local_addr(), &room, &token, &client_base, None) {
                Ok(_) => panic!("mismatch"),
                Err(()) => {}
            }
            seen = Some(addr);
            stop.store(true, Ordering::SeqCst);
        },
    );
    if result.is_err() {
        panic!("mismatch");
    }
    let addr = match seen {
        Some(addr) => addr,
        None => panic!("mismatch"),
    };
    let line = format!("listening {addr}\n");
    if out != line.as_bytes() {
        panic!("mismatch");
    }
    absent(&out, TOKEN);
    match TcpListener::bind(addr) {
        Ok(listener) => drop(listener),
        Err(_) => panic!("mismatch"),
    }
}

#[test]
fn server_joins_and_lists_sessions() {
    let relay = match start_relay() {
        Ok(relay) => relay,
        Err(()) => panic!("mismatch"),
    };
    let dir = TempDir::new();
    let server_base = dir.path.join("server-e2e");
    let client_base = dir.path.join("client-e2e");
    if std::fs::create_dir_all(&server_base).is_err() || std::fs::create_dir_all(&client_base).is_err()
    {
        panic!("mismatch");
    }
    let pairing = dir.arg("pair");
    let token_file = dir.arg("token");
    if std::fs::write(&token_file, format!("{TOKEN}\n")).is_err() {
        panic!("mismatch");
    }
    let launch = match configured(&relay, &pairing, &token_file, &server_base) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    absent(format!("{launch:?}").as_bytes(), TOKEN);
    let stop = AtomicBool::new(false);
    let mut out = Vec::new();
    let result = launch::run(
        launch,
        OsIssuer,
        MemoryBackend::new,
        &stop,
        &mut out,
        |server| {
            if !server.local_addr().ip().is_loopback() {
                panic!("mismatch");
            }
            let code = match std::fs::read(&pairing) {
                Ok(bytes) => match std::str::from_utf8(&bytes) {
                    Ok(text) => match hisyocode_server::pairing::PairingCode::parse(text) {
                        Some(code) => code,
                        None => panic!("mismatch"),
                    },
                    Err(_) => panic!("mismatch"),
                },
                Err(_) => panic!("mismatch"),
            };
            let room = match launch::room_id(ROOM) {
                Ok(room) => room,
                Err(_) => panic!("mismatch"),
            };
            let token = RelayToken::from_bytes(TOKEN);
            let response = match call_list(relay.local_addr(), &room, &token, &client_base, Some(&code))
            {
                Ok(response) => response,
                Err(()) => panic!("mismatch"),
            };
            if response.id != "list-1" || response.error.is_some() {
                panic!("mismatch");
            }
            match response.body.as_ref().and_then(|body| body.as_array()) {
                Some(rows) if rows.is_empty() => {}
                _ => panic!("mismatch"),
            }
            absent(code_debug(&code).as_bytes(), TOKEN);
            stop.store(true, Ordering::SeqCst);
        },
    );
    if result.is_err() {
        panic!("mismatch");
    }
    absent(&out, TOKEN);
    absent(&out, ROOM);
}

#[test]
fn server_rejoins_after_a_session_and_after_idling() {
    let relay = match start_relay() {
        Ok(relay) => relay,
        Err(()) => panic!("mismatch"),
    };
    let dir = TempDir::new();
    let server_base = dir.path.join("server-e2e");
    let client_base = dir.path.join("client-e2e");
    if std::fs::create_dir_all(&server_base).is_err() || std::fs::create_dir_all(&client_base).is_err()
    {
        panic!("mismatch");
    }
    let pairing = dir.arg("pair");
    let token_file = dir.arg("token");
    if std::fs::write(&token_file, format!("{TOKEN}\n")).is_err() {
        panic!("mismatch");
    }
    let launch = match configured(&relay, &pairing, &token_file, &server_base) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    let stop = AtomicBool::new(false);
    let mut out = Vec::new();
    let result = launch::run(
        launch,
        OsIssuer,
        MemoryBackend::new,
        &stop,
        &mut out,
        |_server| {
            let code = match std::fs::read(&pairing) {
                Ok(bytes) => match std::str::from_utf8(&bytes) {
                    Ok(text) => match hisyocode_server::pairing::PairingCode::parse(text) {
                        Some(code) => code,
                        None => panic!("mismatch"),
                    },
                    Err(_) => panic!("mismatch"),
                },
                Err(_) => panic!("mismatch"),
            };
            let room = match launch::room_id(ROOM) {
                Ok(room) => room,
                Err(_) => panic!("mismatch"),
            };
            let token = RelayToken::from_bytes(TOKEN);
            let addr = relay.local_addr();
            match call_list(addr, &room, &token, &client_base, Some(&code)) {
                Ok(response) if response.error.is_none() => {}
                _ => panic!("mismatch"),
            }
            // Longer than one idle hello wait, so the server has rejoined at least once.
            for pause in [0u64, 7] {
                std::thread::sleep(std::time::Duration::from_secs(pause));
                match call_list(addr, &room, &token, &client_base, None) {
                    Ok(response) if response.error.is_none() => {}
                    _ => panic!("mismatch after {pause}"),
                }
            }
            stop.store(true, Ordering::SeqCst);
        },
    );
    if result.is_err() {
        panic!("mismatch");
    }
    absent(&out, TOKEN);
}

#[test]
fn reconnect_uses_pins_and_wrong_token_is_rejected() {
    let relay = match start_relay() {
        Ok(relay) => relay,
        Err(()) => panic!("mismatch"),
    };
    let dir = TempDir::new();
    let server_base = dir.path.join("server-e2e");
    let client_base = dir.path.join("client-e2e");
    if std::fs::create_dir_all(&server_base).is_err() || std::fs::create_dir_all(&client_base).is_err()
    {
        panic!("mismatch");
    }
    let pairing = dir.arg("pair");
    let token_file = dir.arg("token");
    if std::fs::write(&token_file, TOKEN.as_bytes()).is_err() {
        panic!("mismatch");
    }
    pair_once(&relay, &pairing, &token_file, &server_base, &client_base);

    let launch = match configured(&relay, &pairing, &token_file, &server_base) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    let stop = AtomicBool::new(false);
    let mut out = Vec::new();
    let result = launch::run(
        launch,
        OsIssuer,
        MemoryBackend::new,
        &stop,
        &mut out,
        |_server| {
            let room = match launch::room_id(ROOM) {
                Ok(room) => room,
                Err(_) => panic!("mismatch"),
            };
            let token = RelayToken::from_bytes(TOKEN);
            let response = match call_list(relay.local_addr(), &room, &token, &client_base, None) {
                Ok(response) => response,
                Err(()) => panic!("mismatch"),
            };
            if response.error.is_some() {
                panic!("mismatch");
            }
            match response.body.as_ref().and_then(|body| body.as_array()) {
                Some(rows) if rows.is_empty() => {}
                _ => panic!("mismatch"),
            }
            match http_status(relay.local_addr(), ROOM, "wrong-relay-token") {
                Ok(401) => {}
                _ => panic!("mismatch"),
            }
            stop.store(true, Ordering::SeqCst);
        },
    );
    if result.is_err() {
        panic!("mismatch");
    }
    absent(&out, TOKEN);
    absent(&out, "wrong-relay-token");
}

#[test]
fn missing_room_or_token_is_a_fixed_label() {
    let dir = TempDir::new();
    let pairing = dir.arg("pair");
    let token_file = dir.arg("token");
    let secret = TOKEN;
    if std::fs::write(&token_file, format!("{secret}\n")).is_err() {
        panic!("mismatch");
    }
    let room = ROOM;
    match launch::parse(
        [
            "--pairing-file",
            &pairing,
            "--relay",
            "127.0.0.1:9",
            "--relay-token-file",
            &token_file,
        ],
        &blank(),
    ) {
        Err(err) => {
            assert_eq!(err, "missing relay room");
            absent(err.as_bytes(), secret);
        }
        Ok(_) => panic!("mismatch"),
    }
    match launch::parse(
        [
            "--pairing-file",
            &pairing,
            "--relay",
            "127.0.0.1:9",
            "--relay-room",
            room,
        ],
        &blank(),
    ) {
        Err(err) => {
            assert_eq!(err, "missing relay token");
            absent(err.as_bytes(), secret);
        }
        Ok(_) => panic!("mismatch"),
    }
    let launch = match launch::parse(
        [
            "--pairing-file",
            &pairing,
            "--relay",
            "127.0.0.1:9",
            "--relay-room",
            room,
            "--relay-token-file",
            &token_file,
            "--e2e-base",
            &dir.arg("e2e"),
        ],
        &blank(),
    ) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    absent(format!("{launch:?}").as_bytes(), secret);
    absent(format!("{launch:?}").as_bytes(), room);
}

fn pair_once(
    relay: &Relay,
    pairing: &str,
    token_file: &str,
    server_base: &std::path::Path,
    client_base: &std::path::Path,
) {
    let launch = match configured(relay, pairing, token_file, server_base) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    let stop = AtomicBool::new(false);
    let mut out = Vec::new();
    let result = launch::run(
        launch,
        OsIssuer,
        MemoryBackend::new,
        &stop,
        &mut out,
        |_server| {
            let code = match std::fs::read(pairing) {
                Ok(bytes) => match std::str::from_utf8(&bytes) {
                    Ok(text) => match hisyocode_server::pairing::PairingCode::parse(text) {
                        Some(code) => code,
                        None => panic!("mismatch"),
                    },
                    Err(_) => panic!("mismatch"),
                },
                Err(_) => panic!("mismatch"),
            };
            let room = match launch::room_id(ROOM) {
                Ok(room) => room,
                Err(_) => panic!("mismatch"),
            };
            let token = RelayToken::from_bytes(TOKEN);
            match call_list(relay.local_addr(), &room, &token, client_base, Some(&code)) {
                Ok(response) if response.error.is_none() => {}
                _ => panic!("mismatch"),
            }
            stop.store(true, Ordering::SeqCst);
        },
    );
    if result.is_err() {
        panic!("mismatch");
    }
    absent(&out, TOKEN);
}

fn configured(
    relay: &Relay,
    pairing: &str,
    token_file: &str,
    server_base: &std::path::Path,
) -> Result<hisyocode_server::launch::Launch, &'static str> {
    let addr = relay.local_addr().to_string();
    let base = match server_base.to_str() {
        Some(base) => base.to_string(),
        None => return Err("invalid config"),
    };
    launch::parse(
        [
            "--bind",
            "127.0.0.1:0",
            "--pairing-file",
            pairing,
            "--relay",
            &addr,
            "--relay-room",
            ROOM,
            "--relay-token-file",
            token_file,
            "--e2e-base",
            &base,
        ],
        &blank(),
    )
}

fn call_list(
    relay: SocketAddr,
    room: &[u8; 16],
    token: &RelayToken,
    base: &std::path::Path,
    code: Option<&hisyocode_server::pairing::PairingCode>,
) -> Result<hisyocode_server::RpcResponse, ()> {
    let deadline = Instant::now() + LIMIT;
    while Instant::now() < deadline {
        if let Ok(link) = connect_client(relay, room, token, base, code) {
            let mut client = RelayClient::new(link);
            if let Ok(response) = client.call(RpcRequest {
                id: "list-1".to_string(),
                method: "sessions.list".to_string(),
                body: Default::default(),
            }) {
                return Ok(response);
            }
        }
        thread::sleep(Duration::from_millis(50));
    }
    Err(())
}

fn connect_client(
    relay: SocketAddr,
    room: &[u8; 16],
    token: &RelayToken,
    base: &std::path::Path,
    code: Option<&hisyocode_server::pairing::PairingCode>,
) -> Result<RelayLink, ()> {
    let identity = match Identity::load_or_create(base) {
        Ok(identity) => identity,
        Err(_) => return Err(()),
    };
    let mut pins = FilePins::new(base);
    let linked = if let Some(code) = code {
        if pins.get(room).is_some() {
            RelayLink::connect(
                relay,
                room,
                token,
                Role::Client,
                &identity,
                &mut pins,
                PairMode::Reconnect,
            )
        } else {
            RelayLink::connect(
                relay,
                room,
                token,
                Role::Client,
                &identity,
                &mut pins,
                PairMode::Pair(code),
            )
        }
    } else {
        RelayLink::connect(
            relay,
            room,
            token,
            Role::Client,
            &identity,
            &mut pins,
            PairMode::Reconnect,
        )
    };
    linked.map_err(|_| ())
}

fn start_relay() -> Result<Relay, ()> {
    let token = AdmitToken::from_bytes(TOKEN);
    let admission = TokenAdmission::from_tokens(std::slice::from_ref(&token));
    Relay::bind(
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        RelayConfig::default(),
        admission,
    )
    .map_err(|_| ())
}

fn http_status(addr: SocketAddr, room_hex: &str, token: &str) -> Result<u16, ()> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2)).map_err(|_| ())?;
    if stream.set_read_timeout(Some(Duration::from_secs(2))).is_err()
        || stream.set_write_timeout(Some(Duration::from_secs(2))).is_err()
    {
        return Err(());
    }
    let req = format!(
        "GET /room/{room_hex} HTTP/1.1\r\nHost: {addr}\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nx-hisyocode-role: client\r\nx-hisyocode-relay-token: {token}\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).map_err(|_| ())?;
    let mut buf = [0u8; 128];
    let n = stream.read(&mut buf).map_err(|_| ())?;
    let text = std::str::from_utf8(&buf[..n]).map_err(|_| ())?;
    let line = text.lines().next().ok_or(())?;
    let code = line.split_whitespace().nth(1).ok_or(())?;
    code.parse().map_err(|_| ())
}

fn code_debug(code: &hisyocode_server::pairing::PairingCode) -> String {
    format!("{code:?}")
}

fn blank<'a>() -> Env<'a> {
    Env {
        bind: None,
        pairing_file: None,
        relay: None,
        relay_room: None,
        relay_token_file: None,
        relay_token: None,
        e2e_base: None,
    }
}

fn absent(haystack: &[u8], secret: &str) {
    if secret.is_empty()
        || haystack
            .windows(secret.len())
            .any(|window| window == secret.as_bytes())
    {
        panic!("mismatch");
    }
}

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "hisyocode-relay-e2e-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match std::fs::create_dir(&path) {
            Ok(()) => Self { path },
            Err(_) => panic!("mismatch"),
        }
    }

    fn arg(&self, name: &str) -> String {
        match self.path.join(name).to_str() {
            Some(text) => text.to_string(),
            None => panic!("mismatch"),
        }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}
