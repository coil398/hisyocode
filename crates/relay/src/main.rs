//! Self-hosted relay with end-to-end encryption.

#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

use std::env;
use std::sync::atomic::{AtomicBool, Ordering};

static STOP: AtomicBool = AtomicBool::new(false);

fn main() {
    let stop = install_ctrl_stop();
    if let Err(err) = listen(stop) {
        eprintln!("{err}");
        std::process::exit(2);
    }
}

fn listen(stop: &AtomicBool) -> Result<(), &'static str> {
    let args = args()?;
    let env_bind = env_opt("HISYOCODE_RELAY_BIND")?;
    let env_digests = env_opt("HISYOCODE_RELAY_DIGESTS")?;
    let launch = hisyocode_relay::parse_launch(&args, env_bind.as_deref(), env_digests.as_deref())?;
    let running = hisyocode_relay::start(launch)?;
    println!("listening {}", running.local_addr());
    running.run(stop);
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
    use super::{install, on_ctrl, raise, signal, STOP};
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
