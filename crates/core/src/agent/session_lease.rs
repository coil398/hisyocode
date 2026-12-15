//! Ownership of a provider conversation, independent of the app's thread ID.

use std::collections::HashSet;
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};
#[cfg(unix)]
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{location::Location, AgentError};

// Keys include the provider and location, as does the on-disk lease.
static CHECKED_WSL_SESSIONS: LazyLock<Mutex<HashSet<PathBuf>>> =
    LazyLock::new(|| Mutex::new(HashSet::new()));

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct ProcessIdentity {
    pub pid: u32,
    pub started: String,
}

pub(super) struct SessionLease {
    id: String,
    record: PathBuf,
    /// 別のアプリが同じ会話を持っているときは None。送信は止めず、相手のプロセスにも触らない。
    lock: Option<File>,
    wsl_claude: bool,
}

impl SessionLease {
    pub fn acquire(
        provider: &str,
        location: &Location,
        id: &str,
        resume: bool,
    ) -> Result<Self, AgentError> {
        let dir = crate::sys::home_dir().join(".hisyocode/agent-processes");
        Self::acquire_in(&dir, provider, location, id, resume)
    }

    pub(super) fn acquire_in(
        dir: &Path,
        provider: &str,
        location: &Location,
        id: &str,
        resume: bool,
    ) -> Result<Self, AgentError> {
        fs::create_dir_all(dir).map_err(io_error)?;
        let place = match location {
            Location::Native => "native".into(),
            Location::Wsl { distro } => format!("wsl:{}", distro.to_ascii_lowercase()),
        };
        let key = format!(
            "{:x}",
            Sha256::digest(serde_json::to_vec(&(&place, provider, id)).map_err(io_error)?)
        );
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(format!("{key}.lease")))
            .map_err(io_error)?;
        let record = dir.join(format!("{key}.json"));
        let wsl_claude = provider == "claude" && matches!(location, Location::Wsl { .. });
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                let saved = read_identity(&record).ok().flatten();
                log(
                    "agent.resume.guard",
                    id,
                    &place,
                    saved.map(|process| process.pid),
                    "shared",
                );
                return Ok(Self {
                    id: id.into(),
                    record,
                    lock: None,
                    wsl_claude,
                });
            }
            Err(TryLockError::Error(error)) => return Err(io_error(error)),
        }
        let saved = read_identity(&record)?;
        let check_legacy = wsl_claude && resume && (saved.is_some()
            || !CHECKED_WSL_SESSIONS.lock().unwrap_or_else(|err| err.into_inner()).contains(&record));
        let legacy = check_legacy.then_some(id);
        let result = match location {
            Location::Native => saved
                .as_ref()
                .map(reap_native)
                .transpose()
                .map(|killed| (killed.unwrap_or(false), None))
                .map_err(io_error),
            Location::Wsl { distro } if saved.is_some() || legacy.is_some() => {
                reap_wsl(distro, saved.as_ref(), legacy)
            }
            Location::Wsl { .. } => Ok((false, None)),
        };
        let (killed, busy) = match result {
            Ok(result) => result,
            Err(error) => {
                log(
                    "agent.resume.guard",
                    id,
                    &place,
                    saved.as_ref().map(|process| process.pid),
                    "blocked",
                );
                return Err(error);
            }
        };
        let pid = saved.as_ref().map(|process| process.pid);
        let state = if killed {
            "killed"
        } else if pid.is_some() {
            "gone"
        } else {
            "available"
        };
        if resume || pid.is_some() {
            log(
                "agent.resume.guard",
                id,
                &place,
                busy.or(pid),
                if busy.is_some() { "shared" } else { state },
            );
        }
        if killed {
            log("agent.orphan.killed", id, &place, pid, state);
        }
        let lease = Self {
            id: id.into(),
            record,
            lock: Some(lock),
            wsl_claude: wsl_claude && busy.is_none(),
        };
        if legacy.is_some() && busy.is_none() {
            lease.finish_reaped().map_err(io_error)?;
        } else {
            if busy.is_some() {
                CHECKED_WSL_SESSIONS.lock().unwrap_or_else(|err| err.into_inner()).remove(&lease.record);
            }
            if saved.is_some() {
                lease.clear_record().map_err(io_error)?;
            }
        }
        Ok(lease)
    }

    /// Clear a checked WSL Claude lease while it is still exclusively held.
    /// The process owner may also call this once guest exit is confirmed.
    pub(super) fn finish_reaped(&self) -> io::Result<()> {
        if self.wsl_claude && self.lock.is_some() {
            self.clear_record()?;
            CHECKED_WSL_SESSIONS.lock().unwrap_or_else(|err| err.into_inner())
                .insert(self.record.clone());
        }
        Ok(())
    }

    fn clear_record(&self) -> io::Result<()> {
        match fs::remove_file(&self.record) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            result => result,
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn publish(&self, process: &ProcessIdentity) -> Result<(), AgentError> {
        if self.lock.is_none() {
            return Ok(());
        }
        // Publish as one rename. An interrupted write cannot leave an unreadable lease.
        let mut file =
            tempfile::NamedTempFile::new_in(self.record.parent().unwrap()).map_err(io_error)?;
        serde_json::to_writer(&mut file, process).map_err(io_error)?;
        file.flush().map_err(io_error)?;
        file.persist(&self.record).map_err(io_error)?;
        Ok(())
    }
}

impl Drop for SessionLease {
    fn drop(&mut self) {
        // A concurrent Unix fork can briefly hold a copy until exec closes it.
        if let Some(lock) = &self.lock {
            let _ = lock.unlock();
        }
    }
}

fn read_identity(path: &std::path::Path) -> Result<Option<ProcessIdentity>, AgentError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    let process: ProcessIdentity = serde_json::from_slice(&bytes).map_err(io_error)?;
    if !(2..=i32::MAX as u32).contains(&process.pid) || process.started.is_empty() {
        return Err(io_error("エージェントのプロセス情報が無効"));
    }
    Ok(Some(process))
}

fn log(event: &str, id: &str, location: &str, pid: Option<u32>, result: &str) {
    let pid = pid.map(|pid| pid.to_string()).unwrap_or_else(|| "-".into());
    crate::dlog::kv(
        event,
        &[
            ("thread", id),
            ("pid", &pid),
            ("location", location),
            ("result", result),
        ],
    );
}

fn reap_wsl_args(distro: &str, process: Option<&ProcessIdentity>, legacy: Option<&str>) -> Vec<String> {
    reap_wsl_args_with(include_str!("reap_agent.bash"), distro, process, legacy)
}

fn reap_wsl_args_with(
    script: &str,
    distro: &str,
    process: Option<&ProcessIdentity>,
    legacy: Option<&str>,
) -> Vec<String> {
    vec![
        "-d".into(),
        distro.into(),
        "--exec".into(),
        "bash".into(),
        "-c".into(),
        super::location::bash_script(script),
        "hisyocode-reap-agent".into(),
        process
            .map(|process| process.pid.to_string())
            .unwrap_or_default(),
        process
            .map(|process| process.started.clone())
            .unwrap_or_default(),
        legacy.unwrap_or_default().into(),
    ]
}

#[cfg(test)]
mod reap_args_tests {
    use super::*;

    #[test]
    fn reap_wsl_args_have_no_cr() {
        let process = ProcessIdentity { pid: 7, started: "1:2".into() };
        let crlf = include_str!("reap_agent.bash").replace('\n', "\r\n");
        let args = reap_wsl_args_with(&crlf, "Ubuntu", Some(&process), Some("legacy"));
        assert!(args.iter().all(|arg| !arg.contains('\r')));
        assert_eq!(args[5], include_str!("reap_agent.bash"));
        assert_eq!(&args[6..], ["hisyocode-reap-agent", "7", "1:2", "legacy"]);
        let args = reap_wsl_args("Ubuntu", None, None);
        assert!(args.iter().all(|arg| !arg.contains('\r')));
        assert!(!include_str!("reap_agent.bash").contains('\r'));
    }

    #[test]
    fn shared_wsl_lease_cannot_clear_the_owner_record() {
        let dir = tempfile::tempdir().unwrap();
        let place = Location::Wsl { distro: "test".into() };
        let owner = SessionLease::acquire_in(dir.path(), "claude", &place, "session", false).unwrap();
        owner.publish(&ProcessIdentity { pid: 7, started: "1:2".into() }).unwrap();
        let shared = SessionLease::acquire_in(dir.path(), "claude", &place, "session", true).unwrap();
        shared.finish_reaped().unwrap();
        assert_eq!(read_identity(&owner.record).unwrap().unwrap().pid, 7);
        owner.finish_reaped().unwrap();
        assert!(read_identity(&owner.record).unwrap().is_none());
    }
}

fn reap_wsl(
    distro: &str,
    process: Option<&ProcessIdentity>,
    legacy: Option<&str>,
) -> Result<(bool, Option<u32>), AgentError> {
    use super::location::{capture_wsl, decode_wsl_text, validate_distro};
    validate_distro(distro).map_err(io_error)?;
    let output = capture_wsl(&reap_wsl_args(distro, process, legacy))
    .map_err(io_error)?;
    let output = decode_wsl_text(&output);
    let mut lines = output.lines();
    let invalid = || io_error("WSL のプロセス確認に失敗");
    let killed = if let Some(process) = process {
        match lines.next().and_then(|line| line.split_once(' ')) {
            Some((state @ ("gone" | "killed"), pid)) if pid.parse::<u32>() == Ok(process.pid) => {
                state == "killed"
            }
            _ => return Err(invalid()),
        }
    } else {
        false
    };
    let busy = match lines.next() {
        None => None,
        Some(line) if legacy.is_some() => {
            let ("busy", pid) = line.split_once(' ').ok_or_else(invalid)? else {
                return Err(invalid());
            };
            Some(pid.parse::<u32>().map_err(io_error)?)
        }
        Some(_) => return Err(invalid()),
    };
    if lines.next().is_some() {
        return Err(invalid());
    }
    Ok((killed, busy))
}

#[cfg(target_os = "linux")]
fn linux_start(stat: &str, boot: &str) -> Option<String> {
    let mut fields = stat.rsplit_once(") ")?.1.split_whitespace();
    if fields.next()? == "Z" {
        return None;
    }
    Some(format!("{boot}:{}", fields.nth(18)?))
}

#[cfg(target_os = "linux")]
pub(crate) fn native_start(pid: u32) -> io::Result<Option<String>> {
    let stat = match fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let boot = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    Ok(linux_start(&stat, boot.trim()))
}

#[cfg(target_os = "macos")]
pub(crate) fn native_start(pid: u32) -> io::Result<Option<String>> {
    let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let read = unsafe {
        libc::proc_pidinfo(
            pid as i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let info = unsafe { info.assume_init() };
    Ok((info.pbi_status != libc::SZOMB)
        .then(|| format!("{}:{}", info.pbi_start_tvsec, info.pbi_start_tvusec)))
}

#[cfg(unix)]
fn reap_native(process: &ProcessIdentity) -> io::Result<bool> {
    let matches =
        || Ok::<bool, io::Error>(native_start(process.pid)?.as_ref() == Some(&process.started));
    if !matches()? {
        return Ok(false);
    }
    if unsafe { libc::kill(process.pid as i32, libc::SIGTERM) } != 0 {
        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(libc::ESRCH) {
            return Err(error);
        }
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while matches()? {
        if Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    if matches()? {
        // A monitor started with SIGTERM blocked never runs its trap. Once its
        // child dies, its wait returns and it cleans up the agent's group itself.
        crate::sys::cmd("pkill")
            .args(["-KILL", "-P", &process.pid.to_string()])
            .status()?;
        let deadline = Instant::now() + Duration::from_secs(3);
        while matches()? {
            if Instant::now() >= deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "エージェントが実行中",
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(true)
}

#[cfg(windows)]
fn reap_native(process: &ProcessIdentity) -> io::Result<bool> {
    super::windows_job::reap(process)
}

fn io_error(error: impl std::fmt::Display) -> AgentError {
    AgentError::Io {
        message: error.to_string(),
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn linux_identity_handles_names_with_parentheses_and_ignores_zombies() {
        let identity = native_start(std::process::id()).unwrap().unwrap();
        let boot = identity.split_once(':').unwrap().0;
        let stat = fs::read_to_string("/proc/self/stat").unwrap();
        let (_, fields) = stat.rsplit_once(") ").unwrap();
        assert_eq!(
            linux_start(&format!("12 (weird) name) {fields}"), boot),
            Some(identity.clone())
        );
        assert_eq!(
            linux_start(&format!("12 (weird) name) Z{}", &fields[1..]), boot),
            None
        );
    }

    #[test]
    fn stale_lease_cannot_signal_a_reused_pid() {
        let process = ProcessIdentity {
            pid: std::process::id(),
            started: "old-instance".into(),
        };
        assert!(!reap_native(&process).unwrap());
    }
}
