//! 端末と PTY。UI は `ProjectTerminal` を描く。
//! エージェント CLI の TTY（permit）とは別物。

mod links;
mod project;
mod render;
mod shells;

#[cfg(unix)]
mod unix;
#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub(crate) use windows::join_args as windows_command_line;

use std::path::Path;

use crate::agent::location::HostOs;

pub use links::{find_last_url, find_link, LinkMatch, TerminalLink};
pub use project::{load_project_scrollback, save_project_scrollback, LinkHit, ProjectDirectory, ProjectTerminal, SearchOptions};
pub use alacritty_terminal::term::TermMode as TerminalMode;
pub use alacritty_terminal::term::cell::Flags as TerminalFlags;
pub use alacritty_terminal::vte::ansi::{Color as TerminalColor, CursorShape as TerminalCursorShape, NamedColor as TerminalNamedColor};
pub use shells::{
    default_shell, home_shell, home_shells, set_default_shell, ShellChoice, list_shells, list_shells_on,
};

/// 5000 行で切る。
pub const MAX_LINES: usize = 5_000;
const MAX_POLL_BYTES: usize = 1024 * 1024;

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
        let mut term = spawn_shell(&choice, None, HostOs::Unix, &[])
            .expect("start /bin/sh in Unix PTY");
        term.resize(96, 18).unwrap();
        term.write(b"pty input\n").unwrap();
        let mut output = Vec::new();
        let has_line = |output: &[u8], expected: &str| String::from_utf8_lossy(output).lines().any(|line| line == expected);
        let deadline = Instant::now() + Duration::from_secs(2);
        let exit = loop {
            output.extend(term.read().unwrap());
            let exit = term.exit_code().unwrap();
            if (exit.is_some() && has_line(&output, "received <pty input>")) || Instant::now() >= deadline {
                break exit;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let text = String::from_utf8_lossy(&output);
        assert_eq!(exit, Some(7), "{text}");
        assert!(has_line(&output, "18 96"), "{text}");
        assert!(has_line(&output, "received <pty input>"), "{text}");
        term.close().unwrap();
        assert!(term.read().is_err());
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
        let mut term = spawn_shell(&choice, Some(&cwd), HostOs::Unix, &[]).unwrap();
        term.resize(111, 31).unwrap();
        term.write(b"go\n").unwrap();

        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut output = Vec::new();
        let mut body = String::new();
        let mut exit_code = None;
        while std::time::Instant::now() < deadline {
            output.extend(term.read().unwrap());
            body = String::from_utf8_lossy(&output).into_owned();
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
