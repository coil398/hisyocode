use super::*;
use std::io::Cursor;
#[cfg(unix)]
use std::process::Stdio;
#[cfg(unix)]
use std::time::Duration;

fn item(reader: &mut impl BufRead, max: usize) -> ReadItem {
    read_item(reader, max).unwrap()
}

#[cfg(unix)]
#[test]
fn watcher_reports_provider_pid_without_bashpid() {
    use std::io::Write;

    let mut child = std::process::Command::new("/bin/bash")
        .args(["-c", &format!("unset BASHPID\n{WATCH_AGENT}"), "watcher", "0", "macos",
            "/bin/sh", "-c", r#"printf '%s\n' "$$""#])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn().unwrap();
    child.stdin.as_mut().unwrap().write_all(b"start\n").unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    assert!(line.starts_with("__hisyocode_agent__ "));
    line.clear();
    stdout.read_line(&mut line).unwrap();
    let reported: u32 = line.trim_end().strip_prefix(PROVIDER_PID_PREFIX).unwrap().parse().unwrap();
    line.clear();
    stdout.read_line(&mut line).unwrap();
    assert_eq!(line.trim_end().parse::<u32>().unwrap(), reported);
    assert!(child.wait().unwrap().success());
}

#[cfg(unix)]
#[test]
fn reaped_wsl_claude_clears_the_lease_only_after_success() {
    let dir = tempfile::tempdir().unwrap();
    let place = location::Location::Wsl { distro: "test".into() };
    for (id, code) in [("clean", 0), ("failed", 1)] {
        let lease = SessionLease::acquire_in(dir.path(), "claude", &place, id, false).unwrap();
        lease.publish(&ProcessIdentity { pid: 7, started: "1:2".into() }).unwrap();
        let record = std::fs::read_dir(dir.path()).unwrap().map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "json")).unwrap();
        let child = Command::new("/bin/sh").args(["-c", &format!("exit {code}")]).spawn().unwrap();
        let shared = ProcShared {
            pid: child.id(), provider_pid: AtomicU32::new(0), wsl: true, stdin: Mutex::new(None),
            child: Mutex::new(ChildSlot { child: Some(child), code: None, leases: vec![lease] }),
            stderr: Mutex::new(Vec::new()), life: Mutex::new(Life::Running), life_cv: Condvar::new(),
        };
        assert_eq!(shared.wait_reaped(Duration::from_secs(3)), Some(Some(code)));
        assert_eq!(record.exists(), code != 0);
        if code == 0 {
            // The distro is a fixture. A successful resume means no wsl.exe probe was needed.
            SessionLease::acquire_in(dir.path(), "claude", &place, id, true).unwrap();
        }
    }
}

#[test]
fn lines_strip_crlf_and_keep_exact_max() {
    let mut reader = Cursor::new(&b"ab\r\n\nxy\n"[..]);
    assert_eq!(item(&mut reader, 8), ReadItem::Line("ab".into()));
    assert_eq!(item(&mut reader, 8), ReadItem::Line(String::new()));
    assert_eq!(item(&mut reader, 8), ReadItem::Line("xy".into()));
    assert_eq!(item(&mut reader, 8), ReadItem::Eof);

    let mut exact = Cursor::new(&b"1234\n"[..]);
    assert_eq!(item(&mut exact, 4), ReadItem::Line("1234".into()));
}

#[test]
fn oversize_resyncs_at_the_next_newline() {
    let mut reader = BufReader::with_capacity(2, Cursor::new(&b"hello\nOK\n"[..]));
    assert_eq!(item(&mut reader, 3), ReadItem::Oversize { bytes: 5 });
    assert_eq!(item(&mut reader, 3), ReadItem::Line("OK".into()));
    assert_eq!(item(&mut reader, 3), ReadItem::Eof);

    let mut eof = Cursor::new(&b"abcd"[..]);
    assert_eq!(item(&mut eof, 3), ReadItem::Oversize { bytes: 4 });
}

#[test]
fn invalid_utf8_is_lossy() {
    let mut reader = Cursor::new(&[0xff, 0xfe, b'\n', b'Z', b'\n'][..]);
    assert_eq!(item(&mut reader, 8), ReadItem::Line("\u{FFFD}\u{FFFD}".into()));
    assert_eq!(item(&mut reader, 8), ReadItem::Line("Z".into()));
}

#[cfg(unix)]
fn launch_sh(script: &str) -> LaunchSpec {
    LaunchSpec {
        program: "sh".to_string(),
        args: vec!["-c".to_string(), script.to_string()],
        cwd: None,
        env: Vec::new(),
    }
}

#[cfg(unix)]
fn pid_alive(pid: u32) -> bool {
    crate::sys::cmd("kill")
        .args(["-0", &pid.to_string()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

#[cfg(unix)]
fn poll_until(timeout: Duration, mut pred: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    loop {
        if pred() {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        thread::sleep(Duration::from_millis(15));
    }
}

#[cfg(unix)]
fn block_sigterm() {
    let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
    assert_eq!(unsafe { libc::sigemptyset(set.as_mut_ptr()) }, 0);
    assert_eq!(unsafe { libc::sigaddset(set.as_mut_ptr(), libc::SIGTERM) }, 0);
    assert_eq!(unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), std::ptr::null_mut()) }, 0);
}

#[cfg(unix)]
#[test]
fn spawn_clears_a_blocked_sigterm_mask_in_the_keeper() {
    thread::spawn(|| {
        block_sigterm();
        let proc = ChildProc::spawn(&launch_sh("sleep 30")).unwrap();
        proc.stop(Duration::ZERO).unwrap();
        assert!(!proc.is_alive());
    }).join().unwrap();
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn resume_reaps_a_watcher_with_blocked_sigterm_and_its_agent_tree() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("agent-child-pid");
    let mut command = managed_command(
        &LaunchSpec {
            program: "sh".into(),
            args: vec!["-c".into(), format!("trap '' TERM; sleep 30 & echo $! > '{}'; wait", marker.display())],
            cwd: None,
            env: Vec::new(),
        },
        &[],
    );
    unsafe {
        command.pre_exec(|| {
            let mut set = std::mem::MaybeUninit::<libc::sigset_t>::uninit();
            if libc::sigemptyset(set.as_mut_ptr()) != 0 || libc::sigaddset(set.as_mut_ptr(), libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            let error = libc::pthread_sigmask(libc::SIG_BLOCK, set.as_ptr(), std::ptr::null_mut());
            if error != 0 { return Err(io::Error::from_raw_os_error(error)); }
            Ok(())
        });
    }
    let mut child = command.spawn().unwrap();
    let monitor_pid = child.id();
    let mut input = child.stdin.take().unwrap();
    let mut output = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    output.read_line(&mut line).unwrap();
    assert!(line.starts_with(READY_PREFIX), "{line:?}");
    input.write_all(b"start\n").unwrap();
    line.clear();
    output.read_line(&mut line).unwrap();
    let agent_pid: u32 = line.trim().strip_prefix(PROVIDER_PID_PREFIX).unwrap().parse().unwrap();
    assert!(poll_until(Duration::from_secs(2), || marker.exists()));
    let child_pid: u32 = std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap();
    let identity = ProcessIdentity {
        pid: monitor_pid,
        started: super::super::session_lease::native_start(monitor_pid).unwrap().unwrap(),
    };
    let location = location::Location::Native;
    let lease = SessionLease::acquire_in(dir.path(), "test", &location, "blocked-monitor", false).unwrap();
    lease.publish(&identity).unwrap();
    drop(lease);

    let resumed = SessionLease::acquire_in(dir.path(), "test", &location, "blocked-monitor", true);
    drop(input);
    if let Err(error) = resumed {
        unsafe { libc::kill(monitor_pid as i32, libc::SIGHUP); }
        let _ = child.wait();
        panic!("{error}");
    }
    assert!(child.wait().unwrap().success() || !pid_alive(monitor_pid));
    assert!(poll_until(Duration::from_secs(3), || {
        super::super::session_lease::native_start(agent_pid).unwrap().is_none()
            && super::super::session_lease::native_start(child_pid).unwrap().is_none()
    }), "agent {agent_pid} or its child {child_pid} remained");
}

#[cfg(unix)]
#[test]
fn echo_round_trip_rejects_embedded_newline_and_closed_pipe() {
    let proc = ChildProc::spawn(&launch_sh(
        "while IFS= read -r line; do printf '%s\\n' \"$line\"; done",
    ))
    .unwrap();
    let rx = proc.take_lines().unwrap();
    proc.write_line("hello").unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Line("hello".into())
    );
    let err = proc.write_line("a\nb").unwrap_err();
    assert!(matches!(err, AgentError::Protocol { .. }));
    proc.write_line("next").unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Line("next".into())
    );

    let done = ChildProc::spawn(&launch_sh("exit 0")).unwrap();
    let closed = done.take_lines().unwrap();
    assert_eq!(
        closed.recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Closed { code: Some(0) },
    );
    // 並列起動した子が exec するまでは、継承した読み取り端が開いていることがある。
    let mut write = Ok(());
    assert!(poll_until(Duration::from_secs(5), || {
        write = done.write_line("x");
        write.is_err()
    }));
    assert!(matches!(write, Err(AgentError::Io { .. })));
}

#[cfg(unix)]
#[test]
fn child_exit_sends_closed_once() {
    let proc = ChildProc::spawn(&launch_sh("printf 'hi\\n'; exit 3")).unwrap();
    let rx = proc.take_lines().unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Line("hi".into())
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Closed { code: Some(3) }
    );
    assert!(rx.recv_timeout(Duration::from_secs(1)).is_err());
}

#[cfg(unix)]
#[test]
fn stdout_oversize_and_invalid_utf8_round_trip() {
    let proc = ChildProc::spawn(&launch_sh(
        "dd if=/dev/zero bs=1024 count=8193 2>/dev/null; printf '\\nOK\\n'",
    ))
    .unwrap();
    let rx = proc.take_lines().unwrap();
    match rx.recv_timeout(Duration::from_secs(10)).unwrap() {
        ProcLine::Oversize { bytes } => assert!(bytes > MAX_LINE_BYTES as u64, "{bytes}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Line("OK".into())
    );

    let proc = ChildProc::spawn(&launch_sh("printf '\\377\\376\\nZ\\n'")).unwrap();
    let rx = proc.take_lines().unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Line("\u{FFFD}\u{FFFD}".into())
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Line("Z".into())
    );
}

#[cfg(unix)]
#[test]
fn stderr_tail_keeps_the_last_16kib() {
    let proc = ChildProc::spawn(&launch_sh(
        "dd if=/dev/zero bs=20000 count=1 2>/dev/null | tr '\\0' 'Z' >&2; printf 'END' >&2",
    ))
    .unwrap();
    assert!(poll_until(Duration::from_secs(5), || {
        let tail = proc.stderr_tail();
        tail.ends_with("END") && tail.len() == STDERR_TAIL_BYTES
    }));
    let tail = proc.stderr_tail();
    assert!(tail.chars().all(|ch| ch == 'Z' || ch == 'E' || ch == 'N' || ch == 'D'));
}

#[cfg(unix)]
#[test]
fn stop_is_idempotent_and_kills_the_process_group() {
    let proc = ChildProc::spawn(&launch_sh(
        r#"trap "" TERM; sleep 30 & echo $!; wait"#,
    ))
    .unwrap();
    let rx = proc.take_lines().unwrap();
    let ProcLine::Line(sleep_pid) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!("sleep pid");
    };
    let sleep_pid: u32 = sleep_pid.trim().parse().unwrap();
    assert!(pid_alive(sleep_pid));
    assert!(proc.is_alive());
    let grace = Duration::from_millis(300);
    let started = Instant::now();
    proc.stop(grace).unwrap();
    let elapsed = started.elapsed();
    assert!(
        elapsed + Duration::from_millis(50) >= grace,
        "stopped before grace: {elapsed:?}"
    );
    assert!(
        elapsed < grace + Duration::from_secs(5),
        "stop waited too long: {elapsed:?}"
    );
    assert!(!proc.is_alive());
    assert_eq!(proc.reaped_code(), Some(None));
    assert!(poll_until(Duration::from_secs(2), || !pid_alive(sleep_pid) && !pid_alive(proc.pid())));
    let again = Instant::now();
    proc.stop(Duration::from_secs(2)).unwrap();
    assert!(again.elapsed() < Duration::from_secs(1));
}

#[cfg(unix)]
#[test]
fn resume_still_starts_when_another_owner_holds_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let starts = dir.path().join("starts");
    let id = uuid::Uuid::new_v4().to_string();
    let params = StartParams {
        project: None,
        side_session: false,
        account_profile: None,
        cwd: dir.path().into(),
        additional_folders: Vec::new(),
        model: None,
        permission_mode: crate::session::PermissionMode::Supervised,
        initial_prompt: None,
        resume_native_id: None,
        service_tier: None,
        fork_from_native_id: None,
        effort: None,
        location: location::Location::Native,
    };
    let mut spec = launch_sh("echo started >> starts; echo ready; exec sleep 30");
    spec.cwd = Some(params.cwd.clone());
    let first = ChildProc::spawn_for(&spec, "lease-test", &params).unwrap();
    assert_eq!(first.take_lines().unwrap().recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Line("ready".into()));
    first.bind_session(&id).unwrap();
    let resume = StartParams { resume_native_id: Some(id), ..params };
    // 送信は止めない。先に持っていた側のプロセスにも触らない。
    let second = ChildProc::spawn_for(&spec, "lease-test", &resume).unwrap();
    assert_eq!(second.take_lines().unwrap().recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Line("ready".into()));
    assert!(first.is_alive());
    assert_eq!(std::fs::read_to_string(&starts).unwrap(), "started\nstarted\n");

    // 両方が抜けたら、次の起動はふつうに持ち主になる。
    first.stop(Duration::ZERO).unwrap();
    drop(second);
    let next = ChildProc::spawn_for(&spec, "lease-test", &resume).unwrap();
    assert_eq!(next.take_lines().unwrap().recv_timeout(Duration::from_secs(5)).unwrap(),
        ProcLine::Line("ready".into()));
    assert_eq!(std::fs::read_to_string(starts).unwrap(), "started\nstarted\nstarted\n");
}

#[cfg(unix)]
#[test]
fn resume_reaps_a_live_process_from_a_previous_owner() {
    let id = uuid::Uuid::new_v4().to_string();
    let location = location::Location::Native;
    let previous = ChildProc::spawn(&launch_sh("exec sleep 30")).unwrap();
    let lease = SessionLease::acquire("lease-test", &location, &id, true).unwrap();
    lease.publish(&previous.identity).unwrap();
    // Simulate the previous app's handle closing while its monitor is still alive.
    drop(lease);
    assert!(previous.is_alive());
    let _replacement = SessionLease::acquire("lease-test", &location, &id, true).unwrap();
    assert!(!previous.is_alive());
}

#[cfg(unix)]
#[test]
fn drop_kills_the_child_and_grandchild() {
    let proc = ChildProc::spawn(&launch_sh("sleep 30 & echo $!; wait")).unwrap();
    let rx = proc.take_lines().unwrap();
    let ProcLine::Line(sleep_pid) = rx.recv_timeout(Duration::from_secs(5)).unwrap() else {
        panic!("sleep pid");
    };
    let sleep_pid: u32 = sleep_pid.trim().parse().unwrap();
    let sh_pid = proc.pid();
    drop(rx);
    drop(proc);
    assert!(poll_until(Duration::from_secs(5), || !pid_alive(sh_pid) && !pid_alive(sleep_pid)));
}
