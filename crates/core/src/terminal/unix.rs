//! Unix PTY。試験は必須にしない。プロセスは Drop / close で止める。

#![cfg(unix)]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::Path;
use std::process::{Child, Stdio};

use crate::agent::location::{self, LaunchSpec};
use super::ShellIo;
use super::shells::ShellChoice;

pub struct UnixPty {
    master: Option<File>,
    child: Option<Child>,
    exit_code: Option<i32>,
}

impl UnixPty {
    pub fn spawn(choice: &ShellChoice, cwd: Option<&Path>, env: &[(String, String)]) -> Result<Self, String> {
        let launch = LaunchSpec {
            program: choice.program.clone(),
            args: choice.args.clone(),
            cwd: cwd.map(Path::to_path_buf),
            env: env.to_vec(),
        };
        Self::spawn_launch(&launch, &[], true)
    }

    pub(super) fn spawn_launch(launch: &LaunchSpec, remove_env: &[&str], shell: bool) -> Result<Self, String> {
        let (master_fd, slave_fd) = open_pty()?;
        let master = unsafe { File::from_raw_fd(master_fd) };
        let slave = unsafe { File::from_raw_fd(slave_fd) };
        set_nonblock(master_fd)?;
        set_size(master_fd, 80, 24)?;
        let slave_in = slave.try_clone().map_err(|err| err.to_string())?;
        let slave_out = slave.try_clone().map_err(|err| err.to_string())?;
        let mut command = crate::sys::cmd(&launch.program);
        for key in remove_env {
            command.env_remove(key);
        }
        location::apply_to_command(launch, &mut command);
        command
            .stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave));
        if std::env::var_os("TERM").is_none_or(|term| term == "dumb") {
            command.env("TERM", "xterm-256color");
        }
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    // stdin はまだ slave に付いているとは限らないので、制御端末の設定に失敗しても続行する。
                }
                Ok(())
            });
        }
        let child = command.spawn()
            .map_err(|err| super::spawn_failure(&err, &launch.program, launch.cwd.as_deref(), shell))?;
        Ok(Self {
            master: Some(master),
            child: Some(child),
            exit_code: None,
        })
    }
}

impl ShellIo for UnixPty {
    fn resize(&mut self, cols: u16, rows: u16) -> Result<(), String> {
        let master = self.master.as_ref().ok_or("closed")?;
        set_size(master.as_raw_fd(), cols, rows)
    }

    fn write(&mut self, bytes: &[u8]) -> Result<(), String> {
        let master = self.master.as_mut().ok_or("closed")?;
        let mut written = 0;
        let fd = master.as_raw_fd();
        while written < bytes.len() {
            match master.write(&bytes[written..]) {
                Ok(0) => return Err("pty write returned 0".into()),
                Ok(n) => written += n,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let rc = unsafe { libc::poll(&mut pfd, 1, 50) };
                    if rc < 0 {
                        let os_err = std::io::Error::last_os_error();
                        if os_err.kind() == std::io::ErrorKind::Interrupted {
                            continue;
                        }
                        return Err(os_err.to_string());
                    }
                }
                Err(err) => return Err(err.to_string()),
            }
        }
        Ok(())
    }

    fn read(&mut self) -> Result<Vec<u8>, String> {
        let master = self.master.as_mut().ok_or("closed")?;
        let mut buf = [0u8; 4096];
        match master.read(&mut buf) {
            Ok(0) => Ok(Vec::new()),
            Ok(n) => Ok(buf[..n].to_vec()),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(Vec::new()),
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => Ok(Vec::new()),
            Err(err) if err.raw_os_error() == Some(libc::EIO) => {
                // Linux PTYs report normal slave closure as EIO.
                self.exit_code()?;
                Ok(Vec::new())
            }
            Err(err) => Err(err.to_string()),
        }
    }

    fn exit_code(&mut self) -> Result<Option<i32>, String> {
        if let Some(child) = &mut self.child {
            if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
                self.exit_code = status.code().or_else(|| status.signal().map(|signal| 128 + signal));
                self.child = None;
            }
        }
        Ok(self.exit_code)
    }

    fn close(&mut self) -> Result<(), String> {
        let Some(master) = self.master.take() else {
            return Ok(());
        };
        if let Some(mut child) = self.child.take() {
            let pid = child.id() as libc::pid_t;
            if pid > 0 {
                unsafe {
                    libc::kill(-pid, libc::SIGHUP);
                }
            }
            let _ = child.kill();
            // macOS can hold the child in exit until the PTY output is drained or the master closes.
            drop(master);
            let _ = child.wait();
        }
        Ok(())
    }
}

impl Drop for UnixPty {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn set_cloexec(fd: RawFd) {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD, 0) };
    if flags >= 0 {
        let _ = unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) };
    }
}

fn open_pty() -> Result<(RawFd, RawFd), String> {
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    if master < 0 {
        return Err("pty を開けません".into());
    }
    set_cloexec(master);
    if unsafe { libc::grantpt(master) } != 0 || unsafe { libc::unlockpt(master) } != 0 {
        let _ = unsafe { libc::close(master) };
        return Err("pty を初期化できません".into());
    }
    let Some(path) = pty_name(master) else {
        let _ = unsafe { libc::close(master) };
        return Err("pty 名が取れません".into());
    };
    let slave = unsafe { libc::open(path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC) };
    if slave < 0 {
        let _ = unsafe { libc::close(master) };
        return Err("pty を開けません".into());
    }
    set_cloexec(slave);
    Ok((master, slave))
}

#[cfg(not(target_vendor = "apple"))]
fn pty_name(master: RawFd) -> Option<std::ffi::CString> {
    let mut name = [0u8; 128];
    let rc = unsafe { libc::ptsname_r(master, name.as_mut_ptr() as *mut libc::c_char, name.len()) };
    if rc != 0 {
        return None;
    }
    let end = name.iter().position(|b| *b == 0).unwrap_or(name.len());
    std::ffi::CString::new(&name[..end]).ok()
}

/// macOS の libc には `ptsname_r` が無い。`ptsname` は静的領域を返すので、ロックしてすぐ写す。
#[cfg(target_vendor = "apple")]
fn pty_name(master: RawFd) -> Option<std::ffi::CString> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|err| err.into_inner());
    let raw = unsafe { libc::ptsname(master) };
    if raw.is_null() {
        return None;
    }
    Some(unsafe { std::ffi::CStr::from_ptr(raw) }.to_owned())
}

fn set_size(fd: RawFd, cols: u16, rows: u16) -> Result<(), String> {
    let size = libc::winsize { ws_row: rows, ws_col: cols, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::ioctl(fd, libc::TIOCSWINSZ, &size) } < 0 {
        return Err(std::io::Error::last_os_error().to_string());
    }
    Ok(())
}

fn set_nonblock(fd: RawFd) -> Result<(), String> {
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags < 0 {
        return Err("pty を設定できません".into());
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err("pty を設定できません".into());
    }
    Ok(())
}

