//! 端末バッファと PTY。UI は snapshot を描く。
//! エージェント CLI の TTY（permit）とは別物。

mod links;
mod persist;
mod project;
mod render;
mod shells;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::join_args as windows_command_line;

use std::path::{Path, PathBuf};

use crate::agent::location::HostOs;

pub use links::{find_last_url, find_link, LinkMatch, TerminalLink};
pub use persist::{SavedTerminal, load, persist_path, save};
pub use project::{load_project_scrollback, save_project_scrollback, LinkHit, ProjectDirectory, ProjectTerminal, SearchOptions};
pub use render::{display_lines, TerminalStyle};
pub use alacritty_terminal::term::TermMode as TerminalMode;
pub use alacritty_terminal::term::cell::Flags as TerminalFlags;
pub use alacritty_terminal::vte::ansi::{Color as TerminalColor, CursorShape as TerminalCursorShape, NamedColor as TerminalNamedColor};
pub use shells::{
    default_shell, home_shell, home_shells, set_default_shell, ShellChoice, list_shells, list_shells_on,
};

/// 5000 行 / 8MiB で切る。
pub const MAX_LINES: usize = 5_000;
pub const MAX_BYTES: usize = 8 * 1024 * 1024;
const MAX_POLL_BYTES: usize = 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalSnapshot {
    pub session_id: String,
    pub cwd: Option<PathBuf>,
    pub lines: Vec<String>,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TerminalBuffer {
    lines: Vec<Vec<u8>>,
    current: Vec<u8>,
    bytes: usize,
    truncated: bool,
}

impl TerminalBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_bytes(&mut self, data: &[u8]) {
        for part in data.split_inclusive(|byte| *byte == b'\n') {
            if let Some(line) = part.strip_suffix(b"\n") {
                self.current.extend_from_slice(line);
                self.finish_line();
            } else {
                self.current.extend_from_slice(part);
            }
        }
        self.trim();
    }

    pub fn push_str(&mut self, text: &str) {
        self.push_bytes(text.as_bytes());
    }

    pub fn snapshot(&self, session_id: &str, cwd: Option<PathBuf>) -> TerminalSnapshot {
        let mut lines: Vec<_> = self.lines.iter()
            .map(|line| String::from_utf8_lossy(line).into_owned())
            .collect();
        if !self.current.is_empty() {
            lines.push(String::from_utf8_lossy(&self.current).into_owned());
        }
        TerminalSnapshot {
            session_id: session_id.to_string(),
            cwd,
            lines,
            truncated: self.truncated,
        }
    }

    fn bracketed_paste(&self) -> bool {
        std::iter::once(&self.current).chain(self.lines.iter().rev())
            .find_map(|line| {
                line.windows(8).rev().find_map(|sequence| match sequence {
                    b"\x1b[?2004h" => Some(true),
                    b"\x1b[?2004l" => Some(false),
                    _ => None,
                })
            })
            .unwrap_or(false)
    }

    fn finish_line(&mut self) {
        self.bytes = self.bytes.saturating_add(self.current.len().saturating_add(1));
        self.lines.push(std::mem::take(&mut self.current));
        self.trim();
    }

    fn trim(&mut self) {
        if self.current.len() > MAX_BYTES {
            self.current.drain(..self.current.len() - MAX_BYTES);
            self.truncated = true;
        }
        while self.lines.len() > MAX_LINES || self.bytes + self.current.len() > MAX_BYTES {
            let Some(removed) = self.lines.first() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(removed.len().saturating_add(1));
            self.lines.remove(0);
            self.truncated = true;
        }
    }
}

/// 入出力の差し込み。テストはメモリ実装を使う。実 TTY は必須にしない。
pub trait ShellIo {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String>;
    fn read(&mut self) -> Result<Vec<u8>, String>;
    fn close(&mut self) -> Result<(), String>;
    fn exit_code(&mut self) -> Result<Option<i32>, String> { Ok(None) }
    fn resize(&mut self, _cols: u16, _rows: u16) -> Result<(), String> { Ok(()) }
}

#[derive(Default)]
pub struct MemoryShell {
    pub incoming: Vec<u8>,
    pub written: Vec<u8>,
    pub closed: bool,
}

impl ShellIo for MemoryShell {
    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        if self.closed {
            return Err("closed".into());
        }
        self.written.extend_from_slice(bytes);
        Ok(())
    }

    fn read(&mut self) -> Result<Vec<u8>, String> {
        if self.closed {
            return Err("closed".into());
        }
        Ok(std::mem::take(&mut self.incoming))
    }

    fn close(&mut self) -> Result<(), String> {
        self.closed = true;
        Ok(())
    }
}

pub struct Terminal {
    pub session_id: String,
    pub cwd: Option<PathBuf>,
    pub shell_id: Option<String>,
    pub buffer: TerminalBuffer,
    io: Option<Box<dyn ShellIo + Send>>,
}

impl Terminal {
    pub fn new(session_id: impl Into<String>, cwd: Option<PathBuf>) -> Self {
        Self {
            session_id: session_id.into(),
            cwd,
            shell_id: None,
            buffer: TerminalBuffer::new(),
            io: None,
        }
    }

    pub fn attach(&mut self, io: Box<dyn ShellIo + Send>) {
        self.io = Some(io);
    }

    pub fn feed(&mut self, data: &[u8]) {
        self.buffer.push_bytes(data);
    }

    pub fn write(&mut self, data: &[u8]) -> Result<(), String> {
        if let Some(io) = self.io.as_mut() {
            io.write(data)?;
        }
        Ok(())
    }

    pub fn paste(&mut self, text: &str) -> Result<(), String> {
        if !self.buffer.bracketed_paste() {
            return self.write(text.as_bytes());
        }
        self.write(format!("\x1b[200~{text}\x1b[201~").as_bytes())
    }

    pub fn poll(&mut self) -> Result<(), String> {
        self.poll_changed().map(|_| ())
    }

    pub fn poll_changed(&mut self) -> Result<bool, String> {
        if let Some(io) = self.io.as_mut() {
            let mut read = 0;
            while read < MAX_POLL_BYTES {
                let bytes = io.read()?;
                if bytes.is_empty() {
                    break;
                }
                self.buffer.push_bytes(&bytes);
                read += bytes.len();
            }
            return Ok(read > 0);
        }
        Ok(false)
    }


    pub fn restore_truncated(&mut self, truncated: bool) {
        if truncated {
            self.buffer.truncated = true;
        }
    }

    /// 選択したシェルを起動する。既存のスクロールバックは残す（再接続復元）。
    pub fn start(&mut self, choice: &ShellChoice, host: HostOs) -> Result<(), String> {
        self.close()?;
        let io = spawn_shell(choice, self.cwd.as_deref(), host, &[])?;
        self.shell_id = Some(choice.id.clone());
        self.attach(io);
        Ok(())
    }

    pub fn start_command(
        &mut self,
        id: &str,
        launch: &crate::agent::location::LaunchSpec,
        remove_env: &[&str],
    ) -> Result<(), String> {
        self.close()?;
        #[cfg(unix)]
        let io = unix::UnixPty::spawn_launch(launch, remove_env, false)?;
        #[cfg(windows)]
        let io = windows::WinPty::spawn_launch(launch, remove_env, false)?;
        self.shell_id = Some(id.to_owned());
        self.attach(Box::new(io));
        Ok(())
    }

    pub fn exit_code(&mut self) -> Result<Option<i32>, String> {
        self.io.as_mut().map_or(Ok(None), |io| io.exit_code())
    }

    pub fn running(&self) -> bool {
        self.io.is_some()
    }

    pub fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        if let Some(io) = &mut self.io {
            io.resize(cols, rows)?;
        }
        Ok(())
    }
    pub fn snapshot(&self) -> TerminalSnapshot {
        self.buffer.snapshot(&self.session_id, self.cwd.clone())
    }

    pub fn close(&mut self) -> Result<(), String> {
        if let Some(mut io) = self.io.take() {
            io.close()?;
        }
        Ok(())
    }
}


/// 起動できなかった理由を「何が起きたか＋次の手」と原文に分ける。原文は `\n` の後ろに置く。
/// `shell` が偽なら保存コマンドの起動。
pub(crate) fn spawn_failure(error: &std::io::Error, program: &str, cwd: Option<&Path>, shell: bool) -> String {
    use std::io::ErrorKind;

    let summary = match error.kind() {
        ErrorKind::NotFound if cwd.is_some_and(|cwd| !cwd.is_dir()) => {
            "フォルダが見つかりませんでした。別のフォルダを選んでください"
        }
        ErrorKind::NotFound if shell => "シェルが見つかりませんでした。別のシェルを選んでください",
        ErrorKind::NotFound => "コマンドが見つかりませんでした。設定の「フォルダ」でコマンドを確認してください",
        ErrorKind::PermissionDenied if shell => "シェルを起動できませんでした。実行権限を確認してください",
        ErrorKind::PermissionDenied => "コマンドを起動できませんでした。実行権限を確認してください",
        _ if shell => "シェルを起動できませんでした。もう一度試してください",
        _ => "コマンドを起動できませんでした。もう一度試してください",
    };
    let target = cwd.map_or_else(|| program.to_owned(), |cwd| format!("{program} {}", cwd.display()));
    format!("{summary}\n{error}: {target}")
}

/// シェルを通さず `launch` のコマンドを直接 PTY で動かす。
pub fn spawn_command(launch: &crate::agent::location::LaunchSpec) -> Result<Box<dyn ShellIo + Send>, String> {
    spawn_command_with_env(launch, &[])
}

/// シェルを通さず、指定した環境変数を子プロセスから除いて起動する。
pub fn spawn_command_with_env(
    launch: &crate::agent::location::LaunchSpec,
    remove_env: &[&str],
) -> Result<Box<dyn ShellIo + Send>, String> {
    #[cfg(unix)]
    return Ok(Box::new(unix::UnixPty::spawn_launch(launch, remove_env, false)?));
    #[cfg(windows)]
    return Ok(Box::new(windows::WinPty::spawn_launch(launch, remove_env, false)?));
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (launch, remove_env);
        Err("このホストでは端末を起動できません".into())
    }
}

/// 実 PTY / ConPTY を開く。試験では呼ばず、メモリ実装を attach する。
/// `env` は子プロセスへ足す環境変数。
pub fn spawn_shell(
    choice: &ShellChoice,
    cwd: Option<&Path>,
    host: HostOs,
    env: &[(String, String)],
) -> Result<Box<dyn ShellIo + Send>, String> {
    if let Some(cwd) = cwd {
        let checked = match &choice.location {
            crate::agent::location::Location::Native => Some(cwd.to_path_buf()),
            crate::agent::location::Location::Wsl { distro } if host == HostOs::Windows => {
                crate::agent::location::windows_view(&cwd.to_string_lossy(), distro).ok().map(Into::into)
            }
            crate::agent::location::Location::Wsl { .. } => None,
        };
        let missing = checked.as_deref().and_then(|path: &Path| match std::fs::metadata(path) {
            Err(error) => Some(error),
            Ok(meta) if !meta.is_dir() => Some(std::io::Error::new(std::io::ErrorKind::NotFound, "Not a directory")),
            Ok(_) => None,
        });
        if let Some(error) = missing {
            return Err(spawn_failure(&error, &choice.program, Some(cwd), true));
        }
    }
    match (host, &choice.location) {
        #[cfg(unix)]
        (HostOs::Unix, crate::agent::location::Location::Native) => {
            Ok(Box::new(unix::UnixPty::spawn(choice, cwd, env)?))
        }
        #[cfg(unix)]
        (HostOs::Unix, crate::agent::location::Location::Wsl { .. }) => {
            Err("このホストでは WSL を起動できません".into())
        }
        #[cfg(windows)]
        (HostOs::Windows, _) => Ok(Box::new(windows::WinPty::spawn(choice, cwd, env)?)),
        #[cfg(windows)]
        (HostOs::Unix, _) => Err("このホストではそのシェルを起動できません".into()),
        #[cfg(not(any(unix, windows)))]
        _ => {
            let _ = env;
            Err("このホストでは端末を起動できません".into())
        }
        #[cfg(all(unix, not(windows)))]
        (HostOs::Windows, _) => Err("このホストではそのシェルを起動できません".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spawn_failures_say_what_happened_and_keep_the_original_after_a_newline() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("hisyocode-no-such-folder");
        let original = std::fs::metadata(&missing).unwrap_err();
        let program = if cfg!(windows) { "cmd.exe" } else { "/bin/sh" };
        let choice = ShellChoice {
            id: program.into(),
            label: program.into(),
            program: program.into(),
            args: Vec::new(),
            location: crate::agent::location::Location::Native,
        };
        let error = spawn_shell(&choice, Some(&missing), HostOs::current(), &[]).err().unwrap();
        let (summary, detail) = error.split_once('\n').unwrap();
        assert_eq!(summary, "フォルダが見つかりませんでした。別のフォルダを選んでください");
        assert_eq!(detail, format!("{original}: {program} {}", missing.display()));
        let denied = spawn_failure(&std::io::ErrorKind::PermissionDenied.into(), "/bin/x", None, true);
        let command = spawn_failure(&std::io::ErrorKind::NotFound.into(), "pnpm", None, false);
        assert!(command.starts_with("コマンドが見つかりませんでした。設定の「フォルダ」でコマンドを確認してください\n"));
        assert!(denied.starts_with("シェルを起動できませんでした。実行権限を確認してください\n"));
    }

    #[test]
    fn buffer_caps_lines_and_keeps_the_tail() {
        let mut buf = TerminalBuffer::new();
        for i in 0..(MAX_LINES + 3) {
            buf.push_str(&format!("L{i}\n"));
        }
        let snap = buf.snapshot("s", None);
        assert!(snap.truncated);
        assert_eq!(snap.lines.len(), MAX_LINES);
        assert_eq!(snap.lines[0], format!("L{}", 3));
        assert_eq!(snap.lines.last().unwrap(), &format!("L{}", MAX_LINES + 2));
    }

    #[test]
    fn memory_shell_round_trips_through_the_terminal() {
        let cwd = PathBuf::from("example");
        let mut term = Terminal::new("s", Some(cwd.clone()));
        let mut shell = MemoryShell::default();
        shell.incoming.extend_from_slice(b"hello\n");
        term.attach(Box::new(shell));
        term.poll().unwrap();
        term.write(b"ls\n").unwrap();
        let snap = term.snapshot();
        assert_eq!(snap.lines, vec!["hello"]);
        assert_eq!(snap.session_id, "s");
        assert_eq!(snap.cwd.as_ref(), Some(&cwd));
    }

    #[cfg(unix)]
    #[test]
    fn unix_pty_resizes_echoes_and_closes() {
        use crate::agent::location::Location;
        use std::time::{Duration, Instant};

        let sh = "/bin/sh";
        if !Path::new(sh).try_exists().expect("check /bin/sh") {
            return;
        }
        let choice = ShellChoice {
            id: "sh".into(),
            label: "sh".into(),
            program: sh.into(),
            args: vec![
                "-c".into(),
                "read -r line && stty size && printf 'received <%s>\\n' \"$line\" || exit 1; exit 7".into(),
            ],
            location: Location::Native,
        };
        let mut term = Terminal::new("pty-test", None);
        term.start(&choice, HostOs::Unix)
            .expect("start /bin/sh in Unix PTY");
        term.resize(96, 18).unwrap();
        term.write(b"pty input\n").unwrap();
        let has_line = |snapshot: &TerminalSnapshot, expected: &str| {
            snapshot.lines.iter().any(|line| line.trim_end_matches('\r') == expected)
        };
        let deadline = Instant::now() + Duration::from_secs(2);
        let (snapshot, exit) = loop {
            term.poll().unwrap();
            let snapshot = term.snapshot();
            let exit = term.exit_code().unwrap();
            if (exit.is_some() && has_line(&snapshot, "received <pty input>"))
                || Instant::now() >= deadline
            {
                break (snapshot, exit);
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        assert_eq!(exit, Some(7), "{:?}", snapshot.lines);
        assert!(has_line(&snapshot, "18 96"), "{:?}", snapshot.lines);
        assert!(has_line(&snapshot, "received <pty input>"), "{:?}", snapshot.lines);
        term.close().unwrap();
        assert!(!term.running());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_unix_pty_runs_in_utf8_path_and_reports_exit_code() {
        use crate::agent::location::Location;

        let temp = tempfile::tempdir().unwrap();
        let cwd = temp.path().join("日本語 space");
        std::fs::create_dir(&cwd).unwrap();
        let choice = ShellChoice {
            id: "sh".into(),
            label: "sh".into(),
            program: "/bin/sh".into(),
            args: vec![
                "-c".into(),
                "test -t 0 && test -t 1 || exit 21; pwd; printf 'PTY日本語\\n'; read -r line; stty size; exit 7".into(),
            ],
            location: Location::Native,
        };
        let mut term = Terminal::new("macos-pty-test", Some(cwd.clone()));
        term.start(&choice, HostOs::Unix).unwrap();
        term.resize(111, 31).unwrap();
        term.write(b"go\n").unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut body = String::new();
        let mut exit_code = None;
        while std::time::Instant::now() < deadline {
            term.poll().unwrap();
            body = term.snapshot().lines.join("\n");
            exit_code = term.exit_code().unwrap();
            if exit_code.is_some() && body.contains("PTY日本語") && body.contains("31 111") {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }

        assert!(body.contains(cwd.to_str().unwrap()), "{body}");
        assert!(body.contains("PTY日本語"), "{body}");
        assert!(body.contains("31 111"), "{body}");
        assert_eq!(exit_code, Some(7));
    }
}
