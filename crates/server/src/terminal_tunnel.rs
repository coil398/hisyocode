//! PTY traffic on the paired-PC WebSocket.

use std::io::{self, Read, Write};
use std::time::{Duration, Instant};

use hisyocode_core::agent::location::{HostOs, Location};
use hisyocode_core::terminal::{spawn_shell, ShellIo};
use serde::{Deserialize, Serialize};
use tungstenite::client::IntoClientRequest;
use tungstenite::protocol::frame::coding::CloseCode;
use tungstenite::protocol::CloseFrame;
use tungstenite::{Message, WebSocket};

use crate::rpc::agent_rpc::RemoteDirectory;
use crate::port_tunnel::read_timeout;

pub(crate) const PATH: &str = "/project-terminal";
const PING_INTERVAL: Duration = Duration::from_secs(5);
const PEER_TIMEOUT: Duration = Duration::from_secs(15);
const OUTPUT_BATCH: usize = 64 * 1024;
const DISCONNECTED: &str = "接続が切れました";
const ENDED: &str = "端末を終了しました";

#[derive(Serialize, Deserialize)]
struct Size {
    cols: u16,
    rows: u16,
}

pub struct RemoteShell<S> {
    socket: WebSocket<S>,
    last_message: Instant,
}

impl<S: Read + Write> RemoteShell<S> {
    pub fn connect(
        stream: S,
        authority: &str,
        token: &str,
        project: &RemoteDirectory,
        signed: bool,
    ) -> Result<(Self, String), String> {
        let mut request = format!("ws://{authority}{PATH}")
            .into_client_request()
            .map_err(|_| "接続先を確認")?;
        let authorization = crate::link_identity::upgrade_authorization(&request, token, signed)?;
        request.headers_mut().insert("authorization", authorization);
        let (mut socket, _) =
            tungstenite::client(request, stream).map_err(|_| "接続先の端末を開けません")?;
        let start = serde_json::to_string(project).map_err(|_| "フォルダのパスを確認")?;
        socket
            .send(Message::text(start))
            .map_err(|_| DISCONNECTED)?;
        let Message::Text(reply) = socket.read().map_err(|_| DISCONNECTED)? else {
            return Err("接続先の端末を開けません".into());
        };
        let title: Result<String, String> =
            serde_json::from_str(&reply).map_err(|_| "端末の応答を読めません")?;
        Ok((
            Self {
                socket,
                last_message: Instant::now(),
            },
            title?,
        ))
    }

    pub fn stream(&self) -> &S {
        self.socket.get_ref()
    }
}

impl<S: Read + Write> ShellIo for RemoteShell<S> {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        self.socket
            .send(Message::binary(bytes.to_vec()))
            .map_err(|_| DISCONNECTED.into())
    }

    fn read(&mut self) -> Result<Vec<u8>, String> {
        let message = match self.socket.read() {
            Ok(message) => {
                self.last_message = Instant::now();
                message
            }
            Err(tungstenite::Error::Io(error))
                if read_timeout(&error) && self.last_message.elapsed() < PEER_TIMEOUT =>
            {
                return Ok(Vec::new())
            }
            Err(_) => return Err(DISCONNECTED.into()),
        };
        match message {
            Message::Binary(bytes) => Ok(bytes.to_vec()),
            Message::Ping(_) => {
                self.socket.flush().map_err(|_| DISCONNECTED)?;
                Ok(Vec::new())
            }
            Message::Close(frame) => {
                let _ = self.socket.flush();
                Err(
                    if frame.is_some_and(|frame| frame.code == CloseCode::Normal) {
                        ENDED
                    } else {
                        DISCONNECTED
                    }
                    .into(),
                )
            }
            _ => Ok(Vec::new()),
        }
    }

    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        let size =
            serde_json::to_string(&Size { cols, rows }).map_err(|error| error.to_string())?;
        self.socket
            .send(Message::text(size))
            .map_err(|_| DISCONNECTED.into())
    }

    fn close(&mut self) -> Result<(), String> {
        match self.socket.close(None) {
            Ok(())
            | Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                Ok(())
            }
            Err(_) => Err(DISCONNECTED.into()),
        }
    }
}

pub(crate) fn serve<S: Read + Write>(
    mut socket: WebSocket<S>,
    prepare: impl FnOnce(&S) -> io::Result<()>,
    running: impl Fn() -> bool,
    authorized: impl Fn() -> bool,
) -> Result<(), String> {
    let socket_error = |error: tungstenite::Error| error.to_string();
    let Message::Text(start) = socket.read().map_err(socket_error)? else {
        return Err("端末の起動要求を読めません".into());
    };
    let launch = || {
        let remote: RemoteDirectory =
            serde_json::from_str(&start).map_err(|_| "フォルダのパスを確認")?;
        let project = remote.resolve()?;
        let choice = project.shell()?;
        let env = hisyocode_core::project::project_ports::project_env(&hisyocode_core::sys::home_dir(), &project);
        let shell = spawn_shell(&choice, Some(&project.cwd), HostOs::current(), &env)?;
        let title = if matches!(choice.location, Location::Wsl { .. }) {
            choice.label
        } else {
            choice.id
        };
        Ok((shell, title))
    };
    let launched: Result<_, String> = launch();
    let reply = launched.as_ref().map(|(_, title)| title);
    socket
        .send(Message::text(
            serde_json::to_string(&reply).map_err(|error| error.to_string())?,
        ))
        .map_err(socket_error)?;
    let (mut shell, _) = launched?;
    prepare(socket.get_ref()).map_err(|error| error.to_string())?;

    let mut heard_from_peer = Instant::now();
    let mut last_ping = Instant::now();
    while running() {
        if last_ping.elapsed() >= PING_INTERVAL {
            if heard_from_peer.elapsed() >= PEER_TIMEOUT || !authorized() {
                return Err(DISCONNECTED.into());
            }
            socket
                .send(Message::Ping(Vec::new().into()))
                .map_err(socket_error)?;
            last_ping = Instant::now();
        }
        let mut bytes = shell.read()?;
        if !bytes.is_empty() {
            while bytes.len() < OUTPUT_BATCH {
                let next = shell.read()?;
                if next.is_empty() {
                    break;
                }
                bytes.extend(next);
            }
            socket.send(Message::binary(bytes)).map_err(socket_error)?;
        } else if shell.exit_code()?.is_some() {
            // 空の読み出しの後に書いて終了した分を送ってから閉じる。
            let mut rest = Vec::new();
            loop {
                let next = shell.read()?;
                if next.is_empty() {
                    break;
                }
                rest.extend(next);
            }
            if !rest.is_empty() {
                socket.send(Message::binary(rest)).map_err(socket_error)?;
            }
            socket
                .close(Some(CloseFrame {
                    code: CloseCode::Normal,
                    reason: "".into(),
                }))
                .map_err(socket_error)?;
            break;
        }
        let message = match socket.read() {
            Ok(message) => {
                heard_from_peer = Instant::now();
                message
            }
            Err(tungstenite::Error::Io(error)) if read_timeout(&error) => continue,
            Err(tungstenite::Error::ConnectionClosed) => break,
            Err(error) => return Err(socket_error(error)),
        };
        match message {
            Message::Binary(bytes) => shell.write(&bytes)?,
            Message::Text(text) => {
                let size: Size =
                    serde_json::from_str(&text).map_err(|_| "端末のサイズを読めません")?;
                shell.resize(
                    size.cols.clamp(2, i16::MAX as u16),
                    size.rows.clamp(1, i16::MAX as u16),
                )?;
            }
            Message::Close(_) => {
                let _ = socket.flush();
                break;
            }
            Message::Ping(_) => socket.flush().map_err(socket_error)?,
            _ => {}
        }
    }
    shell.close()
}
