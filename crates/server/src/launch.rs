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

/// Rate limit for repeating unchanged `desktop_background.shutdown_deferred` logs.
const SHUTDOWN_DEFERRED_LOG_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
struct DeferredLog {
    last: Option<(String, Instant)>,
}

impl DeferredLog {
    fn should_log(&mut self, blockers: &str, now: Instant) -> bool {
        // 受付中の要求の数は毎秒のように変わるので、待っている相手が同じなら同じ内容とみなす。
        let blockers = match blockers.split_once(' ') {
            Some((requests, work)) if requests.starts_with("requests=") => work,
            _ => blockers,
        };
        let log = match &self.last {
            Some((prev, at)) => {
                prev != blockers || now.saturating_duration_since(*at) >= SHUTDOWN_DEFERRED_LOG_INTERVAL
            }
            None => true,
        };
        if log {
            self.last = Some((blockers.to_owned(), now));
        }
        log
    }
}

struct DesktopPublication {
    home: PathBuf,
    keep_until_exit: bool,
}
impl Drop for DesktopPublication {
    fn drop(&mut self) {
        if !self.keep_until_exit {
            hisyocode_core::text::links::unpublish_background_remote(&self.home);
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
        crate::mcp::mcp_auth::Authorization::persisted(&hisyocode_core::sys::home_dir()))
}

pub fn run_with_mcp<I, B, W, F>(
    launch: Launch,
    issuer: I,
    backend: F,
    stop: &AtomicBool,
    out: &mut W,
    on_listen: impl FnOnce(&ws::Server<I, B>),
    mcp_auth: crate::mcp::mcp_auth::Authorization,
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
        if hisyocode_core::remote::resident::desktop_generation(&home).as_deref() != Some(generation.as_str()) {
            return Err("desktop background is not enabled");
        }
        Some((home, generation))
    } else {
        None
    };
    let clock: Arc<dyn Fn() -> SystemTime + Send + Sync> = Arc::new(SystemTime::now);
    let background_link = if desktop_background {
        Some(hisyocode_core::text::links::background_credential().map_err(|_| "could not issue desktop credentials")?)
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
            if let Err(error) = hisyocode_core::text::links::publish_background_remote(&home, server.local_addr(), secret) {
                hisyocode_core::dlog::err("server.desktop_background", &error);
                return Err("could not publish the desktop background connection");
            }
            Some(DesktopPublication { home, keep_until_exit: false })
        }
        None => None,
    };
    let claimer = server.relay_claimer();
    #[cfg(not(target_os = "macos"))]
    let generation_removed = AtomicBool::new(false);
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
        let activities = std::sync::Arc::new(std::sync::Mutex::new(crate::phone::phone_push::ActivityStates::new()));
        let push_activities = activities.clone();
        scope.spawn(move || {
            let mut push = crate::phone::phone_push::Sender::default();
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
            #[cfg(not(target_os = "macos"))]
            let generation_removed = &generation_removed;
            move || {
                while !stop.load(Ordering::Relaxed) {
                    #[cfg(not(target_os = "macos"))]
                    if let Some((home, generation)) = &desktop_generation {
                        if hisyocode_core::remote::resident::desktop_generation(home).as_ref() != Some(generation) {
                            hisyocode_core::dlog::kv("desktop_background.generation_removed", &[
                                ("expected", generation.as_str()),
                            ]);
                            generation_removed.store(true, Ordering::SeqCst);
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
        let mut deferred_log = DeferredLog::default();
        while !stop.load(Ordering::SeqCst) {
            match server.check_desktop_shutdown() {
                ws::DesktopShutdownCheck::Ready => {
                    hisyocode_core::dlog::kv("desktop_background.stopping_for_update", &[]);
                    if let Some(publication) = &mut background {
                        // Discovery validates the process identity. Keep the publication
                        // visible until the process (including the backend) has exited.
                        publication.keep_until_exit = true;
                    }
                    stop.store(true, Ordering::SeqCst);
                    break;
                }
                ws::DesktopShutdownCheck::Deferred(blockers) => {
                    if deferred_log.should_log(&blockers, Instant::now()) {
                        hisyocode_core::dlog::kv(
                            "desktop_background.shutdown_deferred",
                            &[("blockers", &blockers)],
                        );
                    }
                }
                ws::DesktopShutdownCheck::NotRequested => {}
            }
            thread::sleep(Duration::from_millis(50));
        }
        phone.thread().unpark();
    });
    #[cfg(not(target_os = "macos"))]
    if desktop_background && generation_removed.load(Ordering::SeqCst) {
        server.shutdown_owned_supervisor();
    }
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
mod tests;

#[cfg(test)]
mod deferred_log_tests {
    use super::*;

    #[test]
    fn logs_on_first_change_and_after_interval() {
        let mut log = DeferredLog::default();
        let t0 = Instant::now();
        assert!(log.should_log("requests=1", t0));
        assert!(!log.should_log("requests=1", t0 + Duration::from_secs(10)));
        assert!(!log.should_log("requests=1", t0 + Duration::from_secs(59)));
        assert!(log.should_log("running=1(t1:Running)", t0 + Duration::from_secs(20)));
        assert!(!log.should_log("running=1(t1:Running)", t0 + Duration::from_secs(79)));
        assert!(log.should_log("running=1(t1:Running)", t0 + Duration::from_secs(80)));
        assert!(!log.should_log("requests=1 running=1(t1:Running)", t0 + Duration::from_secs(81)));
        assert!(!log.should_log("requests=2 running=1(t1:Running)", t0 + Duration::from_secs(82)));
        assert!(log.should_log("requests=1 running=1(t2:Running)", t0 + Duration::from_secs(83)));
    }
}
