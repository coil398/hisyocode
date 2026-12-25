use super::*;
use crate::backend::MemoryBackend;
use crate::pairing::{PairingCode, Ticket};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::mpsc;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::header::{HeaderValue, AUTHORIZATION};
use tungstenite::{Message, WebSocket};

const CODE: &str = "code-plain-aaa";
const TICKET: &str = "ticket-plain-bbb";
const IO_TIMEOUT: Duration = Duration::from_secs(2);

struct TestIssuer {
    code: Option<String>,
    ticket: Option<String>,
}

impl TestIssuer {
    fn scripted() -> Self {
        Self {
            code: Some(CODE.to_string()),
            ticket: Some(TICKET.to_string()),
        }
    }
}

impl Issuer for TestIssuer {
    fn code(&mut self) -> PairingCode {
        PairingCode::from_text(self.code.take().unwrap_or_else(|| panic!("mismatch")))
    }

    fn ticket(&mut self) -> Ticket {
        Ticket::from_text(self.ticket.take().unwrap_or_else(|| panic!("mismatch")))
    }
}

struct RefuseIssuer;

impl Issuer for RefuseIssuer {
    fn code(&mut self) -> PairingCode {
        panic!("mismatch");
    }

    fn ticket(&mut self) -> Ticket {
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
            "hisyocode-server-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        match fs::create_dir(&path) {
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
        let _ = fs::remove_dir_all(&self.path);
    }
}

static NEXT_TOKEN: AtomicU64 = AtomicU64::new(0);

struct CwdFile {
    name: String,
}

impl Drop for CwdFile {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.name);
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

fn shell<'a>(bind: Option<&'a str>, pairing: Option<&'a str>) -> Env<'a> {
    Env {
        bind,
        pairing_file: pairing,
        relay: None,
        relay_room: None,
        relay_token_file: None,
        relay_token: None,
        e2e_base: None,
    }
}

fn room_hex(byte: u8) -> String {
    format!("{byte:02x}").repeat(16)
}

fn same(got: &[u8], want: &[u8]) {
    if got != want {
        panic!("mismatch");
    }
}

impl Launch {
    fn token_bytes(&self) -> Option<&[u8]> {
        self.relay.as_ref().map(|join| join.token.as_bytes())
    }
}

#[test]
fn parse_prefers_cli_then_env_then_file() {
    let dir = TempDir::new();
    let config = dir.arg("server.conf");
    if fs::write(
        &config,
        "# comment\n\nbind 127.0.0.1:9\npairing-file from-file\n",
    )
    .is_err()
    {
        panic!("mismatch");
    }
    let cli = match parse(
        ["--bind", "127.0.0.1:2", "--pairing-file", "from-cli", "--config", &config],
        &shell(Some("127.0.0.1:3"), Some("from-env")),
    ) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    assert_eq!(cli.addr, SocketAddr::from((Ipv4Addr::LOCALHOST, 2)));
    assert_eq!(cli.pairing_file, PathBuf::from("from-cli"));

    let env = match parse(
        ["--config", &config],
        &shell(Some("127.0.0.1:3"), Some("from-env")),
    ) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    assert_eq!(env.addr, SocketAddr::from((Ipv4Addr::LOCALHOST, 3)));
    assert_eq!(env.pairing_file, PathBuf::from("from-env"));

    let file = match parse(["--config", &config], &shell(None, None)) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    assert_eq!(file.addr, SocketAddr::from((Ipv4Addr::LOCALHOST, 9)));
    assert_eq!(file.pairing_file, PathBuf::from("from-file"));

    let default_bind = match parse(["--pairing-file", "only-file"], &shell(None, None)) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    assert_eq!(
        default_bind.addr,
        SocketAddr::from((Ipv4Addr::LOCALHOST, 17475))
    );
    assert_eq!(default_bind.pairing_file, PathBuf::from("only-file"));

    match parse(std::iter::empty::<&str>(), &shell(None, None)) {
        Err(err) => assert_eq!(err, MISSING_PAIRING_FILE),
        Ok(_) => panic!("mismatch"),
    }
    match parse(["--bind", "127.0.0.1:0"], &shell(None, Some(""))) {
        Err(err) => assert_eq!(err, MISSING_PAIRING_FILE),
        Ok(_) => panic!("mismatch"),
    }
    assert!(default_bind.relay.is_none());
}

#[test]
fn relay_override_order_hides_the_token() {
    let dir = TempDir::new();
    let config = dir.arg("server.conf");
    let env_token = dir.arg("env.token");
    let cli_token = dir.arg("cli.token");
    let file_token_name = format!(
        "hisyocode-m59-file-token-{}-{}",
        std::process::id(),
        NEXT_TOKEN.fetch_add(1, Ordering::Relaxed)
    );
    let secret = "z9-relay-secret-z9";
    if fs::write(&file_token_name, b"file-token-value\n").is_err()
        || fs::write(&env_token, b"env-token-value").is_err()
        || fs::write(&cli_token, format!("{secret}\n")).is_err()
    {
        panic!("mismatch");
    }
    let _file_token = CwdFile { name: file_token_name.clone() };
    let file_room = room_hex(0x11);
    let env_room = room_hex(0x22);
    let cli_room = room_hex(0x33);
    let file_base = "file-base";
    let env_base = dir.arg("env-base");
    let cli_base = dir.arg("cli-base");
    let body = format!(
        "bind 127.0.0.1:9\npairing-file from-file\nrelay 127.0.0.1:9\nrelay-room {file_room}\nrelay-token-file {file_token_name}\ne2e-base {file_base}\n"
    );
    if fs::write(&config, body).is_err() {
        panic!("mismatch");
    }

    let cli_env = Env {
        bind: Some("127.0.0.1:3"),
        pairing_file: Some("from-env"),
        relay: Some("127.0.0.1:3"),
        relay_room: Some(&env_room),
        relay_token_file: Some(&env_token),
        relay_token: Some("raw-token-should-lose"),
        e2e_base: Some(&env_base),
    };
    let cli = match parse(
        [
            "--bind",
            "127.0.0.1:2",
            "--pairing-file",
            "from-cli",
            "--config",
            &config,
            "--relay",
            "127.0.0.1:2",
            "--relay-room",
            &cli_room,
            "--relay-token-file",
            &cli_token,
            "--e2e-base",
            &cli_base,
        ],
        &cli_env,
    ) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    assert_eq!(cli.addr, SocketAddr::from((Ipv4Addr::LOCALHOST, 2)));
    assert_eq!(cli.relay.as_ref().map(|join| join.addr), Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 2))));
    same(cli.relay.as_ref().map(|join| join.room.as_slice()).unwrap_or(&[]), &room_of(0x33));
    same(cli.token_bytes().unwrap_or(&[]), secret.as_bytes());
    assert_eq!(cli.e2e_base, PathBuf::from(&cli_base));
    absent(format!("{cli:?}").as_bytes(), secret);
    let token_debug = match cli.relay.as_ref() {
        Some(join) => format!("{:?}", join.token),
        None => panic!("mismatch"),
    };
    assert!(token_debug.starts_with("RelayToken(len="));
    absent(token_debug.as_bytes(), secret);

    let env_only = Env {
        bind: None,
        pairing_file: Some("from-env"),
        relay: Some("127.0.0.1:3"),
        relay_room: Some(&env_room),
        relay_token_file: Some(&env_token),
        relay_token: Some("raw-token-should-lose\n"),
        e2e_base: Some(&env_base),
    };
    let env = match parse(["--config", &config], &env_only) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    assert_eq!(env.relay.as_ref().map(|join| join.addr), Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 3))));
    same(env.relay.as_ref().map(|join| join.room.as_slice()).unwrap_or(&[]), &room_of(0x22));
    same(env.token_bytes().unwrap_or(&[]), b"env-token-value");
    assert_eq!(env.e2e_base, PathBuf::from(&env_base));

    let file = match parse(["--config", &config, "--pairing-file", "from-cli"], &shell(None, None)) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    assert_eq!(file.relay.as_ref().map(|join| join.addr), Some(SocketAddr::from((Ipv4Addr::LOCALHOST, 9))));
    same(file.relay.as_ref().map(|join| join.room.as_slice()).unwrap_or(&[]), &room_of(0x11));
    same(file.token_bytes().unwrap_or(&[]), b"file-token-value");
    assert_eq!(file.e2e_base, PathBuf::from(&file_base));

    let raw = Env {
        bind: None,
        pairing_file: None,
        relay: Some("127.0.0.1:4"),
        relay_room: Some(&file_room),
        relay_token_file: None,
        relay_token: Some("raw-token-value\n"),
        e2e_base: None,
    };
    let raw_launch = match parse(["--pairing-file", "only-file"], &raw) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    same(raw_launch.token_bytes().unwrap_or(&[]), b"raw-token-value");
    absent(format!("{raw_launch:?}").as_bytes(), "raw-token-value");

    let leaked = Env {
        bind: None,
        pairing_file: None,
        relay: None,
        relay_room: None,
        relay_token_file: None,
        relay_token: Some(secret),
        e2e_base: None,
    };
    match parse(
        ["--pairing-file", "only-file", "--relay", "127.0.0.1:4", "--relay-token-file", &cli_token],
        &leaked,
    ) {
        Err(err) => {
            assert_eq!(err, MISSING_RELAY_ROOM);
            absent(err.as_bytes(), secret);
        }
        Ok(_) => panic!("mismatch"),
    }
    match parse(
        ["--pairing-file", "only-file", "--relay", "127.0.0.1:4", "--relay-room", &file_room],
        &shell(None, None),
    ) {
        Err(err) => assert_eq!(err, MISSING_RELAY_TOKEN),
        Ok(_) => panic!("mismatch"),
    }
    match parse(
        ["--pairing-file", "only-file", "--relay", "127.0.0.1:4", "--relay-room", &file_room, "--relay-token", secret],
        &shell(None, None),
    ) {
        Err(err) => {
            assert_eq!(err, INVALID_CONFIG);
            absent(err.as_bytes(), secret);
        }
        Ok(_) => panic!("mismatch"),
    }
    match parse(
        ["--pairing-file", "only-file", "--relay", "localhost:4", "--relay-room", &file_room],
        &Env {
            bind: None,
            pairing_file: None,
            relay: None,
            relay_room: None,
            relay_token_file: None,
            relay_token: Some(secret),
            e2e_base: None,
        },
    ) {
        Err(err) => {
            assert_eq!(err, INVALID_CONFIG);
            absent(err.as_bytes(), secret);
        }
        Ok(_) => panic!("mismatch"),
    }
    let upper = "A".repeat(32);
    match parse(
        ["--pairing-file", "only-file", "--relay", "127.0.0.1:4", "--relay-room", &upper],
        &Env {
            bind: None,
            pairing_file: None,
            relay: None,
            relay_room: None,
            relay_token_file: None,
            relay_token: Some(secret),
            e2e_base: None,
        },
    ) {
        Err(err) => {
            assert_eq!(err, INVALID_CONFIG);
            absent(err.as_bytes(), secret);
        }
        Ok(_) => panic!("mismatch"),
    }
}

fn room_of(byte: u8) -> [u8; 16] {
    [byte; 16]
}

#[test]
fn run_redeems_pairing_file_and_rejects_reuse() {
    let dir = TempDir::new();
    let pairing = dir.arg("pair");
    let launch = match parse(
        ["--bind", "127.0.0.1:0", "--pairing-file", &pairing],
        &shell(None, None),
    ) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let mut out = Vec::new();
    let mut seen = None;
    let result = run(
        launch,
        TestIssuer::scripted(),
        MemoryBackend::new,
        &stop,
        &mut out,
        |server| {
            let addr = server.local_addr();
            if !addr.ip().is_loopback() || addr.port() == 0 {
                panic!("mismatch");
            }
            seen = Some(addr);
            let bytes = match fs::read(&pairing) {
                Ok(bytes) => bytes,
                Err(_) => panic!("mismatch"),
            };
            if bytes != CODE.as_bytes() {
                panic!("mismatch");
            }
            let code = PairingCode::from_text(match std::str::from_utf8(&bytes) {
                Ok(text) => text,
                Err(_) => panic!("mismatch"),
            });
            let ticket = match server.redeem(&code) {
                Ok(ticket) => ticket,
                Err(_) => panic!("mismatch"),
            };
            if ticket.as_wire().as_bytes() != TICKET.as_bytes() {
                panic!("mismatch");
            }
            let mut socket = match dial(addr.port(), "/", Some(bearer(&ticket))) {
                Ok(socket) => socket,
                Err(_) => panic!("mismatch"),
            };
            send_text(
                &mut socket,
                r#"{"id":"list-1","method":"sessions.list","body":null}"#,
            );
            let listed = read_response(&mut socket);
            if listed.id != "list-1" || listed.error.is_some() {
                panic!("mismatch");
            }
            drop(socket);
            expect_reject(dial(addr.port(), "/", Some(bearer(&ticket))), 401, "unauthorized");
            expect_reject(
                dial(addr.port(), "/?k=x", Some(bearer(&ticket))),
                400,
                "bad request",
            );
            let rendered = out_of(&listed);
            absent(&rendered, CODE);
            absent(&rendered, TICKET);
            flag.store(true, Ordering::SeqCst);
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
    absent(&out, CODE);
    absent(&out, TICKET);
}

fn out_of(response: &crate::RpcResponse) -> Vec<u8> {
    match serde_json::to_vec(response) {
        Ok(bytes) => bytes,
        Err(_) => panic!("mismatch"),
    }
}

#[test]
fn missing_pairing_file_and_refused_bind() {
    match parse(std::iter::empty::<&str>(), &shell(None, None)) {
        Err(err) => assert_eq!(err, "missing pairing file"),
        Ok(_) => panic!("mismatch"),
    }
    let dir = TempDir::new();
    for bind in ["0.0.0.0:9", "8.8.8.8:9"] {
        let pairing = dir.arg("pair");
        let launch = match parse(
            ["--bind", bind, "--pairing-file", &pairing],
            &shell(None, None),
        ) {
            Ok(launch) => launch,
            Err(_) => panic!("mismatch"),
        };
        let stop = AtomicBool::new(true);
        let mut out = Vec::new();
        let called = AtomicBool::new(false);
        let err = match run(
            launch,
            RefuseIssuer,
            MemoryBackend::new,
            &stop,
            &mut out,
            |_| called.store(true, Ordering::SeqCst),
        ) {
            Err(err) => err,
            Ok(()) => panic!("mismatch"),
        };
        assert_eq!(err, "refused address");
        if called.load(Ordering::SeqCst) || !out.is_empty() || Path::new(&pairing).exists() {
            panic!("mismatch");
        }
    }
}

#[test]
fn stop_flag_releases_the_port() {
    let dir = TempDir::new();
    let pairing = dir.arg("pair");
    let launch = match parse(
        ["--bind", "127.0.0.1:0", "--pairing-file", &pairing],
        &shell(None, None),
    ) {
        Ok(launch) => launch,
        Err(_) => panic!("mismatch"),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let (tx, rx) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let addr = match rx.recv() {
            Ok(addr) => addr,
            Err(_) => panic!("mismatch"),
        };
        flag.store(true, Ordering::SeqCst);
        addr
    });
    let mut out = Vec::new();
    let result = run(
        launch,
        TestIssuer::scripted(),
        MemoryBackend::new,
        &stop,
        &mut out,
        |server| {
            if tx.send(server.local_addr()).is_err() {
                panic!("mismatch");
            }
        },
    );
    if result.is_err() {
        panic!("mismatch");
    }
    let addr = match waiter.join() {
        Ok(addr) => addr,
        Err(_) => panic!("mismatch"),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = match fs::metadata(&pairing) {
            Ok(meta) => meta.permissions().mode() & 0o777,
            Err(_) => panic!("mismatch"),
        };
        assert_eq!(mode, 0o600);
    }
    if !Path::new(&pairing).is_file() {
        panic!("mismatch");
    }
    let bytes = match fs::read(&pairing) {
        Ok(bytes) => bytes,
        Err(_) => panic!("mismatch"),
    };
    if bytes != CODE.as_bytes() {
        panic!("mismatch");
    }
    absent(&out, CODE);
    absent(&out, TICKET);
    match TcpListener::bind(addr) {
        Ok(listener) => drop(listener),
        Err(_) => panic!("mismatch"),
    }
    match TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
        Ok(_) => panic!("mismatch"),
        Err(_) => {}
    }
}

fn bearer(ticket: &Ticket) -> HeaderValue {
    let mut text = String::from("Bearer ");
    text.push_str(ticket.as_wire());
    let mut value = match HeaderValue::from_str(&text) {
        Ok(value) => value,
        Err(_) => panic!("mismatch"),
    };
    value.set_sensitive(true);
    value
}

fn dial(
    port: u16,
    path: &str,
    bearer: Option<HeaderValue>,
) -> Result<WebSocket<TcpStream>, tungstenite::Error> {
    let url = format!("ws://127.0.0.1:{port}{path}");
    let mut request = match url.into_client_request() {
        Ok(request) => request,
        Err(_) => panic!("mismatch"),
    };
    if let Some(bearer) = bearer {
        request.headers_mut().insert(AUTHORIZATION, bearer);
    }
    let stream = match TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        IO_TIMEOUT,
    ) {
        Ok(stream) => stream,
        Err(_) => panic!("mismatch"),
    };
    if stream.set_read_timeout(Some(IO_TIMEOUT)).is_err()
        || stream.set_write_timeout(Some(IO_TIMEOUT)).is_err()
    {
        panic!("mismatch");
    }
    match tungstenite::client::client(request, stream) {
        Ok((socket, _)) => Ok(socket),
        Err(tungstenite::HandshakeError::Failure(err)) => Err(err),
        Err(tungstenite::HandshakeError::Interrupted(_)) => panic!("mismatch"),
    }
}

fn expect_reject(
    result: Result<WebSocket<TcpStream>, tungstenite::Error>,
    status: u16,
    body: &str,
) {
    let response = match result {
        Err(tungstenite::Error::Http(response)) => response,
        _ => panic!("mismatch"),
    };
    if response.status().as_u16() != status {
        panic!("mismatch");
    }
    let got = match response.body() {
        Some(got) => got.as_slice(),
        None => panic!("mismatch"),
    };
    if got != body.as_bytes() {
        panic!("mismatch");
    }
}

fn send_text(socket: &mut WebSocket<TcpStream>, text: &str) {
    if socket.send(Message::text(text)).is_err() {
        panic!("mismatch");
    }
}

fn read_response(socket: &mut WebSocket<TcpStream>) -> crate::RpcResponse {
    match socket.read() {
        Ok(Message::Text(text)) => match serde_json::from_str(text.as_str()) {
            Ok(response) => response,
            Err(_) => panic!("mismatch"),
        },
        _ => panic!("mismatch"),
    }
}
