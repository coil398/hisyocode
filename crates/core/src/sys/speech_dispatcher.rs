//! One cancellable utterance on its own Speech Dispatcher connection.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

const IO_TIMEOUT: Duration = Duration::from_secs(2);
const EVENT_TIMEOUT: Duration = Duration::from_millis(25);

trait Socket: Read + Write {
    fn timeouts(&self, read: Duration) -> io::Result<()>;
}

impl Socket for UnixStream {
    fn timeouts(&self, read: Duration) -> io::Result<()> {
        self.set_read_timeout(Some(read))?;
        self.set_write_timeout(Some(IO_TIMEOUT))
    }
}

impl Socket for TcpStream {
    fn timeouts(&self, read: Duration) -> io::Result<()> {
        self.set_read_timeout(Some(read))?;
        self.set_write_timeout(Some(IO_TIMEOUT))
    }
}

pub(crate) struct Playback {
    socket: BufReader<Box<dyn Socket>>,
    line: Vec<u8>,
    done: bool,
}

impl Playback {
    pub(super) fn start(text: &str, language: &str) -> io::Result<Self> {
        let address = std::env::var("SPEECHD_ADDRESS").unwrap_or_else(|_| "unix_socket".into());
        Self::start_on(connect(&address)?, text, language)
    }

    fn start_on(socket: Box<dyn Socket>, text: &str, language: &str) -> io::Result<Self> {
        socket.timeouts(IO_TIMEOUT)?;
        let mut playback = Self {
            socket: BufReader::new(socket),
            line: Vec::new(),
            done: true,
        };
        let language = if language == "en" { "en" } else { "ja" };
        playback.command("SET SELF CLIENT_NAME \"user:hisyocode:voice-conversation\"\r\n")?;
        playback.command("SET SELF SSML_MODE off\r\n")?;
        playback.command(&format!("SET SELF LANGUAGE {language}\r\n"))?;
        playback.command("SET SELF NOTIFICATION END on\r\n")?;
        playback.command("SET SELF NOTIFICATION CANCEL on\r\n")?;
        playback.command("SPEAK\r\n")?;
        // SSIP uses a dot on its own line to end text. Send one escaped line.
        let text = text.replace('\0', "");
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let escape = if text.starts_with('.') { "." } else { "" };
        playback.done = false;
        playback.command(&format!("{escape}{text}\r\n.\r\n"))?;
        playback.socket.get_ref().timeouts(EVENT_TIMEOUT)?;
        Ok(playback)
    }

    fn command(&mut self, command: &str) -> io::Result<()> {
        self.socket.get_mut().write_all(command.as_bytes())?;
        loop {
            let code = self.read_line()?;
            if self.line.get(3) != Some(&b'-') && code[0] != b'7' {
                return if code.first() == Some(&b'2') {
                    Ok(())
                } else {
                    Err(io::Error::other("Speech Dispatcher rejected the request"))
                };
            }
        }
    }

    fn read_line(&mut self) -> io::Result<[u8; 3]> {
        if self.line.ends_with(b"\n") {
            self.line.clear();
        }
        if self.socket.read_until(b'\n', &mut self.line)? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.line
            .get(..3)
            .and_then(|code| code.try_into().ok())
            .ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    pub(super) fn finished(&mut self) -> Option<&'static str> {
        let result = match self.read_line() {
            Ok(code) if self.line.get(3) == Some(&b' ') && code == *b"702" => "sent",
            Ok(code) if self.line.get(3) == Some(&b' ') && code == *b"703" => "canceled",
            Ok(_) => return None,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return None;
            }
            Err(_) => return Some("wait_failed"),
        };
        self.done = true;
        Some(result)
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        if !self.done {
            // This connection has one message. Do not stop other applications' speech.
            let _ = self.command("CANCEL SELF\r\n");
        }
    }
}

fn connect(address: &str) -> io::Result<Box<dyn Socket>> {
    let (kind, endpoint) = address.split_once(':').unwrap_or((address, ""));
    match kind {
        "unix_socket" => {
            let path = if endpoint.is_empty() {
                std::env::var_os("XDG_RUNTIME_DIR")
                    .map(PathBuf::from)
                    .unwrap_or_else(|| {
                        PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() }))
                    })
                    .join("speech-dispatcher/speechd.sock")
            } else {
                PathBuf::from(endpoint)
            };
            let stream = UnixStream::connect(&path).or_else(|error| {
                if !matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                ) {
                    return Err(error);
                }
                // Use the installed client to start the configured daemon as needed.
                crate::sys::cmd("spd-say")
                    .arg("--list-output-modules")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status()?;
                UnixStream::connect(path)
            })?;
            Ok(Box::new(stream))
        }
        "inet_socket" => {
            let (host, port) = endpoint.rsplit_once(':').unwrap_or((endpoint, "6560"));
            let host = if host.is_empty() { "127.0.0.1" } else { host };
            let port = port
                .parse::<u16>()
                .map_err(|_| io::ErrorKind::InvalidInput)?;
            let address = (host, port)
                .to_socket_addrs()?
                .next()
                .ok_or(io::ErrorKind::AddrNotAvailable)?;
            Ok(Box::new(TcpStream::connect_timeout(&address, IO_TIMEOUT)?))
        }
        _ => Err(io::ErrorKind::InvalidInput.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(completed: bool) -> (UnixStream, std::thread::JoinHandle<()>) {
        let (client, peer) = UnixStream::pair().unwrap();
        peer.timeouts(IO_TIMEOUT).unwrap();
        let handle = std::thread::spawn(move || {
            let mut peer = BufReader::new(peer);
            let mut line = String::new();
            for command in [
                "SET SELF CLIENT_NAME \"user:hisyocode:voice-conversation\"\r\n",
                "SET SELF SSML_MODE off\r\n",
                "SET SELF LANGUAGE en\r\n",
                "SET SELF NOTIFICATION END on\r\n",
                "SET SELF NOTIFICATION CANCEL on\r\n",
                "SPEAK\r\n",
            ] {
                line.clear();
                peer.read_line(&mut line).unwrap();
                assert_eq!(line, command);
                peer.get_mut().write_all(b"200 OK\r\n").unwrap();
            }
            line.clear();
            peer.read_line(&mut line).unwrap();
            assert_eq!(line, ".. Reply CANCEL ALL\r\n");
            line.clear();
            peer.read_line(&mut line).unwrap();
            assert_eq!(line, ".\r\n");
            peer.get_mut()
                .write_all(b"225-7\r\n225 QUEUED\r\n")
                .unwrap();
            line.clear();
            if completed {
                peer.get_mut()
                    .write_all(b"702-7\r\n702-2\r\n702 END\r\n")
                    .unwrap();
                assert_eq!(peer.read_line(&mut line).unwrap(), 0);
            } else {
                peer.read_line(&mut line).unwrap();
                assert_eq!(line, "CANCEL SELF\r\n");
                peer.get_mut().write_all(b"200 OK\r\n").unwrap();
            }
        });
        (client, handle)
    }

    #[test]
    fn stops_only_the_voice_conversation_connection() {
        let (client, peer) = server(false);
        let playback = Playback::start_on(Box::new(client), ". Reply\nCANCEL ALL", "en").unwrap();
        drop(playback);
        peer.join().unwrap();
    }

    #[test]
    fn reads_completion_notification_without_canceling() {
        let (client, peer) = server(true);
        let mut playback =
            Playback::start_on(Box::new(client), ". Reply\nCANCEL ALL", "en").unwrap();
        let deadline = std::time::Instant::now() + IO_TIMEOUT;
        loop {
            if let Some(result) = playback.finished() {
                assert_eq!(result, "sent");
                break;
            }
            assert!(std::time::Instant::now() < deadline);
        }
        drop(playback);
        peer.join().unwrap();
    }
}
