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

mod auth;
mod guest;
mod link;
mod phone;
mod supervisor;

use phone::{http_exchange, http_pair};
use supervisor::supervisor_http;

// Saving a device syncs to disk, which can take longer than the server's own limit on a busy Windows runner.
const IO_TIMEOUT: Duration = Duration::from_secs(20);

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

#[test]
fn shutdown_releases_listener_when_wake_address_is_unreachable() {
    let timeout = Duration::from_secs(3);
    let (mut server, _) = started();
    let addr = server.local_addr();

    // The peer's EOF confirms that the server accepted the connection. Close the
    // client write side first so the probe doesn't leave the server port in TIME_WAIT.
    let mut probe = TcpStream::connect_timeout(&addr, timeout).expect("connect to listener");
    probe
        .set_read_timeout(Some(timeout))
        .expect("set probe timeout");
    probe
        .shutdown(std::net::Shutdown::Write)
        .expect("send probe EOF");
    assert_eq!(probe.read(&mut [0]).expect("read server EOF"), 0);
    drop(probe);

    // Simulate losing the wake address while the actual listener stays bound.
    let unreachable = SocketAddr::new(addr.ip(), 0);
    assert!(TcpStream::connect_timeout(&unreachable, timeout).is_err());
    server.listeners[0].0 = unreachable;

    let (done, stopped) = mpsc::channel();
    let shutdown = thread::spawn(move || {
        server.shutdown();
        drop(server);
        done.send(()).expect("report shutdown completion");
    });
    let stopped_on_time = match stopped.recv_timeout(timeout) {
        Ok(()) => true,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            // Release the old blocking accept before failing the test.
            let wake = TcpStream::connect_timeout(&addr, timeout);
            stopped.recv_timeout(timeout).unwrap_or_else(|err| {
                panic!("shutdown stayed blocked after waking {addr} ({wake:?}): {err}")
            });
            false
        }
        Err(err) => panic!("shutdown thread exited without reporting completion: {err}"),
    };
    shutdown.join().expect("shutdown thread panicked");
    assert!(
        stopped_on_time,
        "shutdown did not finish within {timeout:?} without a connection to {addr}"
    );
    TcpListener::bind(addr).expect("listener port should be available after shutdown");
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
