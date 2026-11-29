//! 子プロセスと、改行区切りの stdout。
//!
//! ロック順は `life`、`stdin`、`child`、`stderr`。
//! チャネル待ちとパイプへの書き込みは、そのロックを外してから行う。
//! `stdin` を持ったまま `child` を取らない。`child` を持ったまま `stdin` を取らない。
//!
//! stderr はイベントにしない。末尾だけ `stderr_tail` が返す。他の場所へは出さない。
//!
//! Unix では子を自分のプロセスグループにし、終了時はグループへ SIGKILL を送る。
//! Windows の `stop` は `Child::kill` だけである。プロセス木の停止は後の課題。
//! `wsl.exe` の子は `wsl.exe` の stdio が閉じると一緒に終わる。

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::thread;

use super::location::{self, LaunchSpec};
use super::AgentError;

/// 1 行として受け取る stdout の上限。これを超えた行は捨てて、次の改行で同期する。
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// Drop で読み手スレッドの終了を待つ上限。
const READER_JOIN_BOUND: Duration = Duration::from_secs(2);

/// `stderr_tail` が保持する生バイト数。
pub const STDERR_TAIL_BYTES: usize = 16 * 1024;

const WSL_PID_PREFIX: &[u8] = b"__HISYOCODE_WSL_PID__=";
#[cfg(windows)]
const WSL_PID_EXEC: &str = r#"printf '__HISYOCODE_WSL_PID__=%s\n' "$$" >&2; exec "$0" "$@""#;

const KILL_REAP_BOUND: Duration = Duration::from_secs(5);

/// stdout の 1 イベント。`Closed` は stdout の EOF のあと、子を reap してから 1 回だけ送る。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcLine {
    Line(String),
    Oversize { bytes: u64 },
    Closed { code: Option<i32> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ReadItem {
    Line(String),
    Oversize { bytes: u64 },
    Eof,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Life {
    Running,
    Stopping,
    Stopped,
}

struct ChildSlot {
    child: Option<Child>,
    /// `Some` は reap 済み。中の値は終了コード。シグナル終了は `None`。
    code: Option<Option<i32>>,
}

struct ProcShared {
    pid: u32,
    wsl: bool,
    guest_pid: AtomicU32,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<ChildSlot>,
    stderr: Mutex<Vec<u8>>,
    life: Mutex<Life>,
    life_cv: Condvar,
}

pub struct ChildProc {
    shared: Arc<ProcShared>,
    lines: Mutex<Option<std::sync::mpsc::Receiver<ProcLine>>>,
    stdout_thread: Mutex<Option<JoinHandle<()>>>,
    stderr_thread: Mutex<Option<JoinHandle<()>>>,
}

/// 子プロセスは寿命の長い専用スレッドから起動する。
/// Linux の PR_SET_PDEATHSIG は「起動したスレッド」の終了で発火する。`grok agent stdio` はこれを
/// 使うらしく、要求ごとのスレッド（server の RPC 処理など）から起動すると、そのスレッドが終わった
/// 直後に SIGTERM で落ちた（実 grok で再現）。専用スレッドはプロセスが終わるまで生きる。
fn spawn_from_keeper(command: Command) -> std::io::Result<std::process::Child> {
    use std::sync::mpsc;
    type Job = (Command, mpsc::Sender<std::io::Result<std::process::Child>>);
    static KEEPER: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    let keeper = KEEPER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        let _ = std::thread::Builder::new()
            .name("agent-spawner".into())
            .spawn(move || {
                for (mut command, reply) in rx {
                    let _ = reply.send(command.spawn());
                }
            });
        Mutex::new(tx)
    });
    let (reply_tx, reply_rx) = mpsc::channel();
    let sent = keeper
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .send((command, reply_tx));
    match sent {
        Ok(()) => reply_rx
            .recv()
            .unwrap_or_else(|_| Err(std::io::Error::other("spawner thread stopped"))),
        Err(mpsc::SendError((mut command, _))) => command.spawn(),
    }
}

impl ChildProc {
    pub fn spawn(spec: &LaunchSpec) -> Result<Self, AgentError> {
        #[cfg(windows)]
        let instrumented = if spec.program.eq_ignore_ascii_case("wsl.exe") {
            let mut spec = spec.clone();
            if let Some(script) = spec.args.iter_mut().find(|arg| arg.as_str() == location::LOGIN_EXEC) {
                // The login shell uses exec, so this PID survives into the provider.
                *script = WSL_PID_EXEC.into();
            }
            Some(spec)
        } else {
            None
        };
        #[cfg(windows)]
        let spec = instrumented.as_ref().unwrap_or(spec);
        let mut command = crate::sys::cmd(&spec.program);
        location::apply_to_command(spec, &mut command);
        command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = spawn_from_keeper(command).map_err(io_agent)?;
        let pid = child.id();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentError::Io { message: "stdin pipe missing".into() })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::Io { message: "stdout pipe missing".into() })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| AgentError::Io { message: "stderr pipe missing".into() })?;
        let shared = Arc::new(ProcShared {
            pid,
            wsl: spec.program.eq_ignore_ascii_case("wsl.exe"),
            guest_pid: AtomicU32::new(0),
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(ChildSlot { child: Some(child), code: None }),
            stderr: Mutex::new(Vec::new()),
            life: Mutex::new(Life::Running),
            life_cv: Condvar::new(),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let stdout_thread = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("agent-stdout".into())
                .spawn(move || stdout_loop(shared, stdout, tx))
                .map_err(io_agent)?
        };
        let stderr_thread = {
            let shared = Arc::clone(&shared);
            thread::Builder::new()
                .name("agent-stderr".into())
                .spawn(move || stderr_loop(shared, stderr))
                .map_err(io_agent)?
        };
        Ok(Self {
            shared,
            lines: Mutex::new(Some(rx)),
            stdout_thread: Mutex::new(Some(stdout_thread)),
            stderr_thread: Mutex::new(Some(stderr_thread)),
        })
    }

    /// stdout の受信側を 1 回だけ渡す。待つあいだロックは持たない。
    pub fn take_lines(&self) -> Option<std::sync::mpsc::Receiver<ProcLine>> {
        lock(&self.lines).take()
    }

    pub fn pid(&self) -> u32 {
        self.shared.pid
    }

    pub(super) fn process_ids(&self) -> (u32, Option<u32>) {
        let guest = self.shared.guest_pid.load(Ordering::Relaxed);
        (self.pid(), (guest != 0).then_some(guest))
    }

    pub fn is_alive(&self) -> bool {
        self.shared.try_reap().is_none()
    }

    /// reap 済みなら `Some(終了コード)`。実行中は `None`。
    pub(in crate::agent) fn reaped_code(&self) -> Option<Option<i32>> {
        self.shared.try_reap()
    }

    pub fn stderr_tail(&self) -> String {
        let tail = lock(&self.shared.stderr);
        if self.shared.wsl {
            location::decode_wsl_text(&tail)
        } else {
            String::from_utf8_lossy(&tail).into_owned()
        }
    }

    /// 1 行を書いて flush する。`\n` を含む文字列は書かず `Protocol` を返す。
    pub fn write_line(&self, line: &str) -> Result<(), AgentError> {
        if line.contains('\n') {
            return Err(AgentError::Protocol { message: "line contains newline".into() });
        }
        let mut payload = Vec::with_capacity(line.len() + 1);
        payload.extend_from_slice(line.as_bytes());
        payload.push(b'\n');
        let mut stdin = lock(&self.shared.stdin);
        let Some(pipe) = stdin.as_mut() else {
            return Err(AgentError::Io { message: "stdin closed".into() });
        };
        pipe.write_all(&payload).map_err(io_agent)?;
        pipe.flush().map_err(io_agent)?;
        Ok(())
    }

    /// stdin を閉じ、`grace` まで終了を待ち、残っていれば殺す。繰り返しても同じ結果になる。
    pub fn stop(&self, grace: Duration) -> Result<(), AgentError> {
        {
            let mut life = lock(&self.shared.life);
            match *life {
                Life::Stopped => return Ok(()),
                Life::Stopping => {
                    let deadline = Instant::now() + grace.saturating_add(KILL_REAP_BOUND);
                    while !matches!(*life, Life::Stopped) {
                        let now = Instant::now();
                        if now >= deadline {
                            return Ok(());
                        }
                        let (next, _) = self
                            .shared
                            .life_cv
                            .wait_timeout(life, deadline - now)
                            .unwrap_or_else(|err| err.into_inner());
                        life = next;
                    }
                    return Ok(());
                }
                Life::Running => *life = Life::Stopping,
            }
        }

        if let Ok(mut stdin) = self.shared.stdin.try_lock() {
            stdin.take();
        }

        if self.shared.wait_reaped(grace).is_none() {
            self.shared.kill_tree();
            let _ = self.shared.wait_reaped(KILL_REAP_BOUND);
        }

        {
            let mut life = lock(&self.shared.life);
            *life = Life::Stopped;
        }
        self.shared.life_cv.notify_all();
        Ok(())
    }
}

impl Drop for ChildProc {
    fn drop(&mut self) {
        let _ = self.stop(Duration::ZERO);
        // 子が孫（MCP サーバーなど別グループ）へ pipe を渡していると、子を殺しても読み手が
        // EOF を受けない。少しだけ待ち、終わらない読み手は切り離す（Drop を止めない）。
        let deadline = Instant::now() + READER_JOIN_BOUND;
        for slot in [&self.stdout_thread, &self.stderr_thread] {
            if let Some(handle) = lock(slot).take() {
                while !handle.is_finished() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(10));
                }
                if handle.is_finished() {
                    let _ = handle.join();
                }
            }
        }
    }
}

impl ProcShared {
    fn try_reap(&self) -> Option<Option<i32>> {
        let mut slot = lock(&self.child);
        if let Some(code) = slot.code {
            return Some(code);
        }
        let Some(child) = slot.child.as_mut() else {
            return Some(None);
        };
        match child.try_wait() {
            Ok(Some(status)) => {
                let code = exit_code(status);
                slot.code = Some(code);
                Some(code)
            }
            Ok(None) => None,
            Err(_) => {
                slot.code = Some(None);
                Some(None)
            }
        }
    }

    fn wait_reaped(&self, budget: Duration) -> Option<Option<i32>> {
        let deadline = Instant::now() + budget;
        loop {
            if let Some(code) = self.try_reap() {
                return Some(code);
            }
            let now = Instant::now();
            if now >= deadline {
                return None;
            }
            let slice = Duration::from_millis(10).min(deadline - now);
            thread::sleep(slice);
        }
    }

    fn kill_tree(&self) {
        #[cfg(unix)]
        kill_process_group(self.pid);
        let mut slot = lock(&self.child);
        if slot.code.is_some() {
            return;
        }
        if let Some(child) = slot.child.as_mut() {
            let _ = child.kill();
        }
    }
}

fn exit_code(status: ExitStatus) -> Option<i32> {
    status.code()
}

#[cfg(unix)]
fn kill_process_group(pid: u32) {
    // `kill(-1, SIGKILL)` は自分が送れる全プロセスに届く。pid 1 以下には送らない。
    let Ok(pid) = i32::try_from(pid) else {
        return;
    };
    if pid <= 1 {
        return;
    }
    unsafe {
        kill(-pid, SIGKILL);
    }
}

#[cfg(unix)]
const SIGKILL: i32 = 9;

#[cfg(unix)]
unsafe extern "C" {
    fn kill(pid: i32, sig: i32) -> i32;
}

fn stdout_loop(shared: Arc<ProcShared>, stdout: ChildStdout, tx: std::sync::mpsc::Sender<ProcLine>) {
    let mut reader = BufReader::new(stdout);
    loop {
        match read_item(&mut reader, MAX_LINE_BYTES) {
            Ok(ReadItem::Line(text)) => {
                if tx.send(ProcLine::Line(text)).is_err() {
                    break;
                }
            }
            Ok(ReadItem::Oversize { bytes }) => {
                if tx.send(ProcLine::Oversize { bytes }).is_err() {
                    break;
                }
            }
            Ok(ReadItem::Eof) | Err(_) => break,
        }
    }
    // A provider can close stdout without exiting. Allow an exit already in flight
    // to publish its code, then report the broken stream independently.
    let code = shared.wait_reaped(Duration::from_millis(50)).flatten();
    let _ = tx.send(ProcLine::Closed { code });
}

fn stderr_loop(shared: Arc<ProcShared>, mut stderr: ChildStderr) {
    let mut buf = [0u8; 8192];
    loop {
        match stderr.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let mut tail = lock(&shared.stderr);
                tail.extend_from_slice(&buf[..n]);
                if shared.wsl && shared.guest_pid.load(Ordering::Relaxed) == 0 {
                    if let Some(pid) = take_guest_pid(&mut tail) {
                        shared.guest_pid.store(pid, Ordering::Relaxed);
                    }
                }
                if tail.len() > STDERR_TAIL_BYTES {
                    let extra = tail.len() - STDERR_TAIL_BYTES;
                    tail.drain(..extra);
                }
            }
        }
    }
}

fn take_guest_pid(tail: &mut Vec<u8>) -> Option<u32> {
    let start = tail.windows(WSL_PID_PREFIX.len()).position(|bytes| bytes == WSL_PID_PREFIX)?;
    let body = start + WSL_PID_PREFIX.len();
    let end = body + tail[body..].iter().position(|&byte| byte == b'\n')?;
    let pid = std::str::from_utf8(&tail[body..end]).ok()?.trim_end_matches('\r').parse().ok()?;
    tail.drain(start..=end);
    Some(pid)
}

#[test]
fn wsl_pid_marker_can_span_stderr_chunks() {
    let mut tail = b"startup warning\n__HISYOCODE_WSL_".to_vec();
    assert_eq!(take_guest_pid(&mut tail), None);
    tail.extend(b"PID__=12");
    assert_eq!(take_guest_pid(&mut tail), None);
    tail.extend(b"34\r\nprovider warning");
    assert_eq!(take_guest_pid(&mut tail), Some(1234));
    assert_eq!(tail, b"startup warning\nprovider warning");
}

fn read_item<R: BufRead>(reader: &mut R, max: usize) -> io::Result<ReadItem> {
    let mut acc: Vec<u8> = Vec::new();
    let mut oversize = false;
    let mut total: u64 = 0;
    loop {
        enum Step {
            Eof,
            Newline(Vec<u8>),
            More(Vec<u8>),
        }
        let (step, consume_n) = {
            let buf = reader.fill_buf()?;
            if buf.is_empty() {
                (Step::Eof, 0)
            } else if let Some(nl) = buf.iter().position(|byte| *byte == b'\n') {
                (Step::Newline(buf[..nl].to_vec()), nl + 1)
            } else {
                let data = buf.to_vec();
                let n = data.len();
                (Step::More(data), n)
            }
        };
        if consume_n > 0 {
            reader.consume(consume_n);
        }
        match step {
            Step::Eof => {
                if oversize {
                    return Ok(ReadItem::Oversize { bytes: total });
                }
                if acc.is_empty() {
                    return Ok(ReadItem::Eof);
                }
                return Ok(ReadItem::Line(decode_line(&acc)));
            }
            Step::Newline(payload) => {
                if oversize {
                    total += payload.len() as u64;
                    return Ok(ReadItem::Oversize { bytes: total });
                }
                if acc.len() + payload.len() > max {
                    return Ok(ReadItem::Oversize { bytes: (acc.len() + payload.len()) as u64 });
                }
                acc.extend_from_slice(&payload);
                return Ok(ReadItem::Line(decode_line(&acc)));
            }
            Step::More(payload) => {
                if oversize {
                    total += payload.len() as u64;
                    continue;
                }
                if acc.len() + payload.len() > max {
                    total = (acc.len() + payload.len()) as u64;
                    acc.clear();
                    oversize = true;
                    continue;
                }
                acc.extend_from_slice(&payload);
            }
        }
    }
}

fn decode_line(bytes: &[u8]) -> String {
    let bytes = bytes.strip_suffix(b"\r").unwrap_or(bytes);
    String::from_utf8_lossy(bytes).into_owned()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

fn io_agent(err: io::Error) -> AgentError {
    AgentError::Io { message: err.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    #[cfg(unix)]
    use std::process::Stdio;
    #[cfg(unix)]
    use std::time::Duration;

    fn item(reader: &mut impl BufRead, max: usize) -> ReadItem {
        read_item(reader, max).unwrap()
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
        assert!(poll_until(Duration::from_secs(2), || !pid_alive(sleep_pid) && !pid_alive(proc.pid())));
        let again = Instant::now();
        proc.stop(Duration::from_secs(2)).unwrap();
        assert!(again.elapsed() < Duration::from_secs(1));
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
}
