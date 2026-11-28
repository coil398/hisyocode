//! Process shell. CLI, environment, and the config file become one [`Launch`].

use std::fs;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use crate::{Relay, RelayConfig, TokenAdmission};

const DEFAULT_BIND: &str = "127.0.0.1:17474";
const MISSING_DIGEST: &str = "missing token digest";
const INVALID_CONFIG: &str = "invalid config";
const INVALID_BIND: &str = "invalid bind";

/// Resolved listen address, limits, and digest admission.
pub struct Launch {
    addr: SocketAddr,
    config: RelayConfig,
    admission: TokenAdmission,
}

/// A bound relay. [`Running::run`] blocks until `stop` is set.
pub struct Running {
    relay: Relay,
}

struct RawArgs {
    bind: Option<String>,
    config: Option<String>,
    digests: Vec<String>,
}

struct FileConfig {
    bind: Option<String>,
    digests: Vec<String>,
    idle_timeout_ms: Option<u64>,
    max_conns_per_ip: Option<usize>,
}

/// Parse argv, `HISYOCODE_RELAY_BIND`, `HISYOCODE_RELAY_DIGESTS`, and an optional config file.
///
/// Bind override order is CLI, then the environment, then the file, then
/// `127.0.0.1:17474`. Digests from all three sources are combined.
pub fn parse_launch(
    args: impl IntoIterator<Item = impl AsRef<str>>,
    env_bind: Option<&str>,
    env_digests: Option<&str>,
) -> Result<Launch, &'static str> {
    let args: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect();
    let raw = parse_args(&args)?;
    let file = match raw.config.as_deref() {
        Some(path) => read_config(path)?,
        None => FileConfig::empty(),
    };
    let mut digests = raw.digests;
    if let Some(env_digests) = env_digests {
        digests.extend(split_digests(env_digests));
    }
    digests.extend(file.digests);
    if digests.is_empty() {
        return Err(MISSING_DIGEST);
    }
    let admission = TokenAdmission::from_hex_digests(digests)?;
    let bind_text = if let Some(bind) = raw.bind {
        bind
    } else if let Some(bind) = env_bind {
        bind.to_string()
    } else if let Some(bind) = file.bind {
        bind
    } else {
        DEFAULT_BIND.to_string()
    };
    let mut config = RelayConfig::default();
    if let Some(ms) = file.idle_timeout_ms {
        config.idle_timeout = Duration::from_millis(ms);
    }
    if let Some(max) = file.max_conns_per_ip {
        config.max_conns_per_ip = max;
    }
    Ok(Launch {
        addr: parse_bind(&bind_text)?,
        config,
        admission,
    })
}

/// Bind `launch`. The accept loop is running when this returns.
pub fn start(launch: Launch) -> Result<Running, &'static str> {
    let relay = Relay::bind(launch.addr, launch.config, launch.admission)?;
    Ok(Running { relay })
}

impl Running {
    pub fn local_addr(&self) -> SocketAddr {
        self.relay.local_addr()
    }

    /// Block until `stop` is set, then shut the listener down.
    pub fn run(mut self, stop: &AtomicBool) {
        while !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(50));
        }
        self.relay.shutdown();
    }
}

impl FileConfig {
    fn empty() -> Self {
        Self {
            bind: None,
            digests: Vec::new(),
            idle_timeout_ms: None,
            max_conns_per_ip: None,
        }
    }
}

fn parse_args(args: &[String]) -> Result<RawArgs, &'static str> {
    let mut raw = RawArgs {
        bind: None,
        config: None,
        digests: Vec::new(),
    };
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        index += 1;
        let value = if index < args.len() {
            let value = args[index].clone();
            index += 1;
            value
        } else {
            return Err(INVALID_CONFIG);
        };
        match flag {
            "--bind" => raw.bind = Some(value),
            "--config" => raw.config = Some(value),
            "--digest" => raw.digests.push(value),
            _ => return Err(INVALID_CONFIG),
        }
    }
    Ok(raw)
}

fn read_config(path: &str) -> Result<FileConfig, &'static str> {
    let text = match fs::read_to_string(path) {
        Ok(text) => text,
        Err(_) => return Err(INVALID_CONFIG),
    };
    let mut file = FileConfig::empty();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let key = match parts.next() {
            Some(key) => key,
            None => return Err(INVALID_CONFIG),
        };
        let value = match parts.next() {
            Some(value) => value,
            None => return Err(INVALID_CONFIG),
        };
        if parts.next().is_some() {
            return Err(INVALID_CONFIG);
        }
        match key {
            "bind" => file.bind = Some(value.to_string()),
            "digest" => file.digests.push(value.to_string()),
            "idle-timeout-ms" => {
                file.idle_timeout_ms = Some(match value.parse() {
                    Ok(ms) => ms,
                    Err(_) => return Err(INVALID_CONFIG),
                });
            }
            "max-conns-per-ip" => {
                file.max_conns_per_ip = Some(match value.parse() {
                    Ok(max) => max,
                    Err(_) => return Err(INVALID_CONFIG),
                });
            }
            _ => return Err(INVALID_CONFIG),
        }
    }
    Ok(file)
}

fn split_digests(raw: &str) -> Vec<String> {
    raw.split(|c: char| c == ',' || c.is_whitespace())
        .filter(|part| !part.is_empty())
        .map(str::to_string)
        .collect()
}

fn parse_bind(text: &str) -> Result<SocketAddr, &'static str> {
    match text.trim().parse() {
        Ok(addr) => Ok(addr),
        Err(_) => Err(INVALID_BIND),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, TcpStream};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicU64;
    use std::sync::Arc;

    use crate::Admission;
    use sha2::{Digest, Sha256};
    use tungstenite::client::IntoClientRequest;
    use tungstenite::handshake::HandshakeError;
    use tungstenite::http::HeaderValue;
    use tungstenite::protocol::WebSocketConfig;

    const TOKEN: &[u8] = b"relay-test-token";
    const TOKEN_DIGEST: &str = "0bc7fdea04dcca2a96ec79673268f21d3500e29de9d2356a939e910291ade68f";

    fn digest_hex(token: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let digest = Sha256::digest(token);
        let mut out = String::with_capacity(64);
        for byte in digest {
            out.push(char::from(HEX[(byte >> 4) as usize]));
            out.push(char::from(HEX[(byte & 0x0f) as usize]));
        }
        out
    }

    struct TempFile {
        path: PathBuf,
    }

    impl TempFile {
        fn write(body: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "hisyocode-relay-{}-{}.conf",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match fs::write(&path, body) {
                Ok(()) => Self { path },
                Err(_) => panic!("mismatch"),
            }
        }

        fn arg(&self) -> &str {
            match self.path.to_str() {
                Some(text) => text,
                None => panic!("mismatch"),
            }
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.path);
        }
    }

    struct StopJoin {
        stop: Arc<AtomicBool>,
        handle: Option<thread::JoinHandle<()>>,
    }

    impl Drop for StopJoin {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn expect_err(result: Result<Launch, &'static str>) -> &'static str {
        match result {
            Ok(_) => panic!("mismatch"),
            Err(err) => err,
        }
    }

    fn dial(port: u16, token: Option<&[u8]>) -> u16 {
        let url = format!("ws://127.0.0.1:{port}/room/bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb");
        let mut request = match url.into_client_request() {
            Ok(request) => request,
            Err(_) => panic!("mismatch"),
        };
        request
            .headers_mut()
            .insert("x-hisyocode-role", HeaderValue::from_static("client"));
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
        let _ = stream.set_read_timeout(Some(Duration::from_secs(2)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
        let config = WebSocketConfig::default()
            .write_buffer_size(0)
            .max_message_size(Some(64 * 1024))
            .max_frame_size(Some(64 * 1024));
        match tungstenite::client::client_with_config(request, stream, Some(config)) {
            Ok((socket, _)) => {
                drop(socket);
                101
            }
            Err(HandshakeError::Failure(tungstenite::Error::Http(response))) => {
                response.status().as_u16()
            }
            Err(_) => panic!("mismatch"),
        }
    }

    #[test]
    fn from_hex_digests_checks_the_known_token() {
        assert_eq!(digest_hex(TOKEN), TOKEN_DIGEST);
        let admission = match TokenAdmission::from_hex_digests([TOKEN_DIGEST]) {
            Ok(admission) => admission,
            Err(_) => panic!("mismatch"),
        };
        assert!(admission.check(Some(TOKEN)));
        assert!(!admission.check(Some(b"other-fixed-token")));
        assert!(!admission.check(None));
        let debug = format!("{admission:?}");
        assert_eq!(debug, "TokenAdmission(count=1)");
        assert!(!debug.contains("relay-test-token"));
        assert!(!debug.contains(TOKEN_DIGEST));
    }

    #[test]
    fn run_upgrades_a_matching_token_and_stops() {
        let launch = match parse_launch(
            ["--bind", "127.0.0.1:0", "--digest", TOKEN_DIGEST],
            None,
            None,
        ) {
            Ok(launch) => launch,
            Err(_) => panic!("mismatch"),
        };
        let running = match start(launch) {
            Ok(running) => running,
            Err(_) => panic!("mismatch"),
        };
        let addr = running.local_addr();
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = Arc::clone(&stop);
        let session = StopJoin {
            stop,
            handle: Some(thread::spawn(move || running.run(&stop_thread))),
        };
        assert_eq!(dial(addr.port(), Some(b"other-fixed-token")), 401);
        assert_eq!(dial(addr.port(), None), 401);
        assert_eq!(dial(addr.port(), Some(TOKEN)), 101);
        drop(session);
    }

    #[test]
    fn missing_and_invalid_digests_and_refused_binds() {
        assert_eq!(
            expect_err(parse_launch(std::iter::empty::<&str>(), None, None)),
            "missing token digest"
        );
        assert_eq!(
            TokenAdmission::from_hex_digests(["abcd"]).unwrap_err(),
            "invalid digest"
        );
        assert_eq!(
            TokenAdmission::from_hex_digests([TOKEN_DIGEST.to_ascii_uppercase()])
                .unwrap_err(),
            "invalid digest"
        );
        assert_eq!(
            expect_err(parse_launch(["--digest", "zz"], None, None)),
            "invalid digest"
        );
        assert_eq!(
            expect_err(parse_launch(["--token", "raw-token"], None, None)),
            "invalid config"
        );
        let unknown = TempFile::write("token nope\n");
        assert_eq!(
            expect_err(parse_launch(
                ["--config", unknown.arg(), "--digest", TOKEN_DIGEST],
                None,
                None
            )),
            "invalid config"
        );
        let bad_number = TempFile::write("idle-timeout-ms later\n");
        assert_eq!(
            expect_err(parse_launch(
                ["--config", bad_number.arg(), "--digest", TOKEN_DIGEST],
                None,
                None
            )),
            "invalid config"
        );
        let bad_file_digest = TempFile::write("digest abcd\n");
        assert_eq!(
            expect_err(parse_launch(["--config", bad_file_digest.arg()], None, None)),
            "invalid digest"
        );
        assert_eq!(
            expect_err(parse_launch(
                ["--bind", "not-a-socket", "--digest", TOKEN_DIGEST],
                None,
                None
            )),
            "invalid bind"
        );
        for bind in ["0.0.0.0:0", "8.8.8.8:0", "[::]:0"] {
            let launch = match parse_launch(["--bind", bind, "--digest", TOKEN_DIGEST], None, None)
            {
                Ok(launch) => launch,
                Err(_) => panic!("mismatch"),
            };
            match start(launch) {
                Err(err) => assert_eq!(err, "refused address"),
                Ok(_) => panic!("mismatch"),
            }
        }
    }

    #[test]
    fn cli_env_and_file_override_bind_and_merge_digests() {
        let env_token = b"relay-env-token";
        let env_two = b"relay-env-two";
        let file_token = b"relay-file-token";
        let env_raw = format!("{}, {}", digest_hex(env_token), digest_hex(env_two));
        let body = format!(
            "# loopback\nbind 127.0.0.1:17001\n\ndigest {}\nidle-timeout-ms 1500\nmax-conns-per-ip 7\n",
            digest_hex(file_token)
        );
        let file = TempFile::write(&body);
        let launch = match parse_launch(
            [
                "--config",
                file.arg(),
                "--bind",
                "127.0.0.1:17003",
                "--digest",
                TOKEN_DIGEST,
            ],
            Some("127.0.0.1:17002"),
            Some(&env_raw),
        ) {
            Ok(launch) => launch,
            Err(_) => panic!("mismatch"),
        };
        assert_eq!(launch.addr, SocketAddr::from((Ipv4Addr::LOCALHOST, 17003)));
        assert!(launch.admission.check(Some(TOKEN)));
        assert!(launch.admission.check(Some(env_token)));
        assert!(launch.admission.check(Some(env_two)));
        assert!(launch.admission.check(Some(file_token)));
        assert!(!launch.admission.check(Some(b"relay-other-token")));
        assert_eq!(format!("{:?}", launch.admission), "TokenAdmission(count=4)");
        assert_eq!(launch.config.idle_timeout, Duration::from_millis(1500));
        assert_eq!(launch.config.max_conns_per_ip, 7);
        let defaults = RelayConfig::default();
        assert_eq!(launch.config.max_rooms, defaults.max_rooms);
        assert_eq!(launch.config.max_frame_bytes, defaults.max_frame_bytes);
        assert_eq!(launch.config.socket_timeout, defaults.socket_timeout);
        assert_eq!(launch.config.max_queued_frames, defaults.max_queued_frames);

        let env_wins = match parse_launch(
            ["--config", file.arg(), "--digest", TOKEN_DIGEST],
            Some("127.0.0.1:17002"),
            None,
        ) {
            Ok(launch) => launch,
            Err(_) => panic!("mismatch"),
        };
        assert_eq!(
            env_wins.addr,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 17002))
        );

        let file_wins = match parse_launch(["--config", file.arg()], None, None) {
            Ok(launch) => launch,
            Err(_) => panic!("mismatch"),
        };
        assert_eq!(
            file_wins.addr,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 17001))
        );
        assert!(file_wins.admission.check(Some(file_token)));

        let default_bind = match parse_launch(["--digest", TOKEN_DIGEST], None, None) {
            Ok(launch) => launch,
            Err(_) => panic!("mismatch"),
        };
        assert_eq!(
            default_bind.addr,
            SocketAddr::from((Ipv4Addr::LOCALHOST, 17474))
        );
    }
}
