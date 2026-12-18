//! 子プロセスと、改行区切りの stdout。
//!
//! ロック順は `life`、`stdin`、`child`、`stderr`。
//! チャネル待ちとパイプへの書き込みは、そのロックを外してから行う。
//! `stdin` を持ったまま `child` を取らない。`child` を持ったまま `stdin` を取らない。
//!
//! stderr はイベントにしない。末尾だけ `stderr_tail` が返す。他の場所へは出さない。
//!
//! Unix では監視シェルがエージェントのプロセスグループを止める。
//! Windows では Job Object が子を止め、WSL 内では Linux 側の監視シェルが止める。

use std::io::{self, BufRead, BufReader, Read, Write};
use std::process::ExitStatus;
#[cfg(unix)]
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command, Stdio};
#[cfg(windows)]
use super::windows_job::Child;
#[cfg(windows)]
use std::fs::{File as ChildStderr, File as ChildStdin, File as ChildStdout};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
#[cfg(unix)]
use std::sync::OnceLock;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use std::thread;

use super::location::{self, LaunchSpec};
use super::session_lease::{ProcessIdentity, SessionLease};
use super::{AgentError, StartParams};

#[cfg(any(unix, windows, test))]
const WATCH_AGENT: &str = include_str!("watch_agent.bash");
const READY_PREFIX: &str = "__hisyocode_agent__ ";
const PROVIDER_PID_PREFIX: &str = "__hisyocode_provider_pid__ ";

/// 1 行として受け取る stdout の上限。これを超えた行は捨てて、次の改行で同期する。
pub const MAX_LINE_BYTES: usize = 8 * 1024 * 1024;
/// Drop で読み手スレッドの終了を待つ上限。
const READER_JOIN_BOUND: Duration = Duration::from_secs(2);

/// `stderr_tail` が保持する生バイト数。
pub const STDERR_TAIL_BYTES: usize = 16 * 1024;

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
    leases: Vec<SessionLease>,
}

struct ProcShared {
    pid: u32,
    provider_pid: AtomicU32,
    wsl: bool,
    stdin: Mutex<Option<ChildStdin>>,
    child: Mutex<ChildSlot>,
    stderr: Mutex<Vec<u8>>,
    life: Mutex<Life>,
    life_cv: Condvar,
}

pub struct ChildProc {
    shared: Arc<ProcShared>,
    identity: ProcessIdentity,
    session_owner: Option<(String, location::Location)>,
    lines: Mutex<Option<std::sync::mpsc::Receiver<ProcLine>>>,
    stdout_thread: Mutex<Option<JoinHandle<()>>>,
    stderr_thread: Mutex<Option<JoinHandle<()>>>,
}

/// 子プロセスは寿命の長い専用スレッドから起動する。
/// Linux の PR_SET_PDEATHSIG は「起動したスレッド」の終了で発火する。`grok agent stdio` はこれを
/// 使うらしく、要求ごとのスレッド（server の RPC 処理など）から起動すると、そのスレッドが終わった
/// 直後に SIGTERM で落ちた（実 grok で再現）。専用スレッドはプロセスが終わるまで生きる。
#[cfg(unix)]
fn spawn_from_keeper(command: Command) -> std::io::Result<std::process::Child> {
    use std::sync::mpsc;
    type Job = (Command, mpsc::Sender<std::io::Result<std::process::Child>>);
    static KEEPER: OnceLock<Mutex<mpsc::Sender<Job>>> = OnceLock::new();
    let keeper = KEEPER.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Job>();
        let _ = std::thread::Builder::new()
            .name("agent-spawner".into())
            .spawn(move || {
                if let Err(error) = crate::sys::clear_signal_mask() {
                    crate::dlog::err("agent.spawner.signal_mask", &error.to_string());
                }
                for (mut command, reply) in rx {
                    let _ = reply.send(command.spawn());
                }
            });
        Mutex::new(tx)
    });
    let (reply_tx, reply_rx) = mpsc::channel();
    keeper.lock().unwrap_or_else(|err| err.into_inner())
        .send((command, reply_tx))
        .map_err(|_| io::Error::other("起動処理が停止しました"))?;
    reply_rx.recv().map_err(|_| io::Error::other("起動処理が停止しました"))?
}

impl ChildProc {
    pub fn spawn(spec: &LaunchSpec) -> Result<Self, AgentError> {
        Self::spawn_inner(spec, None, None, &[], false)
    }

    pub(super) fn spawn_with_stdin_eof(spec: &LaunchSpec) -> Result<Self, AgentError> {
        Self::spawn_inner(spec, None, None, &[], true)
    }

    pub(super) fn spawn_for(spec: &LaunchSpec, provider: &str, params: &StartParams) -> Result<Self, AgentError> {
        let lease = params.resume_native_id.as_deref()
            .filter(|_| params.fork_from_native_id.is_none())
            .map(|id| SessionLease::acquire(provider, &params.location, id, true)).transpose()?;
        let owner = (provider.to_owned(), params.location.clone());
        let remove = if provider == "claude" && params.account_profile.is_some() { super::claude::PROFILE_ENV_REMOVE } else { &[] };
        Self::spawn_inner(spec, Some(owner), lease, remove, false)
    }

    fn spawn_inner(
        spec: &LaunchSpec, session_owner: Option<(String, location::Location)>, lease: Option<SessionLease>, remove: &[&str],
        allow_stdin_eof: bool,
    ) -> Result<Self, AgentError> {
        let wsl = spec.program.eq_ignore_ascii_case("wsl.exe");
        #[cfg(unix)]
        let mut child = spawn_from_keeper(managed_command(spec, remove)).map_err(io_agent)?;
        #[cfg(windows)]
        let mut child = {
            let wrapped;
            let spec = if wsl {
                wrapped = location::wsl_agent_launch(spec, WATCH_AGENT)
                    .map_err(|error| io_agent(io::Error::other(error)))?;
                &wrapped
            } else {
                spec
            };
            let mut child = super::windows_job::spawn(spec, remove).map_err(io_agent)?;
            if wsl {
                child.start().map_err(io_agent)?;
            }
            child
        };
        let pid = child.id();
        #[cfg(windows)]
        let started = child.start_time().map_err(io_agent)?;
        #[cfg(unix)]
        let started = String::new();
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| AgentError::Io { message: "標準入力を開けません".into() })?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| AgentError::Io { message: "標準出力を開けません".into() })?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| AgentError::Io { message: "標準エラー出力を開けません".into() })?;
        let monitored = cfg!(unix) || wsl;
        let shared = Arc::new(ProcShared {
            pid,
            provider_pid: AtomicU32::new(if monitored { 0 } else { pid }),
            wsl,
            stdin: Mutex::new(Some(stdin)),
            child: Mutex::new(ChildSlot {
                child: Some(child), code: None, leases: Vec::new(),
            }),
            stderr: Mutex::new(Vec::new()),
            life: Mutex::new(Life::Running),
            life_cv: Condvar::new(),
        });
        let (tx, rx) = std::sync::mpsc::channel();
        let mut proc = Self {
            shared,
            identity: ProcessIdentity { pid, started },
            session_owner,
            lines: Mutex::new(None),
            stdout_thread: Mutex::new(None),
            stderr_thread: Mutex::new(None),
        };
        let shared = Arc::clone(&proc.shared);
        *lock(&proc.stdout_thread) = Some(thread::Builder::new().name("agent-stdout".into())
            .spawn(move || stdout_loop(shared, stdout, tx)).map_err(io_agent)?);
        let shared = Arc::clone(&proc.shared);
        *lock(&proc.stderr_thread) = Some(thread::Builder::new().name("agent-stderr".into())
            .spawn(move || stderr_loop(shared, stderr)).map_err(io_agent)?);
        if monitored {
            proc.identity = monitor_ready(&rx, &proc)?;
        }
        if let Some(lease) = lease {
            proc.publish_lease(lease)?;
        }
        if monitored {
            proc.write_line(if allow_stdin_eof { "start-with-stdin-eof" } else { "start" })?;
        }
        #[cfg(windows)]
        if !wsl {
            if let Some(child) = lock(&proc.shared.child).child.as_mut() {
                child.start().map_err(io_agent)?;
            }
        }
        *lock(&proc.lines) = Some(rx);
        Ok(proc)
    }

    pub(super) fn bind_session(&self, id: &str) -> Result<(), AgentError> {
        let Some((provider, location)) = &self.session_owner else { return Ok(()) };
        let slot = lock(&self.shared.child);
        if id.is_empty() || slot.code.is_some() || slot.leases.iter().any(|lease| lease.id() == id) {
            return Ok(());
        }
        drop(slot);
        self.publish_lease(SessionLease::acquire(provider, location, id, false)?)
    }

    fn publish_lease(&self, lease: SessionLease) -> Result<(), AgentError> {
        let mut slot = lock(&self.shared.child);
        if slot.code.is_none() {
            lease.publish(&self.identity)?;
            slot.leases.push(lease);
        }
        Ok(())
    }

    /// stdout の受信側を 1 回だけ渡す。待つあいだロックは持たない。
    pub fn take_lines(&self) -> Option<std::sync::mpsc::Receiver<ProcLine>> {
        lock(&self.lines).take()
    }

    pub fn pid(&self) -> u32 {
        self.shared.pid
    }

    pub(super) fn provider_pid(&self) -> Option<u32> {
        let pid = self.shared.provider_pid.load(Ordering::Relaxed);
        (pid != 0).then_some(pid)
    }

    pub(super) fn process_ids(&self) -> (u32, Option<u32>) {
        // The WSL lifetime monitor owns the guest process tree.
        (self.pid(), self.shared.wsl.then_some(self.identity.pid))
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

    pub(super) fn finished_stderr_tail(&self) -> String {
        join_reader(&self.stderr_thread, Instant::now() + READER_JOIN_BOUND);
        self.stderr_tail()
    }

    /// 1 行を書いて flush する。`\n` を含む文字列は書かず `Protocol` を返す。
    pub fn write_line(&self, line: &str) -> Result<(), AgentError> {
        if line.contains('\n') {
            return Err(AgentError::Protocol { message: "入力行に改行があります".into() });
        }
        let mut payload = Vec::with_capacity(line.len() + 1);
        payload.extend_from_slice(line.as_bytes());
        payload.push(b'\n');
        let mut stdin = lock(&self.shared.stdin);
        let Some(pipe) = stdin.as_mut() else {
            return Err(AgentError::Io { message: "標準入力が閉じました".into() });
        };
        pipe.write_all(&payload).map_err(io_agent)?;
        pipe.flush().map_err(io_agent)?;
        Ok(())
    }

    /// Write a one-shot prompt verbatim and signal EOF when the pipe drops.
    pub(super) fn write_prompt_and_close(&self, prompt: &str) -> Result<(), AgentError> {
        let mut pipe = lock(&self.shared.stdin).take()
            .ok_or_else(|| AgentError::Io { message: "標準入力が閉じました".into() })?;
        pipe.write_all(prompt.as_bytes()).map_err(io_agent)
    }

    /// stdin を閉じ、`grace` まで終了を待ち、残っていれば殺す。繰り返しても同じ結果になる。
    pub fn stop(&self, grace: Duration) -> Result<(), AgentError> {
        {
            let mut life = lock(&self.shared.life);
            match *life {
                Life::Stopped => return Ok(()),
                Life::Stopping => {
                    let deadline = Instant::now() + grace.saturating_add(KILL_REAP_BOUND);
                    while matches!(*life, Life::Stopping) {
                        let now = Instant::now();
                        if now >= deadline {
                            return Err(io_agent(io::Error::new(io::ErrorKind::TimedOut, "エージェントを停止できません")));
                        }
                        let (next, _) = self
                            .shared
                            .life_cv
                            .wait_timeout(life, deadline - now)
                            .unwrap_or_else(|err| err.into_inner());
                        life = next;
                    }
                    if *life == Life::Stopped {
                        return Ok(());
                    }
                    *life = Life::Stopping;
                }
                Life::Running => *life = Life::Stopping,
            }
        }

        if let Ok(mut stdin) = self.shared.stdin.try_lock() {
            stdin.take();
        }

        let stopped = if self.shared.wait_reaped(grace).is_some() {
            true
        } else {
            self.shared.kill_tree();
            self.shared.wait_reaped(KILL_REAP_BOUND).is_some()
        };

        {
            let mut life = lock(&self.shared.life);
            *life = if stopped { Life::Stopped } else { Life::Running };
        }
        self.shared.life_cv.notify_all();
        if stopped { Ok(()) } else { Err(io_agent(io::Error::new(io::ErrorKind::TimedOut, "エージェントを停止できません"))) }
    }
}

impl Drop for ChildProc {
    fn drop(&mut self) {
        let _ = self.stop(Duration::ZERO);
        // 子が孫（MCP サーバーなど別グループ）へ pipe を渡していると、子を殺しても読み手が
        // EOF を受けない。少しだけ待ち、終わらない読み手は切り離す（Drop を止めない）。
        let deadline = Instant::now() + READER_JOIN_BOUND;
        for slot in [&self.stdout_thread, &self.stderr_thread] {
            join_reader(slot, deadline);
        }
    }
}

fn join_reader(slot: &Mutex<Option<JoinHandle<()>>>, deadline: Instant) {
    if let Some(handle) = lock(slot).take() {
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        if handle.is_finished() {
            let _ = handle.join();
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
                if self.wsl && status.success() {
                    for lease in &slot.leases {
                        if let Err(error) = lease.finish_reaped() {
                            crate::dlog::err("agent.session_lease.finish", &format!("session={} {error}", lease.id()));
                        }
                    }
                }
                slot.leases.clear();
                Some(code)
            }
            Ok(None) => None,
            Err(_) => None,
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
        let mut slot = lock(&self.child);
        if slot.code.is_some() {
            return;
        }
        if let Some(child) = slot.child.as_mut() {
            // Keep the Unix monitor alive while it stops its separate process group.
            #[cfg(unix)]
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
            #[cfg(windows)]
            child.kill_tree();
        }
    }
}

fn exit_code(status: ExitStatus) -> Option<i32> {
    status.code()
}

#[cfg(unix)]
fn managed_command(spec: &LaunchSpec, remove: &[&str]) -> Command {
    use std::os::unix::process::CommandExt;
    let owner = std::process::id();
    // Linux has a kernel parent-death signal. macOS needs the monitor's parent check.
    let (platform, watch_parent) = if cfg!(target_os = "linux") { ("linux", 0) } else { ("macos", owner) };
    let mut command = crate::sys::cmd("/bin/bash");
    // Privileged mode skips BASH_ENV for the monitor without changing the agent's environment.
    command.args(["-p", "-c", &location::bash_script(WATCH_AGENT), "hisyocode-agent", &watch_parent.to_string(), platform, &spec.program]);
    for key in remove { command.env_remove(key); }
    command.args(&spec.args).envs(spec.env.iter().cloned());
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    command.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
    #[cfg(target_os = "linux")]
    // The long-lived spawner thread owns the parent-death signal. Check the fork/prctl race.
    unsafe {
        command.pre_exec(move || {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != owner as i32 {
                return Err(io::Error::from_raw_os_error(libc::EPIPE));
            }
            Ok(())
        });
    }
    command
}

fn monitor_ready(rx: &std::sync::mpsc::Receiver<ProcLine>, proc: &ChildProc) -> Result<ProcessIdentity, AgentError> {
    let deadline = Instant::now() + Duration::from_secs(10);
    while let Ok(ProcLine::Line(line)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        if let Some(line) = line.strip_prefix(READY_PREFIX) {
            let mut fields = line.split_whitespace();
            if let Some(pid) = fields.next().and_then(|pid| pid.parse::<u32>().ok()).filter(|pid| *pid > 1) {
                #[cfg(target_os = "macos")]
                let started = super::session_lease::native_start(pid).map_err(io_agent)?;
                #[cfg(not(target_os = "macos"))]
                let started = fields.next().map(str::to_owned);
                if let Some(started) = started {
                    return Ok(ProcessIdentity { pid, started });
                }
            }
            break;
        }
    }
    let detail = proc.stderr_tail();
    Err(AgentError::Io {
        message: if detail.is_empty() { "エージェントの監視を開始できません".into() } else { detail },
    })
}

fn stdout_loop(shared: Arc<ProcShared>, stdout: ChildStdout, tx: std::sync::mpsc::Sender<ProcLine>) {
    let mut reader = BufReader::new(stdout);
    loop {
        match read_item(&mut reader, MAX_LINE_BYTES) {
            Ok(ReadItem::Line(text)) => {
                if shared.provider_pid.load(Ordering::Relaxed) == 0 {
                    if let Some(pid) = text.strip_prefix(PROVIDER_PID_PREFIX)
                        .and_then(|pid| pid.parse::<u32>().ok())
                    {
                        shared.provider_pid.store(pid, Ordering::Relaxed);
                        continue;
                    }
                }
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
                if tail.len() > STDERR_TAIL_BYTES {
                    let extra = tail.len() - STDERR_TAIL_BYTES;
                    tail.drain(..extra);
                }
            }
        }
    }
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
}
