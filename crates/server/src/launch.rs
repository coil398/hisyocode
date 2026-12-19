//! Process shell. CLI, environment, and the config file become one [`Launch`].

use std::fmt;
use std::fs::{self, File};
use std::io::{self, Write};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::backend::Backend;
use crate::e2e::{FilePins, Identity, PairMode, PinStore, Role};
use crate::link::{RelayLink, RelayToken};
use crate::pairing::Issuer;
use crate::serve_relay;
use crate::ws;

const DEFAULT_BIND: &str = "127.0.0.1:17475";
/// The operator redeems the pairing file out of band while this process is up.
const CODE_TTL: Duration = Duration::from_secs(24 * 60 * 60);
/// Provisional reconnect delay. Each failed attempt doubles it up to the cap.
const RELAY_BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const RELAY_BACKOFF_MAX: Duration = Duration::from_secs(30);
/// Provisional. A join attempt that lasted this long was waiting for a peer.
const RELAY_IDLE_WAIT: Duration = Duration::from_secs(2);
/// Provisional. Short wait before rejoining after a peer left.
const RELAY_REJOIN_PAUSE: Duration = Duration::from_millis(100);
const MISSING_PAIRING_FILE: &str = "missing pairing file";
const MISSING_RELAY_ROOM: &str = "missing relay room";
const MISSING_RELAY_TOKEN: &str = "missing relay token";
const INVALID_CONFIG: &str = "invalid config";
const INVALID_BIND: &str = "invalid bind";
const PAIRING_FILE: &str = "pairing file";

/// Resolved listen address, pairing file, and optional relay join.
pub struct Launch {
    addr: SocketAddr,
    desktop_background: bool,
    loopback: bool,
    pairing_file: PathBuf,
    relay: Option<RelayJoin>,
    e2e_base: PathBuf,
}

impl Launch {
    pub fn desktop_background() -> Self {
        Self {
            addr: SocketAddr::from(([127, 0, 0, 1], 0)), desktop_background: true,
            loopback: false, pairing_file: PathBuf::new(), relay: None, e2e_base: PathBuf::new(),
        }
    }

    pub fn with_loopback(mut self, loopback: bool) -> Self {
        self.loopback = loopback;
        self
    }
}

/// Environment values the process shell already read.
///
/// `relay_token` is the entry token. The CLI does not accept that token.
pub struct Env<'a> {
    pub bind: Option<&'a str>,
    pub pairing_file: Option<&'a str>,
    pub relay: Option<&'a str>,
    pub relay_room: Option<&'a str>,
    pub relay_token_file: Option<&'a str>,
    pub relay_token: Option<&'a str>,
    pub e2e_base: Option<&'a str>,
}

struct RelayJoin {
    addr: SocketAddr,
    room: [u8; 16],
    token: RelayToken,
}

struct RawArgs {
    bind: Option<String>,
    config: Option<String>,
    pairing_file: Option<String>,
    relay: Option<String>,
    relay_room: Option<String>,
    relay_token_file: Option<String>,
    e2e_base: Option<String>,
}

struct FileConfig {
    bind: Option<String>,
    pairing_file: Option<String>,
    relay: Option<String>,
    relay_room: Option<String>,
    relay_token_file: Option<String>,
    e2e_base: Option<String>,
}

impl fmt::Debug for Launch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Launch")
            .field("addr", &self.addr)
            .field("pairing_file", &self.pairing_file)
            .field("relay", &self.relay.as_ref().map(|join| join.addr))
            .field("e2e_base", &self.e2e_base)
            .finish()
    }
}

/// Parse argv, environment overrides, and an optional config file.
///
/// Override order is CLI, then the environment, then the file. Bind falls back
/// to `127.0.0.1:17475`. The pairing file does not. Relay participation is off
/// unless a relay address is set. The entry token comes from a file path or
/// from `Env::relay_token`, never from a CLI value.
pub fn parse(
    args: impl IntoIterator<Item = impl AsRef<str>>,
    env: &Env<'_>,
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
    let bind_text = first_set(raw.bind, env.bind, file.bind).unwrap_or_else(|| DEFAULT_BIND.to_string());
    let pairing_file = match first_set(raw.pairing_file, env.pairing_file, file.pairing_file) {
        Some(path) if !path.is_empty() => path,
        _ => return Err(MISSING_PAIRING_FILE),
    };
    let e2e_base = match first_set(raw.e2e_base, env.e2e_base, file.e2e_base) {
        Some(path) if !path.is_empty() => PathBuf::from(path),
        Some(_) => return Err(INVALID_CONFIG),
        None => hisyocode_core::sys::home_dir(),
    };
    let relay = match first_set(raw.relay, env.relay, file.relay) {
        Some(text) if !text.is_empty() => Some(resolve_relay(
            &text,
            first_set(raw.relay_room, env.relay_room, file.relay_room),
            first_set(raw.relay_token_file, env.relay_token_file, file.relay_token_file),
            env.relay_token,
        )?),
        Some(_) => return Err(INVALID_CONFIG),
        None => None,
    };
    Ok(Launch {
        addr: parse_bind(&bind_text)?,
        desktop_background: false,
        loopback: false,
        pairing_file: PathBuf::from(pairing_file),
        relay,
        e2e_base,
    })
}

/// 32 lowercase hex characters. Anything else is `invalid config`.
pub fn room_id(hex: &str) -> Result<[u8; 16], &'static str> {
    let bytes = hex.trim().as_bytes();
    if bytes.len() != 32 {
        return Err(INVALID_CONFIG);
    }
    let mut raw = [0u8; 16];
    for (index, chunk) in bytes.chunks(2).enumerate() {
        let hi = hex_digit(chunk[0])?;
        let lo = hex_digit(chunk[1])?;
        raw[index] = (hi << 4) | lo;
    }
    Ok(raw)
}

struct DesktopPublication {
    home: PathBuf,
    keep_until_exit: bool,
}
impl Drop for DesktopPublication {
    fn drop(&mut self) {
        if !self.keep_until_exit {
            hisyocode_core::links::unpublish_background_remote(&self.home);
        }
    }
}

/// Bind `launch`, write one pairing code, and emit `listening <addr>`.
///
/// `backend` is called once for the loopback socket. When relay participation
/// is on, the relay thread calls it again for each joined link. `on_listen`
/// runs while the socket is accepting. This returns after `stop` is set, the
/// relay thread has finished, and [`ws::Server::shutdown`] has released the port.
pub fn run<I, B, W, F>(
    launch: Launch,
    issuer: I,
    backend: F,
    stop: &AtomicBool,
    out: &mut W,
    on_listen: impl FnOnce(&ws::Server<I, B>),
) -> Result<(), &'static str>
where
    I: Issuer + Send + 'static,
    B: Backend + 'static,
    W: Write,
    F: Fn() -> B + Send + Sync,
{
    run_with_mcp(launch, issuer, backend, stop, out, on_listen,
        crate::mcp_auth::Authorization::persisted(&hisyocode_core::sys::home_dir()))
}

pub fn run_with_mcp<I, B, W, F>(
    launch: Launch,
    issuer: I,
    backend: F,
    stop: &AtomicBool,
    out: &mut W,
    on_listen: impl FnOnce(&ws::Server<I, B>),
    mcp_auth: crate::mcp_auth::Authorization,
) -> Result<(), &'static str>
where
    I: Issuer + Send + 'static,
    B: Backend + 'static,
    W: Write,
    F: Fn() -> B + Send + Sync,
{
    let Launch {
        addr,
        desktop_background,
        loopback,
        pairing_file,
        relay,
        e2e_base,
    } = launch;
    #[cfg(not(target_os = "macos"))]
    let desktop_generation = if desktop_background {
        let home = hisyocode_core::sys::home_dir();
        let generation = std::env::var("HISYOCODE_DESKTOP_GENERATION")
            .map_err(|_| "desktop background is not enabled")?;
        if hisyocode_core::resident::desktop_generation(&home).as_deref() != Some(generation.as_str()) {
            return Err("desktop background is not enabled");
        }
        Some((home, generation))
    } else {
        None
    };
    let clock: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(SystemTime::now);
    let background_link = if desktop_background {
        Some(hisyocode_core::links::background_credential().map_err(|_| "could not issue desktop credentials")?)
    } else {
        None
    };
    let mut server = ws::Server::bind_with_links(
        addr, issuer, backend(), clock, mcp_auth, background_link.as_ref().map(|(link, _)| link.clone()),
    )?;
    if loopback {
        if let Err(error) = server.listen_on_loopback() {
            hisyocode_core::dlog::err("server.loopback", &error.to_string());
        }
    }
    let code = server.issue_code(CODE_TTL);
    if !desktop_background {
        write_pairing_file(&pairing_file, code.as_bytes())?;
    }
    let mut background = match background_link {
        Some((_, secret)) => {
            let home = hisyocode_core::sys::home_dir();
            if let Err(error) = hisyocode_core::links::publish_background_remote(&home, server.local_addr(), secret) {
                hisyocode_core::dlog::err("server.desktop_background", &error);
                return Err("could not publish the desktop background connection");
            }
            Some(DesktopPublication { home, keep_until_exit: false })
        }
        None => None,
    };
    let claimer = server.relay_claimer();
    thread::scope(|scope| {
        // Unwind in `on_listen` still has to release the relay thread.
        let _stop_on_exit = StopOnDrop(stop);
        if let Some(join) = relay {
            scope.spawn(move || drive_relay(join, e2e_base, code, claimer, &backend, stop));
        }
        let _ = writeln!(out, "listening {}", server.local_addr());
        let _ = out.flush();
        on_listen(&server);
        let (notices_tx, notices_rx) = std::sync::mpsc::channel();
        let activities = std::sync::Arc::new(std::sync::Mutex::new(crate::phone_push::ActivityStates::new()));
        let push_activities = activities.clone();
        scope.spawn(move || {
            let mut push = crate::phone_push::Sender::default();
            let home = hisyocode_core::sys::home_dir();
            while !stop.load(Ordering::Relaxed) {
                let notices = match notices_rx.recv_timeout(Duration::from_secs(2)) {
                    Ok(notices) => notices,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Vec::new(),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                };
                let states = push_activities.lock().unwrap_or_else(|error| error.into_inner()).clone();
                push.send(&home, notices, &states, stop);
            }
        });
        let phone = scope.spawn({
            let server = &server;
            move || {
                while !stop.load(Ordering::Relaxed) {
                    #[cfg(not(target_os = "macos"))]
                    if let Some((home, generation)) = &desktop_generation {
                        if hisyocode_core::resident::desktop_generation(home).as_ref() != Some(generation) {
                            stop.store(true, Ordering::SeqCst);
                            break;
                        }
                    }
                    if !desktop_background {
                        let (notices, states) = server.phone_tick();
                        *activities.lock().unwrap_or_else(|error| error.into_inner()) = states;
                        if !notices.is_empty() && notices_tx.send(notices).is_err() { break; }
                    }
                    thread::park_timeout(Duration::from_secs(2));
                }
            }
        });
        while !stop.load(Ordering::SeqCst) {
            if server.stop_desktop_when_idle() {
                hisyocode_core::dlog::kv("desktop_background.stopping_for_update", &[]);
                if let Some(publication) = &mut background {
                    // Discovery validates the process identity. Keep the publication
                    // visible until the process (including the backend) has exited.
                    publication.keep_until_exit = true;
                }
                stop.store(true, Ordering::SeqCst);
                break;
            }
            thread::sleep(Duration::from_millis(50));
        }
        phone.thread().unpark();
    });
    server.shutdown();
    Ok(())
}

fn resolve_relay(
    addr_text: &str,
    room_text: Option<String>,
    token_file: Option<String>,
    env_token: Option<&str>,
) -> Result<RelayJoin, &'static str> {
    let addr = match addr_text.trim().parse() {
        Ok(addr) => addr,
        Err(_) => return Err(INVALID_CONFIG),
    };
    let room = match room_text {
        Some(text) => room_id(&text)?,
        None => return Err(MISSING_RELAY_ROOM),
    };
    let token = match token_file {
        Some(path) if !path.is_empty() => read_token_file(&path)?,
        Some(_) => return Err(MISSING_RELAY_TOKEN),
        None => match env_token {
            Some(value) => token_from_bytes(trim_env_token(value))?,
            None => return Err(MISSING_RELAY_TOKEN),
        },
    };
    Ok(RelayJoin { addr, room, token })
}

fn drive_relay<I, B, F>(
    join: RelayJoin,
    base: PathBuf,
    code: crate::pairing::PairingCode,
    claimer: crate::ws::RelayClaimer<I, B>,
    backend: &F,
    stop: &AtomicBool,
) where
    I: Issuer,
    B: Backend,
    F: Fn() -> B,
{
    let mut delay = RELAY_BACKOFF_INITIAL;
    while !stop.load(Ordering::SeqCst) {
        let started = Instant::now();
        let (served, result) = open_and_serve(&join, &base, &code, &claimer, backend, stop);
        if let Err(label) = result {
            eprintln!("relay link: {label}");
        }
        if stop.load(Ordering::SeqCst) {
            break;
        }
        if served {
            // A peer came and went, or restarted. That is not a failure.
            delay = RELAY_BACKOFF_INITIAL;
            if !pause(stop, RELAY_REJOIN_PAUSE) {
                break;
            }
            continue;
        } else if started.elapsed() >= RELAY_IDLE_WAIT {
            // No peer showed up within the hello wait. Rejoin at once.
            delay = RELAY_BACKOFF_INITIAL;
            continue;
        }
        if !pause(stop, delay) {
            break;
        }
        delay = bump_backoff(delay);
    }
}

/// `true` in the first slot means the link was established before it ended.
fn open_and_serve<I, B, F>(
    join: &RelayJoin,
    base: &Path,
    code: &crate::pairing::PairingCode,
    claimer: &crate::ws::RelayClaimer<I, B>,
    backend: &F,
    stop: &AtomicBool,
) -> (bool, Result<(), &'static str>)
where
    I: Issuer,
    B: Backend,
    F: Fn() -> B,
{
    let identity = match Identity::load_or_create(base) {
        Ok(identity) => identity,
        Err(_) => return (false, Err("transport")),
    };
    let mut pins = FilePins::new(base);
    let mode_holds_pin = pins.get(&join.room).is_some();
    let link = if mode_holds_pin {
        match RelayLink::connect(
            join.addr,
            &join.room,
            &join.token,
            Role::Environment,
            &identity,
            &mut pins,
            PairMode::Reconnect,
        ) {
            Ok(link) => link,
            Err(err) => return (false, Err(err.as_str())),
        }
    } else {
        if claimer.check_open(code).is_err() {
            return (false, Err("code"));
        }
        let link = match RelayLink::connect(
            join.addr,
            &join.room,
            &join.token,
            Role::Environment,
            &identity,
            &mut pins,
            PairMode::Pair(code),
        ) {
            Ok(link) => link,
            Err(err) => return (false, Err(err.as_str())),
        };
        if claimer.claim(code).is_err() {
            let _ = pins.remove(&join.room);
            return (false, Err("code"));
        }
        link
    };
    match serve_relay(link, backend(), stop) {
        Ok(()) => (true, Ok(())),
        Err(err) => (true, Err(err.as_str())),
    }
}

struct StopOnDrop<'a>(&'a AtomicBool);

impl Drop for StopOnDrop<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

fn pause(stop: &AtomicBool, delay: Duration) -> bool {
    let deadline = Instant::now() + delay;
    while Instant::now() < deadline {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        thread::sleep(Duration::from_millis(50));
    }
    !stop.load(Ordering::SeqCst)
}

fn bump_backoff(delay: Duration) -> Duration {
    let next = delay.saturating_mul(2);
    if next > RELAY_BACKOFF_MAX {
        RELAY_BACKOFF_MAX
    } else {
        next
    }
}

impl FileConfig {
    fn empty() -> Self {
        Self {
            bind: None,
            pairing_file: None,
            relay: None,
            relay_room: None,
            relay_token_file: None,
            e2e_base: None,
        }
    }
}

fn parse_args(args: &[String]) -> Result<RawArgs, &'static str> {
    let mut raw = RawArgs {
        bind: None,
        config: None,
        pairing_file: None,
        relay: None,
        relay_room: None,
        relay_token_file: None,
        e2e_base: None,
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
            "--pairing-file" => raw.pairing_file = Some(value),
            "--relay" => raw.relay = Some(value),
            "--relay-room" => raw.relay_room = Some(value),
            "--relay-token-file" => raw.relay_token_file = Some(value),
            "--e2e-base" => raw.e2e_base = Some(value),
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
            "pairing-file" => file.pairing_file = Some(value.to_string()),
            "relay" => file.relay = Some(value.to_string()),
            "relay-room" => file.relay_room = Some(value.to_string()),
            "relay-token-file" => file.relay_token_file = Some(value.to_string()),
            "e2e-base" => file.e2e_base = Some(value.to_string()),
            _ => return Err(INVALID_CONFIG),
        }
    }
    Ok(file)
}

fn first_set(cli: Option<String>, env: Option<&str>, file: Option<String>) -> Option<String> {
    if cli.is_some() {
        cli
    } else if let Some(env) = env {
        Some(env.to_string())
    } else {
        file
    }
}

fn hex_digit(byte: u8) -> Result<u8, &'static str> {
    match byte {
        b'0'..=b'9' => Ok(byte - b'0'),
        b'a'..=b'f' => Ok(byte - b'a' + 10),
        _ => Err(INVALID_CONFIG),
    }
}

fn read_token_file(path: &str) -> Result<RelayToken, &'static str> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return Err(MISSING_RELAY_TOKEN),
    };
    token_from_bytes(&trim_one_newline(bytes))
}

fn token_from_bytes(bytes: &[u8]) -> Result<RelayToken, &'static str> {
    if bytes.is_empty() {
        Err(MISSING_RELAY_TOKEN)
    } else {
        Ok(RelayToken::from_bytes(bytes))
    }
}

fn trim_one_newline(mut bytes: Vec<u8>) -> Vec<u8> {
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    bytes
}

fn trim_env_token(value: &str) -> &[u8] {
    let value = value.strip_suffix('\n').unwrap_or(value);
    value.strip_suffix('\r').unwrap_or(value).as_bytes()
}

fn parse_bind(text: &str) -> Result<SocketAddr, &'static str> {
    match text.trim().parse() {
        Ok(addr) => Ok(addr),
        Err(_) => Err(INVALID_BIND),
    }
}

/// Pairing code file. Unix creates it as mode 0600.
/// On Windows, mode 0600 is a no-op. The per-user profile ACL is the protection.
fn write_pairing_file(path: &Path, bytes: &[u8]) -> Result<(), &'static str> {
    let parent = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let file_name = match path.file_name() {
        Some(name) => name.to_os_string(),
        None => return Err(PAIRING_FILE),
    };
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(&file_name);
    tmp_name.push(".");
    tmp_name.push(std::process::id().to_string());
    tmp_name.push(".");
    tmp_name.push(n.to_string());
    tmp_name.push(".tmp");
    let tmp = parent.join(tmp_name);
    let result = (|| {
        let mut file = open_private(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        publish(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result.map_err(|_| PAIRING_FILE)
}

fn open_private(path: &Path) -> io::Result<File> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600))?;
    }
    Ok(file)
}

#[cfg(unix)]
fn publish(tmp: &Path, dest: &Path) -> io::Result<()> {
    fs::rename(tmp, dest)
}

/// Windows `rename` does not replace an existing file.
#[cfg(not(unix))]
fn publish(tmp: &Path, dest: &Path) -> io::Result<()> {
    if dest.exists() {
        fs::remove_file(dest)?;
    }
    fs::rename(tmp, dest)
}

#[cfg(test)]
mod tests {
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
}
