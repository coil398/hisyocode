#[path = "../../test_home.rs"]
mod test_home;

#[cfg(unix)]
#[test]
fn closing_parent_pipe_stops_an_agent_and_its_process_group() {
    use std::io::{BufRead, BufReader, Write};
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    let platform = if cfg!(target_os = "linux") {
        "linux"
    } else {
        "macos"
    };
    let mut monitor = Command::new("/bin/bash")
        .args([
            "-c",
            include_str!("../src/agent/watch_agent.bash"),
            "hisyocode-agent",
            &std::process::id().to_string(),
            platform,
            "/bin/sh",
            "-c",
            r#"trap '' TERM; sleep 30 & printf '%s %s\n' "$$" "$!"; wait"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .process_group(0)
        .spawn()
        .unwrap();
    let stdout = BufReader::new(monitor.stdout.take().unwrap());
    let (sender, output) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for line in stdout.lines() {
            if sender.send(line).is_err() {
                break;
            }
        }
    });
    let mut pipe = monitor.stdin.take().unwrap();
    let ready = output
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert!(ready.starts_with("__hisyocode_agent__ "));
    pipe.write_all(b"start\n").unwrap();
    let provider_pid = output
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap()
        .strip_prefix("__hisyocode_provider_pid__ ")
        .unwrap()
        .parse::<i32>()
        .unwrap();
    let line = output
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    let pids: Vec<i32> = line
        .split_whitespace()
        .map(|pid| pid.parse().unwrap())
        .collect();
    assert_eq!(pids.len(), 2);
    assert_eq!(pids[0], provider_pid);
    assert!(pids.iter().all(|&pid| live(pid)));
    drop(pipe);

    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if monitor.try_wait().unwrap().is_some() && pids.iter().all(|&pid| !live(pid)) {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "agent group survived EOF: {pids:?}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    fn live(pid: i32) -> bool {
        if unsafe { libc::kill(pid, 0) } != 0 {
            return false;
        }
        #[cfg(target_os = "linux")]
        if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            return !stat.rsplit_once(") ").unwrap().1.starts_with('Z');
        }
        true
    }
}
