//! Claude のサインインを `claude setup-token` で受ける。
//!
//! ブラウザで承認すると CLI が長期トークンを表示するので、端末を見せずに
//! PTY から読み取ってアカウントに保存する。ブラウザのコールバックが届かない
//! ときに claude.ai が出すコードは `send_code` で CLI に渡す。

use crate::agent::location::Location;
use crate::terminal::ShellIo;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const TIMEOUT: Duration = Duration::from_secs(15 * 60);
const TAIL_BYTES: usize = 16 * 1024;

#[derive(Default)]
struct State {
    url: Option<String>,
    result: Option<Result<String, String>>,
}

pub struct TokenLogin {
    io: Arc<Mutex<Box<dyn ShellIo + Send>>>,
    state: Arc<Mutex<State>>,
    cancel: Arc<AtomicBool>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl TokenLogin {
    pub fn start(place: &Location) -> Result<Self, String> {
        let command = crate::provider_login::claude_setup_token(place)?;
        Self::start_launch(&command.launch, command.remove_env)
    }

    fn start_launch(launch: &crate::agent::location::LaunchSpec, remove_env: &[&str]) -> Result<Self, String> {
        let mut io = crate::terminal::spawn_command_io(launch, remove_env)?;
        // Wide enough that the token and the URL are never wrapped.
        io.resize(2000, 40)?;
        let login = Self {
            io: Arc::new(Mutex::new(io)),
            state: Arc::default(),
            cancel: Arc::default(),
        };
        let (io, state, cancel) = (login.io.clone(), login.state.clone(), login.cancel.clone());
        std::thread::Builder::new()
            .name("claude-token-login".into())
            .spawn(move || watch(&io, &state, &cancel))
            .map_err(|err| err.to_string())?;
        Ok(login)
    }

    /// The sign-in page, for when the browser did not open by itself.
    pub fn url(&self) -> Option<String> {
        lock(&self.state).url.clone()
    }

    pub fn result(&self) -> Option<Result<String, String>> {
        lock(&self.state).result.clone()
    }

    pub fn send_code(&self, code: &str) -> Result<(), String> {
        let code = code.trim();
        if code.is_empty() {
            return Err("ブラウザに出たコードを貼ってください".into());
        }
        let mut io = lock(&self.io);
        io.write(code.as_bytes())?;
        io.write(b"\r")
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}

impl Drop for TokenLogin {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn watch(io: &Mutex<Box<dyn ShellIo + Send>>, state: &Mutex<State>, cancel: &AtomicBool) {
    let started = Instant::now();
    let mut seen = String::new();
    let outcome = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err("ログインをやめました".into());
        }
        if started.elapsed() > TIMEOUT {
            break Err("ログインが時間内に終わりませんでした".into());
        }
        let (bytes, exited) = {
            let mut io = lock(io);
            let bytes = io.read();
            let exited = io.exit_code().ok().flatten();
            (bytes, exited)
        };
        match bytes {
            Ok(bytes) if !bytes.is_empty() => {
                seen.push_str(&strip_ansi(&String::from_utf8_lossy(&bytes)));
                if seen.len() > TAIL_BYTES * 2 {
                    let cut = seen.len() - TAIL_BYTES;
                    let cut = (cut..seen.len()).find(|i| seen.is_char_boundary(*i)).unwrap_or(0);
                    seen.drain(..cut);
                }
                if let Some(url) = find_url(&seen) {
                    lock(state).url.get_or_insert(url);
                }
                if let Some(token) = find_token(&seen) {
                    break Ok(token);
                }
            }
            Ok(_) => {}
            Err(_) if exited.is_none() => {}
            Err(error) => break Err(error),
        }
        if let Some(code) = exited {
            if let Some(token) = find_token(&seen) {
                break Ok(token);
            }
            let tail: String = seen.lines().rev().map(str::trim).find(|line| !line.is_empty())
                .unwrap_or("").chars().take(200).collect();
            break Err(format!("ログインが終わりました (終了コード {code}) {tail}").trim().to_owned());
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let _ = lock(io).close();
    lock(state).result = Some(outcome);
}

fn strip_ansi(text: &str) -> String {
    // CSI, OSC (terminated by BEL or ST) and lone escapes.
    let re = regex::Regex::new(r"\x1b\[[0-9;?<>=]*[ -/]*[@-~]|\x1b\][^\x07\x1b]*(\x07|\x1b\\)|\x1b[@-_]").unwrap();
    re.replace_all(text, "").replace('\r', "\n")
}

fn find_token(text: &str) -> Option<String> {
    let re = regex::Regex::new(r"sk-ant-oat01-[A-Za-z0-9_\-]{20,}").unwrap();
    re.find_iter(text).last().map(|found| found.as_str().to_owned())
}

fn find_url(text: &str) -> Option<String> {
    let re = regex::Regex::new(r"https://claude\.(ai|com)/oauth/authorize\?[^\s\x07\x1b]+").unwrap();
    re.find(text).map(|found| found.as_str().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_url_and_token_out_of_the_cli_screen() {
        let screen = "\x1b[2K\x1b]8;id=a;https://claude.ai/oauth/authorize?code=true&x=1\x07https://claude.ai/oauth/authorize?code=true&x=1\x1b]8;;\x07\r\n\
            \x1b[32m✓\x1b[0m Long-lived authentication token created successfully!\r\n\
            Your OAuth token (valid for 1 year):\r\n\r\n\x1b[1msk-ant-oat01-AbC_d-123456789012345678901234\x1b[22m\r\n";
        let text = strip_ansi(screen);
        assert_eq!(find_url(&text).as_deref(), Some("https://claude.ai/oauth/authorize?code=true&x=1"));
        assert_eq!(find_token(&text).as_deref(), Some("sk-ant-oat01-AbC_d-123456789012345678901234"));
        assert_eq!(find_token("Paste code here if prompted"), None);
    }

    #[cfg(unix)]
    #[test]
    fn a_fake_cli_that_prints_a_token_finishes_the_login() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("claude");
        std::fs::write(&script, "#!/bin/sh\nread code\necho \"https://claude.ai/oauth/authorize?c=1\"\necho \"sk-ant-oat01-${code}aaaaaaaaaaaaaaaaaaaaaaaa\"\nsleep 5\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let launch = crate::agent::location::LaunchSpec {
            program: script.to_string_lossy().into_owned(), args: vec![], cwd: None, env: vec![],
        };
        let login = TokenLogin::start_launch(&launch, &[]).unwrap();
        login.send_code("XYZ").unwrap();
        let deadline = Instant::now() + Duration::from_secs(10);
        let result = loop {
            if let Some(result) = login.result() { break result; }
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(result.unwrap(), "sk-ant-oat01-XYZaaaaaaaaaaaaaaaaaaaaaaaa");
        assert_eq!(login.url().as_deref(), Some("https://claude.ai/oauth/authorize?c=1"));
    }
}
