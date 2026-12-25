//! Loopback WebSocket server.

#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

use std::env;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

fn main() {
    hisyocode_core::dlog::install_panic_hook();
    let args: Vec<String> = env::args().skip(1).collect();
    if let Some(code) = hisyocode_core::cli::dispatch(&args) {
        std::process::exit(code);
    }
    let stop = install_ctrl_stop();
    if let Err(err) = serve(stop) {
        eprintln!("{err}");
        std::process::exit(2);
    }
}

fn serve(stop: &AtomicBool) -> Result<(), &'static str> {
    let args = args()?;
    if args.as_slice() == ["--desktop-background"] {
        // 端末のシェルの PATH は数秒かかる。待ち受けは待たせず、最初に起動するエージェントだけが待つ。
        std::thread::spawn(hisyocode_core::sys::agent_path);
        hisyocode_core::mcp_selection::remove_stale_configs(&hisyocode_core::sys::home_dir());
        let backend = hisyocode_server::backend::CoreBackend::new();
        return hisyocode_server::launch::run_with_mcp(
            hisyocode_server::launch::Launch::desktop_background(),
            hisyocode_server::pairing::OsIssuer, move || backend.clone(), stop, &mut io::stdout(),
            |_| {}, hisyocode_server::mcp::mcp_auth::Authorization::memory(),
        );
    }
    let bind = env_opt("HISYOCODE_SERVER_BIND")?;
    let pairing_file = env_opt("HISYOCODE_SERVER_PAIRING_FILE")?;
    let relay = env_opt("HISYOCODE_SERVER_RELAY")?;
    let relay_room = env_opt("HISYOCODE_SERVER_RELAY_ROOM")?;
    let relay_token_file = env_opt("HISYOCODE_SERVER_RELAY_TOKEN_FILE")?;
    let relay_token = env_opt("HISYOCODE_SERVER_RELAY_TOKEN")?;
    let e2e_base = env_opt("HISYOCODE_SERVER_E2E_BASE")?;
    let env = hisyocode_server::launch::Env {
        bind: bind.as_deref(),
        pairing_file: pairing_file.as_deref(),
        relay: relay.as_deref(),
        relay_room: relay_room.as_deref(),
        relay_token_file: relay_token_file.as_deref(),
        relay_token: relay_token.as_deref(),
        e2e_base: e2e_base.as_deref(),
    };
    let launch = hisyocode_server::launch::parse(&args, &env)?;
    let mut out = io::stdout();
    let backend = hisyocode_server::backend::CoreBackend::new();
    hisyocode_server::launch::run(
        launch,
        hisyocode_server::pairing::OsIssuer,
        move || backend.clone(),
        stop,
        &mut out,
        |_| {},
    )?;
    let _ = out.flush();
    Ok(())
}

fn args() -> Result<Vec<String>, &'static str> {
    let mut out = Vec::new();
    for arg in env::args_os().skip(1) {
        match arg.to_str() {
            Some(arg) => out.push(arg.to_string()),
            None => return Err("invalid config"),
        }
    }
    Ok(out)
}

fn env_opt(key: &str) -> Result<Option<String>, &'static str> {
    match env::var(key) {
        Ok(value) => Ok(Some(value)),
        Err(env::VarError::NotPresent) => Ok(None),
        Err(env::VarError::NotUnicode(_)) => Err("invalid config"),
    }
}

fn install_ctrl_stop() -> &'static AtomicBool {
    install();
    &STOP
}

#[cfg(unix)]
extern "C" {
    fn signal(signum: i32, handler: *const ()) -> *const ();
}

#[cfg(all(unix, test))]
extern "C" {
    fn raise(signum: i32) -> i32;
}

#[cfg(unix)]
unsafe extern "C" fn on_ctrl(_signum: i32) {
    STOP.store(true, Ordering::SeqCst);
}

#[cfg(unix)]
fn install() {
    // SAFETY: `on_ctrl` only stores an atomic, which is async-signal-safe.
    // POSIX signal numbers: SIGINT is 2, SIGTERM is 15.
    unsafe {
        let _ = signal(2, on_ctrl as *const ());
        let _ = signal(15, on_ctrl as *const ());
    }
}

#[cfg(windows)]
#[link(name = "kernel32")]
extern "system" {
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
}

#[cfg(windows)]
unsafe extern "system" fn on_ctrl(_ctrl_type: u32) -> i32 {
    STOP.store(true, Ordering::SeqCst);
    1
}

#[cfg(windows)]
fn install() {
    // SAFETY: `on_ctrl` only stores an atomic and stays valid for the process lifetime.
    // The handler is registered for console control events, including Ctrl-C.
    unsafe {
        let _ = SetConsoleCtrlHandler(Some(on_ctrl), 1);
    }
}

#[cfg(not(any(unix, windows)))]
fn install() {}

#[cfg(all(unix, test))]
mod tests {
    use crate::{install, on_ctrl, raise, signal, STOP};
    use std::sync::atomic::Ordering;

    #[test]
    fn sigint_sets_the_stop_flag() {
        STOP.store(false, Ordering::SeqCst);
        unsafe {
            let previous_int = signal(2, on_ctrl as *const ());
            let previous_term = signal(15, on_ctrl as *const ());
            signal(2, previous_int);
            signal(15, previous_term);
            install();
            let raised = raise(2);
            signal(2, previous_int);
            signal(15, previous_term);
            assert_eq!(raised, 0);
        }
        assert!(STOP.load(Ordering::SeqCst));
        STOP.store(false, Ordering::SeqCst);
    }
}
