//! Ownership of a provider conversation, independent of the app's thread ID.

use std::cell::Cell;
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

thread_local! {
    static REQUIRE_OWNED_RESUME: Cell<bool> = const { Cell::new(false) };
}

pub(super) fn with_owned_resume<T>(run: impl FnOnce() -> T) -> T {
    REQUIRE_OWNED_RESUME.with(|required| {
        let previous = required.replace(true);
        struct Restore<'a>(&'a Cell<bool>, bool);
        impl Drop for Restore<'_> {
            fn drop(&mut self) { self.0.set(self.1); }
        }
        let _restore = Restore(required, previous);
        run()
    })
}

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
    pub(super) previous_wsl: Option<ProcessIdentity>,
}

impl SessionLease {
    fn key(place: &str, provider: &str, id: &str) -> Result<String, AgentError> {
        Ok(format!("{:x}", Sha256::digest(serde_json::to_vec(&(place, provider, id)).map_err(io_error)?)))
    }

    pub(super) fn active_at(home: &Path, provider: &str, location: &Location, id: &str) -> bool {
        Self::active_in(&home.join(".hisyocode/agent-processes"), provider, location, id)
    }

    pub(super) fn acquire_previous(home: Option<&Path>, provider: &str, location: &Location, id: &str) -> Result<Self, AgentError> {
        let lease = match home {
            Some(home) => Self::acquire_in(&home.join(".hisyocode/agent-processes"), provider, location, id, true)?,
            None => Self::acquire(provider, location, id, true)?,
        };
        if home.is_some() && !lease.owns() {
            return Err(AgentError::Rejected { message: crate::agent::HISTORY_IN_USE.into() });
        }
        Ok(lease)
    }

    pub(super) fn acquire_for_spawn(provider: &str, location: &Location, id: &str, wsl_monitor: bool) -> Result<Self, AgentError> {
        Self::acquire_for_spawn_in(&crate::sys::home_dir().join(".hisyocode/agent-processes"), provider, location, id, wsl_monitor)
    }

    fn acquire_for_spawn_in(dir: &Path, provider: &str, location: &Location, id: &str, wsl_monitor: bool) -> Result<Self, AgentError> {
        let lease = Self::acquire_inner(dir, provider, location, id, true, wsl_monitor)?;
        if REQUIRE_OWNED_RESUME.with(Cell::get) && !lease.owns() {
            return Err(AgentError::Rejected { message: crate::agent::HISTORY_IN_USE.into() });
        }
        Ok(lease)
    }

    fn active_in(dir: &Path, provider: &str, location: &Location, id: &str) -> bool {
        let place = location_key(location);
        let Ok(key) = Self::key(&place, provider, id) else { return false };
        let path = dir.join(format!("{key}.lease"));
        held(&path)
    }

    pub(super) fn history_writer_active(home: &Path, thread_id: &str, provider: &str, location: &Location, native_id: &str) -> bool {
        let supervised = crate::events::log_path(home, thread_id).ok().is_some_and(|path| held(&path.with_extension("lease")));
        supervised || Self::active_at(home, provider, location, native_id)
    }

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
        Self::acquire_inner(dir, provider, location, id, resume, false)
    }

    fn acquire_inner(
        dir: &Path, provider: &str, location: &Location, id: &str, resume: bool, wsl_monitor: bool,
    ) -> Result<Self, AgentError> {
        fs::create_dir_all(dir).map_err(io_error)?;
        let place = location_key(location);
        let key = Self::key(&place, provider, id)?;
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
                    previous_wsl: None,
                });
            }
            Err(TryLockError::Error(error)) => return Err(io_error(error)),
        }
        let saved = read_identity(&record)?;
        let check_legacy = wsl_claude && resume && (saved.is_some()
            || !CHECKED_WSL_SESSIONS.lock().unwrap_or_else(|err| err.into_inner()).contains(&record));
        let legacy = check_legacy.then_some(id);
        // The monitor checks this identity before reporting ready. Keep the old record
        // under the exclusive lock until the new monitor has taken its place.
        if wsl_monitor && !check_legacy && matches!(location, Location::Wsl { .. }) && saved.is_some() {
            return Ok(Self { id: id.into(), record, lock: Some(lock), wsl_claude, previous_wsl: saved });
        }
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
            previous_wsl: None,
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

    pub(super) fn confirm_previous_wsl(&self, location: &Location, line: &str) -> Result<(), AgentError> {
        let Some(previous) = self.previous_wsl.as_ref() else { return Ok(()) };
        let (killed, _) = parse_reaped_wsl(line, Some(previous), None)?;
        let place = location_key(location);
        log("agent.resume.guard", &self.id, &place, Some(previous.pid), if killed { "killed" } else { "gone" });
        if killed {
            log("agent.orphan.killed", &self.id, &place, Some(previous.pid), "killed");
        }
        Ok(())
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

    pub(super) fn owns(&self) -> bool {
        self.lock.is_some()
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

    #[cfg(unix)]
    #[test]
    fn history_can_reopen_while_a_child_still_holds_the_inherited_descriptor() {
        let home = tempfile::tempdir().unwrap();
        let acquire = || ThreadWriterLease::acquire(home.path(), "h-thread");
        let owner = acquire().unwrap();
        let inherited = owner.file.try_clone().unwrap();
        assert!(matches!(acquire(), Err(AgentError::Rejected { .. })));

        drop(owner);
        let _next_owner = acquire().unwrap();
        drop(inherited);
        assert!(matches!(acquire(), Err(AgentError::Rejected { .. })));
    }

    #[test]
    fn wsl_codex_probe_matches_held_lease_from_supplied_home() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".hisyocode/agent-processes");
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let owner = SessionLease::acquire_in(&dir, "codex", &location, "held-native", false).unwrap();
        assert!(crate::agent::history_writer_active(home.path(), "h-thread", "codex", &Location::Wsl { distro: "uBuntu".into() }, "held-native"));
        assert!(!crate::agent::history_writer_active(home.path(), "h-thread", "claude", &location, "held-native"));
        assert!(!crate::agent::history_writer_active(home.path(), "h-thread", "codex", &Location::Native, "held-native"));
        assert!(!crate::agent::history_writer_active(home.path(), "h-thread", "codex", &Location::Wsl { distro: "Debian".into() }, "held-native"));
        drop(owner);
        assert!(dir.join(format!("{}.lease", SessionLease::key("wsl:ubuntu", "codex", "held-native").unwrap())).exists());
        assert!(!crate::agent::history_writer_active(home.path(), "h-thread", "codex", &location, "held-native"));
    }

    #[test]
    fn wsl_monitor_keeps_the_previous_identity_until_ready() {
        let dir = tempfile::tempdir().unwrap();
        let location = Location::Wsl { distro: "Ubuntu".into() };
        let owner = SessionLease::acquire_in(dir.path(), "codex", &location, "saved", false).unwrap();
        owner.publish(&ProcessIdentity { pid: 7, started: "1:2".into() }).unwrap();
        let acquire = || SessionLease::acquire_for_spawn_in(dir.path(), "codex", &location, "saved", true).unwrap();
        let shared = acquire();
        assert!(!shared.owns() && shared.previous_wsl.is_none());
        drop(owner);
        let failed = acquire();
        assert_eq!(failed.previous_wsl.as_ref().unwrap().pid, 7);
        assert!(failed.confirm_previous_wsl(&location, "gone 8").is_err());
        drop(failed);
        let resumed = acquire();
        assert_eq!(read_identity(&resumed.record).unwrap().unwrap().pid, 7);
        resumed.confirm_previous_wsl(&location, "gone 7").unwrap();
        resumed.publish(&ProcessIdentity { pid: 8, started: "1:3".into() }).unwrap();
        assert_eq!(read_identity(&resumed.record).unwrap().unwrap().pid, 8);
    }

    #[test]
    fn restored_codex_rejects_native_lease_before_adapter_start() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".hisyocode/agent-processes");
        let native = SessionLease::acquire_in(&dir, "codex", &Location::Native, "held-native", false).unwrap();
        let mut script = crate::agent::FakeScript::new("fresh");
        script.provider_id = Some("codex".into());
        let adapter = std::sync::Arc::new(crate::agent::FakeAdapter::new(script));
        let supervisor = crate::agent::Supervisor::new(vec![adapter.clone()]);
        crate::event_replay::persist_supervised(home.path().to_owned(), &supervisor);
        let params = crate::agent::StartParams {
            project: None, side_session: false, account_profile: None,
            cwd: std::path::PathBuf::from("."), additional_folders: Vec::new(), model: None,
            permission_mode: crate::session::PermissionMode::Supervised,
            initial_prompt: None, resume_native_id: Some("held-native".into()), service_tier: None,
            fork_from_native_id: None, effort: None, location: Location::Native,
        };
        let error = supervisor.resume_owned(&crate::agent::ProviderId("codex".into()), params, crate::agent::ThreadId("h-legacy".into()), 1).unwrap_err();
        assert!(matches!(error, AgentError::Rejected { .. }));
        assert!(adapter.calls().is_empty());
        drop(native);
        supervisor.shutdown();
    }

    #[test]
    fn owned_resume_rejects_a_native_lease_acquired_during_adapter_start() {
        let home = tempfile::tempdir().unwrap();
        let location = Location::Native;
        let _owner = SessionLease::acquire_in(
            &home.path().join(".hisyocode/agent-processes"), "codex", &location, "late-owner", false,
        ).unwrap();
        let shared = with_owned_resume(|| SessionLease::acquire_for_spawn_in(
            &home.path().join(".hisyocode/agent-processes"), "codex", &location, "late-owner", false,
        ));
        assert!(matches!(shared, Err(AgentError::Rejected { message }) if message == crate::agent::HISTORY_IN_USE));
        assert!(!SessionLease::acquire_for_spawn_in(
            &home.path().join(".hisyocode/agent-processes"), "codex", &location, "late-owner", false,
        ).unwrap().owns());
    }

    #[test]
    fn same_or_smaller_tail_sequence_refreshes_to_latest_native_generation() {
        for tail_seq in [5018, 5013] {
            let home = tempfile::tempdir().unwrap();
            let thread_id = "h-generation";
            for (seq, event) in [
                (5018, crate::agent::AgentEvent::Started { native_session_id: "native-a".into(), model: "m".into() }),
                (5018, crate::agent::AgentEvent::Exited { code: Some(0) }),
                (tail_seq, crate::agent::AgentEvent::Started { native_session_id: "native-b".into(), model: "m".into() }),
                (tail_seq, crate::agent::AgentEvent::Exited { code: Some(0) }),
            ] {
                crate::events::append(home.path(), &crate::agent::ThreadEvent {
                    thread_id: crate::agent::ThreadId(thread_id.into()), seq, at_ms: seq,
                    event,
                }).unwrap();
            }
            crate::event_replay::save_meta(home.path(), &crate::event_replay::ThreadMeta {
                thread_id: thread_id.into(), agent: "codex".into(), cwd: None,
                location: Some(Location::Native), title: None,
                native_session_id: Some("native-b".into()), model: None,
                side_session: false, account_profile: None, parent: None,
            }).unwrap();
            let tail = changed_thread_tail(home.path(), thread_id, 5018, Some("native-a")).unwrap().unwrap();
            assert_eq!(tail.seq, 5018);
            assert_eq!(tail.native_session_id.as_deref(), Some("native-b"));
        }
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
    parse_reaped_wsl(&decode_wsl_text(&output), process, legacy)
}

fn parse_reaped_wsl(
    output: &str, process: Option<&ProcessIdentity>, legacy: Option<&str>,
) -> Result<(bool, Option<u32>), AgentError> {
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

fn location_key(location: &Location) -> String {
    match location {
        Location::Native => "native".into(),
        Location::Wsl { distro } => format!("wsl:{}", distro.to_ascii_lowercase()),
    }
}

fn held(path: &Path) -> bool {
    let Ok(file) = File::open(path) else { return false };
    match file.try_lock_shared() {
        Ok(()) => { let _ = file.unlock(); false }
        Err(TryLockError::WouldBlock) => true,
        Err(TryLockError::Error(_)) => false,
    }
}

pub(super) fn thread_tail_seq(home: &Path, thread_id: &str) -> io::Result<Option<u64>> {
    let path = crate::events::log_path(home, thread_id)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    crate::events::find_from_log_end(file, |line| {
        serde_json::from_slice::<crate::agent::ThreadEvent>(line).ok().map(|event| event.seq)
    })
}

pub(super) struct ThreadTail {
    pub seq: u64,
    pub native_session_id: Option<String>,
}

pub(super) fn changed_thread_tail(home: &Path, thread_id: &str, current_seq: u64, current_native_id: Option<&str>) -> Result<Option<ThreadTail>, AgentError> {
    let seq = thread_tail_seq(home, thread_id)
        .map_err(|error| AgentError::Io { message: format!("会話の履歴を読み込めませんでした: {error}") })?
        .unwrap_or(current_seq)
        .max(current_seq);
    let meta_native_id = crate::event_replay::load_meta(home, thread_id)
        .and_then(|meta| meta.native_session_id)
        .filter(|id| !id.is_empty());
    let meta_changed = meta_native_id.as_deref().is_some_and(|id| Some(id) != current_native_id);
    let native_session_id = if seq > current_seq || meta_changed {
        latest_native_id(home, thread_id)?.or(meta_native_id)
    } else {
        meta_native_id
    };
    let native_changed = native_session_id.as_deref().is_some_and(|id| Some(id) != current_native_id);
    if seq > current_seq || native_changed {
        Ok(Some(ThreadTail { seq, native_session_id }))
    } else {
        Ok(None)
    }
}

fn latest_native_id(home: &Path, thread_id: &str) -> Result<Option<String>, AgentError> {
    let path = crate::events::log_path(home, thread_id).map_err(io_error)?;
    let file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(io_error(error)),
    };
    crate::events::find_from_log_end(file, |line| {
        let event = serde_json::from_slice::<crate::agent::ThreadEvent>(line).ok()?;
        match event.event {
            crate::agent::AgentEvent::Started { native_session_id, .. } if !native_session_id.is_empty() => Some(native_session_id),
            crate::agent::AgentEvent::TurnReverted { native_session_id: Some(native_session_id), .. } => Some(native_session_id),
            _ => None,
        }
    }).map_err(io_error)
}

pub(super) struct ThreadWriterLease {
    file: File,
}

impl Drop for ThreadWriterLease {
    fn drop(&mut self) {
        // As with SessionLease, a concurrent fork can keep the file open until exec.
        let _ = self.file.unlock();
    }
}

impl ThreadWriterLease {
    pub(super) fn acquire(home: &Path, thread_id: &str) -> Result<Self, AgentError> {
        let path = crate::events::log_path(home, thread_id).map_err(io_error)?.with_extension("lease");
        if let Some(parent) = path.parent() { fs::create_dir_all(parent).map_err(io_error)?; }
        let file = OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path).map_err(io_error)?;
        match file.try_lock() {
            Ok(()) => Ok(Self { file }),
            Err(TryLockError::WouldBlock) => Err(AgentError::Rejected { message: crate::agent::HISTORY_IN_USE.into() }),
            Err(TryLockError::Error(error)) => Err(io_error(error)),
        }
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
