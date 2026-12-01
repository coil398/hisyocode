use super::Config;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::{
    client::IntoClientRequest, http::header::SEC_WEBSOCKET_PROTOCOL, Message, WebSocket,
};

const PROTOCOL: &str = "hermes-gateway-v1";
const WAIT: Duration = Duration::from_millis(100);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(super) enum Error {
    Connection(&'static str),
    Rpc(i64),
}

impl Error {
    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Connection(label) => label,
            Self::Rpc(-32601) => "この Hermes では使えません",
            Self::Rpc(_) => "Hermes が操作を受け付けませんでした",
        }
    }
}

const SSH_ERROR: Error = Error::Connection("SSH でつながりません");
const OLD_HERMES: Error = Error::Connection("Hermes が古いか、SSH 先で見つかりません");
const GATEWAY_ERROR: Error =
    Error::Connection("Hermes のゲートウェイが止まっているか応答しません");
const DISCONNECTED: Error = Error::Connection("Hermes との接続が切れました");

struct Process(Child);

impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn ssh() -> std::process::Command {
    let mut cmd = crate::sys::cmd("ssh");
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=5",
        "-o",
        "ControlMaster=no",
        "-o",
        "ControlPath=none",
        "-o",
        "ForkAfterAuthentication=no",
        "-o",
        "StrictHostKeyChecking=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=2",
    ])
    .stderr(Stdio::null());
    cmd
}

fn remote_command(args: &str) -> String {
    // A non-interactive SSH shell often omits the installer's directories from PATH.
    format!(
        "if command -v hermes >/dev/null 2>&1; then exec hermes {args}; fi; \
         for h in \"$HOME/.local/bin/hermes\" \"$HOME/.hermes/hermes-agent/.hermes/bin/hermes\"; do \
         if test -x \"$h\"; then exec \"$h\" {args}; fi; done; exit 127"
    )
}

struct RemoteCommand {
    process: Process,
    lines: Receiver<String>,
}

impl RemoteCommand {
    fn start(config: &Config, args: &str) -> Result<Self, Error> {
        let mut process = Process(
            ssh()
                .args([
                    "-o",
                    "ClearAllForwardings=yes",
                    "--",
                    &config.host,
                    &remote_command(args),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .map_err(|_| SSH_ERROR)?,
        );
        let stdout = process.0.stdout.take().ok_or(SSH_ERROR)?;
        let (sender, lines) = mpsc::sync_channel(8);
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Ok(Self { process, lines })
    }

    fn line(&mut self, stop: &AtomicBool, timeout: Error) -> Result<String, Error> {
        let until = Instant::now() + CONNECT_TIMEOUT;
        loop {
            if stop.load(Ordering::Relaxed) {
                return Err(DISCONNECTED);
            }
            match self.lines.recv_timeout(WAIT) {
                Ok(line) => return Ok(line),
                Err(RecvTimeoutError::Timeout) if Instant::now() < until => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if let Ok(Some(status)) = self.process.0.try_wait() {
                        return Err(if status.code() == Some(255) {
                            SSH_ERROR
                        } else {
                            timeout
                        });
                    }
                    if Instant::now() >= until {
                        return Err(timeout);
                    }
                    thread::sleep(WAIT);
                }
                Err(RecvTimeoutError::Timeout) => return Err(timeout),
            }
        }
    }

    fn json(&mut self, stop: &AtomicBool, error: Error) -> Result<Value, Error> {
        serde_json::from_str(&self.line(stop, error)?).map_err(|_| GATEWAY_ERROR)
    }
}

fn parse_probe(probe: &Value) -> Result<(), Error> {
    if probe["protocol"] == 1
        && probe["purposes"]
            .as_array()
            .is_some_and(|purposes| purposes.iter().any(|purpose| purpose == "interactive"))
    {
        Ok(())
    } else {
        Err(OLD_HERMES)
    }
}

fn parse_endpoint(hello: &Value) -> Result<u16, Error> {
    if hello["type"] == "error" {
        return Err(match hello["error"]["code"].as_str() {
            Some("incompatible") => OLD_HERMES,
            Some("starting" | "draining") => {
                Error::Connection("Hermes のゲートウェイが切り替え中")
            }
            Some("inaccessible" | "conflict") => {
                Error::Connection("Hermes のゲートウェイに接続できません")
            }
            _ => GATEWAY_ERROR,
        });
    }
    let port = hello["endpoint"]["api_origin"]
        .as_str()
        .and_then(|origin| origin.strip_prefix("http://127.0.0.1:"))
        .and_then(|port| port.parse::<u16>().ok())
        .filter(|port| *port != 0);
    if hello["type"] == "hello" && hello["protocol"] == 1 {
        return port.ok_or(GATEWAY_ERROR);
    }
    Err(GATEWAY_ERROR)
}

fn parse_ticket(reply: &Value) -> Result<&str, Error> {
    if reply["id"] == 1 && reply["ok"] == true {
        if let Some(ticket) = reply["ticket"].as_str().filter(|s| {
            !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        }) {
            return Ok(ticket);
        }
    }
    Err(GATEWAY_ERROR)
}

pub(super) struct Connection {
    pub(super) rpc: Rpc,
    pub(super) version: String,
    _forward: Process,
    _issuer: RemoteCommand,
}

impl Connection {
    pub(super) fn open(config: &Config, stop: &AtomicBool) -> Result<Self, Error> {
        config.validate().map_err(Error::Connection)?;
        let mut probe = RemoteCommand::start(config, "gateway tickets --probe --json")?;
        let probe = probe.line(stop, OLD_HERMES)?;
        parse_probe(&serde_json::from_str(&probe).map_err(|_| OLD_HERMES)?)?;
        let mut version = RemoteCommand::start(config, "--version")?;
        let version = version.line(stop, OLD_HERMES)?;
        let version = version
            .split_whitespace()
            .find(|word| {
                word.starts_with('v') && word.as_bytes().get(1).is_some_and(u8::is_ascii_digit)
            })
            .unwrap_or("バージョン不明")
            .to_owned();

        let mut issuer = RemoteCommand::start(config, "gateway tickets --serve --json")?;
        let gateway_port = parse_endpoint(&issuer.json(stop, GATEWAY_ERROR)?)?;
        let local_port = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .and_then(|listener| listener.local_addr())
            .map_err(|_| SSH_ERROR)?
            .port();
        let target = format!("127.0.0.1:{local_port}:127.0.0.1:{gateway_port}");
        let mut forward = Process(
            ssh()
                .args([
                    "-N",
                    "-o",
                    "ExitOnForwardFailure=yes",
                    "-L",
                    &target,
                    "--",
                    &config.host,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .map_err(|_| SSH_ERROR)?,
        );
        let until = Instant::now() + CONNECT_TIMEOUT;
        let stream = loop {
            if stop.load(Ordering::Relaxed) {
                return Err(DISCONNECTED);
            }
            if forward.0.try_wait().map_err(|_| SSH_ERROR)?.is_some() {
                return Err(SSH_ERROR);
            }
            if let Ok(stream) = TcpStream::connect((Ipv4Addr::LOCALHOST, local_port)) {
                break stream;
            }
            if Instant::now() >= until {
                return Err(SSH_ERROR);
            }
            thread::sleep(WAIT);
        };
        issuer
            .process
            .0
            .stdin
            .as_mut()
            .ok_or(GATEWAY_ERROR)?
            .write_all(b"{\"id\":1,\"purpose\":\"interactive\"}\n")
            .map_err(|_| GATEWAY_ERROR)?;
        let reply = issuer.json(stop, GATEWAY_ERROR)?;
        let rpc = Rpc::connect(
            stream,
            local_port,
            parse_ticket(&reply)?,
            config.profile.clone(),
        )?;
        Ok(Self {
            rpc,
            version,
            _forward: forward,
            _issuer: issuer,
        })
    }
}

pub(super) enum Frame {
    Event(Value),
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Reply {
        id: u64,
        result: Result<Value, i64>,
        message: Option<String>,
    },
}

pub(super) struct Rpc {
    socket: WebSocket<TcpStream>,
    id: u64,
    profile: String,
}

impl Rpc {
    pub(super) fn connect(
        stream: TcpStream,
        port: u16,
        ticket: &str,
        profile: String,
    ) -> Result<Self, Error> {
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .map_err(|_| GATEWAY_ERROR)?;
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .map_err(|_| GATEWAY_ERROR)?;
        let mut request = format!("ws://127.0.0.1:{port}/api/ws")
            .into_client_request()
            .map_err(|_| GATEWAY_ERROR)?;
        request.headers_mut().insert(
            SEC_WEBSOCKET_PROTOCOL,
            format!("{PROTOCOL}, hermes-gateway-ticket.{ticket}")
                .parse()
                .map_err(|_| GATEWAY_ERROR)?,
        );
        let (socket, response) = tungstenite::client(request, stream).map_err(|_| GATEWAY_ERROR)?;
        if response
            .headers()
            .get(SEC_WEBSOCKET_PROTOCOL)
            .and_then(|header| header.to_str().ok())
            != Some(PROTOCOL)
        {
            return Err(GATEWAY_ERROR);
        }
        socket
            .get_ref()
            .set_read_timeout(Some(WAIT))
            .map_err(|_| GATEWAY_ERROR)?;
        Ok(Self {
            socket,
            id: 0,
            profile,
        })
    }

    pub(super) fn profile_name(&self) -> &str {
        &self.profile
    }

    pub(super) fn send(&mut self, method: &str, mut params: Value) -> Result<u64, Error> {
        self.id += 1;
        if !self.profile.is_empty() && method != "gateway.ping" && method != "client.capabilities" {
            params["profile"] = json!(self.profile);
        }
        self.write(json!({"jsonrpc":"2.0","id":self.id,"method":method,"params":params}))?;
        Ok(self.id)
    }

    pub(super) fn response(&mut self, id: &Value, result: Option<Value>) -> Result<(), Error> {
        let frame = match result {
            Some(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
            None => {
                json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"Unsupported request"}})
            }
        };
        self.write(frame)
    }

    fn write(&mut self, wire: Value) -> Result<(), Error> {
        self.socket
            .send(Message::Text(wire.to_string().into()))
            .map_err(|_| DISCONNECTED)
    }

    pub(super) fn read(&mut self) -> Result<Option<Frame>, Error> {
        let raw = match self.socket.read() {
            Ok(Message::Text(raw)) => raw,
            Ok(Message::Close(_)) => return Err(DISCONNECTED),
            Ok(Message::Ping(_)) => {
                self.socket.flush().map_err(|_| DISCONNECTED)?;
                return Ok(None);
            }
            Ok(_) => return Ok(None),
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                ) =>
            {
                return Ok(None)
            }
            Err(_) => return Err(DISCONNECTED),
        };
        let mut frame: Value = serde_json::from_str(&raw).map_err(|_| GATEWAY_ERROR)?;
        if frame["jsonrpc"] != "2.0" {
            return Err(GATEWAY_ERROR);
        }
        if let Some(method) = frame["method"].as_str() {
            if !frame["id"].is_null() {
                return Ok(Some(Frame::Request {
                    id: frame["id"].clone(),
                    method: method.to_owned(),
                    params: frame["params"].take(),
                }));
            }
            return Ok((method == "event").then(|| Frame::Event(frame["params"].take())));
        }
        Ok(frame["id"].as_u64().map(|id| Frame::Reply {
            id,
            message: frame["error"]["message"].as_str().map(str::to_owned),
            result: if frame.get("result").is_some() {
                Ok(frame["result"].take())
            } else {
                Err(frame["error"]["code"].as_i64().unwrap_or(-32603))
            },
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ticket_contract_requires_interactive_loopback_and_matching_reply() {
        assert!(parse_probe(&json!({"protocol":1,"purposes":["interactive"]})).is_ok());
        assert!(parse_probe(&json!({"protocol":1,"purposes":["native-http"]})).is_err());
        assert_eq!(
            parse_endpoint(&json!({"type":"hello","protocol":1,
            "endpoint":{"api_origin":"http://127.0.0.1:38191"}}))
            .ok(),
            Some(38191)
        );
        assert!(parse_endpoint(&json!({"type":"hello","protocol":1,
            "endpoint":{"api_origin":"http://example.org:38191"}}))
        .is_err());
        assert_eq!(
            parse_ticket(&json!({"id":1,"ok":true,"ticket":"fake_ticket-123"})).ok(),
            Some("fake_ticket-123")
        );
        assert!(parse_ticket(&json!({"id":2,"ok":true,"ticket":"fake"})).is_err());
        assert!(parse_ticket(&json!({"id":1,"ok":true,"ticket":"fake, injected"})).is_err());
    }
}
