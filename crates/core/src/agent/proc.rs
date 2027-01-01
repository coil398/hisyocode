//! 子プロセスと、改行区切りの stdout。
//!
//! ロック順は `life`、`stdin`、`child`、`stderr`、`pre_ready_raw`。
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
/// 準備完了前に WSL の stdout 生バイトを保持する上限。
const PRE_READY_RAW_BYTES: usize = 4 * 1024;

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
    pre_ready_raw: Mutex<Option<Vec<u8>>>,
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
            .map(|id| SessionLease::acquire_for_spawn(provider, &params.location, id,
                cfg!(windows) && spec.program.eq_ignore_ascii_case("wsl.exe"))).transpose()?;
        let owner = (provider.to_owned(), params.location.clone());
        let remove = if provider == "claude" && params.account_profile.is_some() { super::claude::PROFILE_ENV_REMOVE } else { &[] };
        Self::spawn_inner(spec, Some(owner), lease, remove, false)
    }

    fn spawn_inner(
        spec: &LaunchSpec, session_owner: Option<(String, location::Location)>, lease: Option<SessionLease>, remove: &[&str],
        allow_stdin_eof: bool,
    ) -> Result<Self, AgentError> {
        #[cfg(windows)]
        let started = Instant::now();
        let previous = lease.as_ref().filter(|lease| lease.previous_wsl.is_some());
        let opened = Self::open(spec, session_owner.clone(), remove, Duration::ZERO, previous);
        #[cfg(windows)]
        let opened = match opened {
            // 監視シェルが始まる前に落とされたので、エージェントはまだ動いていない。
            Err(error) if spec.program.eq_ignore_ascii_case("wsl.exe") && location::wsl_connection_lost(started.elapsed()) => {
                let elapsed = started.elapsed();
                crate::dlog::kv("wsl.connect.retry", &[
                    ("elapsed_ms", &elapsed.as_millis().to_string()), ("message", &error.to_string()),
                ]);
                Self::open(spec, session_owner, remove, elapsed, previous)
            }
            opened => opened,
        };
        let (proc, rx) = opened?;
        if let Some(lease) = lease {
            proc.publish_lease(lease)?;
        }
        let wsl = proc.shared.wsl;
        if cfg!(unix) || wsl {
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

    /// プロセスを作り、監視シェルの準備ができるまで待つ。エージェントはまだ始めない。
    /// `waited` は同じ起動でここまでに待った長さ。
    fn open(
        spec: &LaunchSpec, session_owner: Option<(String, location::Location)>, remove: &[&str], waited: Duration,
        previous: Option<&SessionLease>,
    ) -> Result<(Self, std::sync::mpsc::Receiver<ProcLine>), AgentError> {
        let wsl = spec.program.eq_ignore_ascii_case("wsl.exe");
        #[cfg(unix)]
        let mut child = spawn_from_keeper(managed_command(spec, remove)).map_err(io_agent)?;
        #[cfg(windows)]
        let mut child = {
            let wrapped;
            let spec = if wsl {
                wrapped = location::wsl_agent_launch(spec, WATCH_AGENT, previous.and_then(|lease| lease.previous_wsl.as_ref()))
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
            pre_ready_raw: Mutex::new(wsl.then(Vec::new)),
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
            let timeout = if wsl { location::wsl_connect_budget(waited) } else { Duration::from_secs(10) };
            proc.identity = monitor_ready(&rx, &proc, timeout, previous)?;
        }
        Ok((proc, rx))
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

    fn pre_ready_stdout(&self) -> String {
        let raw = lock(&self.shared.pre_ready_raw);
        raw.as_deref().map(decode_pre_ready_wsl).unwrap_or_default()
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

    fn has_session_lease(&self) -> bool {
        !lock(&self.child).leases.is_empty()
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

enum ReadyFailure {
    Timeout,
    Closed { code: Option<i32> },
    Disconnected,
    Oversize { bytes: u64 },
    Malformed { line: String },
}

fn monitor_ready(
    rx: &std::sync::mpsc::Receiver<ProcLine>,
    proc: &ChildProc,
    timeout: Duration,
    mut previous: Option<&SessionLease>,
) -> Result<ProcessIdentity, AgentError> {
    let deadline = Instant::now() + timeout;
    let mut non_wsl_stdout = String::new();
    let failure = loop {
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(ProcLine::Line(line)) => {
                if let (Some(lease), Some((_, location)), Some(result)) =
                    (previous, &proc.session_owner, line.strip_prefix("__hisyocode_reaped__ "))
                {
                    lease.confirm_previous_wsl(location, result)?;
                    previous = None;
                    continue;
                }
                if let Some(rest) = line.strip_prefix(READY_PREFIX) {
                    if previous.is_some() {
                        break ReadyFailure::Malformed { line };
                    }
                    let mut fields = rest.split_whitespace();
                    if let Some(pid) = fields.next().and_then(|pid| pid.parse::<u32>().ok()).filter(|pid| *pid > 1) {
                        #[cfg(target_os = "macos")]
                        let started = super::session_lease::native_start(pid).map_err(io_agent)?;
                        #[cfg(not(target_os = "macos"))]
                        let started = fields.next().map(str::to_owned);
                        if let Some(started) = started {
                            *lock(&proc.shared.pre_ready_raw) = None;
                            return Ok(ProcessIdentity { pid, started });
                        }
                    }
                    break ReadyFailure::Malformed { line };
                }
                if !proc.shared.wsl && non_wsl_stdout.len() < PRE_READY_RAW_BYTES && !line.trim().is_empty() {
                    if !non_wsl_stdout.is_empty() {
                        non_wsl_stdout.push('\n');
                    }
                    let remaining = PRE_READY_RAW_BYTES.saturating_sub(non_wsl_stdout.len());
                    let mut end = remaining.min(line.len());
                    while end > 0 && !line.is_char_boundary(end) {
                        end -= 1;
                    }
                    non_wsl_stdout.push_str(&line[..end]);
                }
            }
            Ok(ProcLine::Oversize { bytes }) => break ReadyFailure::Oversize { bytes },
            Ok(ProcLine::Closed { code }) => break ReadyFailure::Closed { code },
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break ReadyFailure::Timeout,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break ReadyFailure::Disconnected,
        }
    };
    // Kill an alive child before joining stderr so we do not stall for READER_JOIN_BOUND.
    if matches!(failure, ReadyFailure::Timeout | ReadyFailure::Oversize { .. } | ReadyFailure::Malformed { .. }) {
        let _ = proc.stop(Duration::ZERO);
    }
    let stderr = proc.finished_stderr_tail();
    let stdout = if proc.shared.wsl {
        proc.pre_ready_stdout()
    } else {
        non_wsl_stdout
    };
    Err(AgentError::Io {
        message: format_ready_error(failure, proc.shared.wsl, timeout, &stderr, &stdout),
    })
}

fn format_ready_error(
    failure: ReadyFailure,
    wsl: bool,
    timeout: Duration,
    stderr: &str,
    stdout: &str,
) -> String {
    let stderr = stderr.trim();
    let stdout = stdout.trim();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    let secs = timeout.as_secs();
    match failure {
        ReadyFailure::Timeout => {
            let base = if wsl {
                format!("wsl.exe timed out ({secs}s)")
            } else {
                format!("エージェントの監視がタイムアウトしました（{secs}秒）")
            };
            if detail.is_empty() { base } else { format!("{base}: {detail}") }
        }
        ReadyFailure::Closed { code } => {
            if !detail.is_empty() {
                detail.to_owned()
            } else if let Some(code) = code {
                format!("エージェントの監視を開始できません（終了コード: {code}）")
            } else {
                "エージェントの監視を開始できません".into()
            }
        }
        ReadyFailure::Disconnected => {
            if !detail.is_empty() {
                detail.to_owned()
            } else {
                "エージェントの監視を開始できません".into()
            }
        }
        ReadyFailure::Oversize { bytes } => {
            let base = format!("エージェントの監視応答が大きすぎます（{bytes}バイト）");
            if detail.is_empty() { base } else { format!("{base}: {detail}") }
        }
        ReadyFailure::Malformed { line } => {
            let base = "エージェントの監視応答が不正です";
            let detail = if !detail.is_empty() { detail } else { line.trim() };
            if detail.is_empty() { base.into() } else { format!("{base}: {detail}") }
        }
    }
}

fn stdout_loop(shared: Arc<ProcShared>, stdout: ChildStdout, tx: std::sync::mpsc::Sender<ProcLine>) {
    let mut reader = BufReader::new(stdout);
    let pre_ready_raw = shared.wsl.then_some(&shared.pre_ready_raw);
    loop {
        match read_item_with_raw(&mut reader, MAX_LINE_BYTES, pre_ready_raw) {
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
    let reaped = shared.wait_reaped(Duration::from_millis(50));
    let code = reaped.flatten();
    let _ = tx.send(ProcLine::Closed { code });
    drop(tx);
    let monitor = Arc::downgrade(&shared);
    let owns_lease = shared.has_session_lease();
    drop(shared);
    if owns_lease {
        while let Some(shared) = monitor.upgrade() {
            if shared.try_reap().is_some() {
                break;
            }
            drop(shared);
            thread::sleep(Duration::from_millis(100));
        }
    }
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

fn read_item_with_raw<R: BufRead>(
    reader: &mut R,
    max: usize,
    pre_ready_raw: Option<&Mutex<Option<Vec<u8>>>>,
) -> io::Result<ReadItem> {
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
                let consumed = nl + 1;
                if let Some(slot) = pre_ready_raw {
                    record_pre_ready_raw(slot, &buf[..consumed]);
                }
                (Step::Newline(buf[..nl].to_vec()), consumed)
            } else {
                if let Some(slot) = pre_ready_raw {
                    record_pre_ready_raw(slot, buf);
                }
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

fn record_pre_ready_raw(slot: &Mutex<Option<Vec<u8>>>, bytes: &[u8]) {
    if bytes.is_empty() {
        return;
    }
    let mut guard = lock(slot);
    let Some(buf) = guard.as_mut() else {
        return;
    };
    let remaining = PRE_READY_RAW_BYTES.saturating_sub(buf.len());
    if remaining > 0 {
        let take = remaining.min(bytes.len());
        buf.extend_from_slice(&bytes[..take]);
    }
}

fn decode_pre_ready_wsl(bytes: &[u8]) -> String {
    location::decode_wsl_text(bytes)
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
mod tests;
