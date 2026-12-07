//! Pass a browser connection to a project listener through the paired-PC WebSocket.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::Duration;

use hisyocode_core::agent::location::Location;
use tungstenite::client::IntoClientRequest;
use tungstenite::http::HeaderValue;
use tungstenite::{Message, WebSocket};

pub const PATH: &str = "/dev-port";
const READ_TICK: Duration = Duration::from_millis(15);
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const CHUNK_SIZE: usize = 64 * 1024;
pub(crate) const THREAD_HEADER: &str = "x-hisyocode-thread";
pub(crate) const PORT_HEADER: &str = "x-hisyocode-port";

pub(crate) trait ReadWrite: Read + Write {}
impl<T: Read + Write> ReadWrite for T {}

pub fn connect_client<S: Read + Write>(
    stream: S,
    authority: &str,
    token: &str,
    thread: &str,
    port: u16,
    signed: bool,
) -> Result<WebSocket<S>, String> {
    let mut url = format!("ws://{authority}{PATH}");
    if signed {
        let query = url::form_urlencoded::Serializer::new(String::new())
            .append_pair("thread", thread)
            .append_pair("port", &port.to_string())
            .finish();
        url.push('?');
        url.push_str(&query);
    }
    let mut req = url
        .into_client_request()
        .map_err(|error| error.to_string())?;
    let authorization = crate::link_identity::upgrade_authorization(&req, token, signed)?;
    let headers = req.headers_mut();
    headers.insert("authorization", authorization);
    if !signed {
        headers.insert(THREAD_HEADER, HeaderValue::from_str(thread).map_err(|_| "スレッドを確認")?);
        headers.insert(PORT_HEADER, HeaderValue::from(port));
    }
    tungstenite::client(req, stream)
        .map(|(socket, _)| socket)
        .map_err(|_| "開発サーバーに届きません".into())
}

pub(crate) fn parse_target(query: &str) -> Option<(String, u16)> {
    let mut fields = url::form_urlencoded::parse(query.as_bytes());
    let (thread_field, thread) = fields.next()?;
    let (port_field, port) = fields.next()?;
    if thread_field != "thread" || port_field != "port" || fields.next().is_some() {
        return None;
    }
    Some((thread.into_owned(), port.parse().ok()?))
}

pub fn prepare_tcp(stream: &TcpStream) -> io::Result<()> {
    stream.set_read_timeout(Some(READ_TICK))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    stream.set_nodelay(true)
}

pub(crate) fn connect_target(
    location: &Location,
    addr: SocketAddr,
) -> io::Result<Box<dyn ReadWrite>> {
    #[cfg(windows)]
    if let Location::Wsl { distro } = location {
        return Ok(Box::new(wsl::Target::open(distro, addr)?));
    }
    let _ = location;
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
    prepare_tcp(&stream)?;
    Ok(Box::new(stream))
}

pub fn forward<S: Read + Write>(
    mut socket: WebSocket<S>,
    mut target: impl Read + Write,
    running: impl Fn() -> bool,
) -> io::Result<()> {
    let mut buf = [0; CHUNK_SIZE];
    while running() {
        match target.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => socket
                .send(Message::binary(buf[..n].to_vec()))
                .map_err(io::Error::other)?,
            Err(error) if read_timeout(&error) => {}
            Err(error) => return Err(error),
        }
        match socket.read() {
            Ok(Message::Binary(bytes)) => {
                target.write_all(&bytes)?;
                target.flush()?;
            }
            Ok(Message::Close(_)) | Err(tungstenite::Error::ConnectionClosed) => break,
            Ok(Message::Ping(_)) => socket.flush().map_err(io::Error::other)?,
            Ok(_) => {}
            Err(tungstenite::Error::Io(ref error)) if read_timeout(error) => {}
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    let _ = socket.close(None);
    Ok(())
}

pub(crate) fn read_timeout(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

#[cfg(windows)]
mod wsl {
    use super::*;
    use std::process::{Child, ChildStdin, Stdio};
    use std::sync::mpsc::{sync_channel, Receiver, RecvTimeoutError};

    pub(super) struct Target {
        child: Child,
        input: Option<ChildStdin>,
        output: Option<Receiver<io::Result<Vec<u8>>>>,
    }

    impl Target {
        pub(super) fn open(distro: &str, addr: SocketAddr) -> io::Result<Self> {
            // Open loopback inside the selected distro, where Windows listeners cannot shadow it.
            let script = r#"
exec 3<>"/dev/tcp/$1/$2" || exit 1
exec 4<&0
cat <&3 & reader=$!
cat <&4 >&3 & writer=$!
wait -n "$reader" "$writer"
kill "$reader" "$writer"
wait
"#;
            let mut child = hisyocode_core::sys::cmd("wsl.exe")
                .args([
                    "-d",
                    distro,
                    "--exec",
                    "bash",
                    "-c",
                    script,
                    "hisyocode",
                    &addr.ip().to_string(),
                    &addr.port().to_string(),
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()?;
            let input = child.stdin.take();
            let mut stdout = child.stdout.take().expect("piped WSL stdout");
            let (send, output) = sync_channel(1);
            std::thread::spawn(move || {
                let mut buf = [0; CHUNK_SIZE];
                loop {
                    let read = match stdout.read(&mut buf) {
                        Ok(0) => break,
                        Ok(n) => Ok(buf[..n].to_vec()),
                        Err(error) => Err(error),
                    };
                    let failed = read.is_err();
                    if send.send(read).is_err() || failed {
                        break;
                    }
                }
            });
            Ok(Self {
                child,
                input,
                output: Some(output),
            })
        }
    }

    impl Read for Target {
        fn read(&mut self, mut buf: &mut [u8]) -> io::Result<usize> {
            match self
                .output
                .as_ref()
                .expect("piped WSL stdout")
                .recv_timeout(READ_TICK)
            {
                Ok(Ok(bytes)) => buf.write(&bytes),
                Ok(Err(error)) => Err(error),
                Err(RecvTimeoutError::Timeout) => Err(io::ErrorKind::TimedOut.into()),
                Err(RecvTimeoutError::Disconnected) => Ok(0),
            }
        }
    }

    impl Write for Target {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.input.as_mut().expect("piped WSL stdin").write(buf)
        }

        fn flush(&mut self) -> io::Result<()> {
            self.input.as_mut().expect("piped WSL stdin").flush()
        }
    }

    impl Drop for Target {
        fn drop(&mut self) {
            drop(self.output.take());
            drop(self.input.take());
            // EOF makes the shell stop both copies and close its socket.
            let _ = self.child.wait();
        }
    }
}
