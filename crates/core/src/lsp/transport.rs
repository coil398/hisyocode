//! Async JSON-RPC 2.0 stdio transport with process-group/JobObject teardown and WSL2 support.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader, BufWriter};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::agent::location::{self, HostOs, Location};

use super::LspError;

const MAX_CONTENT_LENGTH: usize = 64 * 1024 * 1024;
const MAX_STDERR_BYTES: usize = 64 * 1024;
const MAX_STDERR_LINES: usize = 200;
const WSL_PID_MARKER: &str = "__HISYOCODE_LSP_PID__";

/// Non-login WSL2 wrapper: emits the isolated session leader PID on stderr,
/// keeps stdout strictly reserved for LSP frames, and kills `-pgid` on stdin EOF.
#[cfg(any(windows, test))]
const WSL_LSP_WRAPPER: &str = r#"
command -v "$1" >/dev/null 2>&1 || { echo "command not found: $1" >&2; exit 127; }
fifo=$(mktemp -u /tmp/hisyocode-lsp.XXXXXX)
mkfifo -m 600 "$fifo" || exit 1
setsid sh -c 'exec "$@"' hisyocode-lsp "$@" <"$fifo" &
pid=$!
printf '__HISYOCODE_LSP_PID__%s\n' "$pid" >&2
(
    cat >"$fifo"
    sleep 0.3
    kill -TERM -- -"$pid" 2>/dev/null
    sleep 0.3
    kill -KILL -- -"$pid" 2>/dev/null
) &
mon=$!
trap 'rm -f "$fifo"; kill -TERM -- -"$pid" 2>/dev/null; sleep 0.2; kill -KILL -- -"$pid" 2>/dev/null; kill "$mon" 2>/dev/null; exit 0' INT TERM HUP
wait "$pid"
rc=$?
rm -f "$fifo"
kill "$mon" 2>/dev/null
wait "$mon" 2>/dev/null
exit "$rc"
"#;

#[derive(Default)]
struct StderrRing {
    lines: VecDeque<String>,
    total_bytes: usize,
}

impl StderrRing {
    fn push(&mut self, line: String) {
        let len = line.len();
        if len > MAX_STDERR_BYTES {
            let start = line.len() - MAX_STDERR_BYTES;
            let mut safe = start;
            while safe < line.len() && !line.is_char_boundary(safe) {
                safe += 1;
            }
            self.lines.clear();
            self.total_bytes = 0;
            let trimmed = line[safe..].to_owned();
            self.total_bytes = trimmed.len();
            self.lines.push_back(trimmed);
            return;
        }
        while self.lines.len() >= MAX_STDERR_LINES
            || self.total_bytes.saturating_add(len) > MAX_STDERR_BYTES
        {
            let Some(old) = self.lines.pop_front() else {
                break;
            };
            self.total_bytes = self.total_bytes.saturating_sub(old.len());
        }
        self.total_bytes = self.total_bytes.saturating_add(len);
        self.lines.push_back(line);
    }

    fn snapshot(&self) -> Vec<String> {
        self.lines.iter().cloned().collect()
    }
}

#[derive(Clone)]
pub struct StderrBuffer {
    inner: Arc<Mutex<StderrRing>>,
    linux_pid: Arc<AtomicU32>,
    generation: Arc<AtomicU64>,
}

impl StderrBuffer {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(Mutex::new(StderrRing::default())),
            linux_pid: Arc::new(AtomicU32::new(0)),
            generation: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn push_line(&self, line: String) {
        if let Some(pid) = line
            .trim()
            .strip_prefix(WSL_PID_MARKER)
            .and_then(|s| s.parse::<u32>().ok())
            .filter(|&pid| pid > 0)
        {
            self.linux_pid.store(pid, Ordering::Release);
            return;
        }
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).push(line);
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn tail(&self) -> Vec<String> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).snapshot()
    }

    pub fn linux_pid(&self) -> Option<u32> {
        let pid = self.linux_pid.load(Ordering::Acquire);
        (pid > 0).then_some(pid)
    }
}

impl Default for StderrBuffer {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone)]
pub struct SpawnSpec {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub location: Location,
    pub env: Vec<(String, String)>,
}

#[cfg(windows)]
struct JobGuard(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl JobGuard {
    fn attach(raw_process: *mut std::ffi::c_void) -> Result<Self, LspError> {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use std::ptr;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        let job_raw = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if job_raw.is_null() {
            return Err(LspError::Spawn(std::io::Error::last_os_error().to_string()));
        }
        let job = unsafe { OwnedHandle::from_raw_handle(job_raw) };
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let ok = unsafe {
            SetInformationJobObject(
                job.as_raw_handle(),
                JobObjectExtendedLimitInformation,
                (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(),
                size_of_val(&limits) as u32,
            )
        };
        if ok == 0 {
            return Err(LspError::Spawn(std::io::Error::last_os_error().to_string()));
        }
        let assigned = unsafe { AssignProcessToJobObject(job.as_raw_handle(), raw_process) };
        if assigned == 0 {
            return Err(LspError::Spawn(std::io::Error::last_os_error().to_string()));
        }
        Ok(Self(job))
    }
}

pub struct LspProcess {
    child: Child,
    pid: Option<u32>,
    #[cfg(windows)]
    job: Option<JobGuard>,
    pub stderr: StderrBuffer,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
}

impl LspProcess {
    pub fn spawn(spec: &SpawnSpec) -> Result<Self, LspError> {
        let mut std_cmd = match &spec.location {
            Location::Native => build_native_std_command(spec)?,
            Location::Wsl { distro } => build_wsl_std_command(spec, distro)?,
        };
        std_cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            std_cmd.process_group(0);
        }

        let mut cmd = Command::from(std_cmd);
        let mut child = cmd
            .spawn()
            .map_err(|err| LspError::Spawn(format!("{}: {err}", spec.program)))?;

        #[cfg(windows)]
        let job = {
            let Some(raw) = child.raw_handle() else {
                let _ = child.start_kill();
                return Err(LspError::Spawn("子プロセスハンドルを取得できませんでした".into()));
            };
            match JobGuard::attach(raw) {
                Ok(guard) => Some(guard),
                Err(err) => {
                    let _ = child.start_kill();
                    return Err(err);
                }
            }
        };

        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let stderr = StderrBuffer::new();
        if let Some(pipe) = stderr_pipe {
            let sink = stderr.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(pipe).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    sink.push_line(line);
                }
            });
        }

        Ok(Self {
            child,
            pid,
            #[cfg(windows)]
            job,
            stderr,
            stdin,
            stdout,
        })
    }

    pub fn take_io(&mut self) -> Result<(BufReader<ChildStdout>, BufWriter<ChildStdin>), LspError> {
        let stdout = self
            .stdout
            .take()
            .ok_or_else(|| LspError::Protocol("stdout は既に取得済みです".into()))?;
        let stdin = self
            .stdin
            .take()
            .ok_or_else(|| LspError::Protocol("stdin は既に取得済みです".into()))?;
        Ok((BufReader::new(stdout), BufWriter::new(stdin)))
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn linux_pid(&self) -> Option<u32> {
        self.stderr.linux_pid()
    }

    pub async fn wait_exit(&mut self, grace: Duration) -> bool {
        tokio::time::timeout(grace, self.child.wait())
            .await
            .is_ok_and(|res| res.is_ok())
    }

    pub async fn terminate(&mut self, grace: Duration) {
        #[cfg(unix)]
        if let Some(pid) = self.pid {
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGTERM);
            }
            if tokio::time::timeout(grace, self.child.wait())
                .await
                .is_ok()
            {
                self.pid = None;
                return;
            }
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
            let _ = tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await;
            self.pid = None;
        }
        #[cfg(windows)]
        {
            // Dropping the JobObject terminates the entire process tree (including wsl.exe).
            let _ = grace;
            drop(self.job.take());
            let _ = self.child.start_kill();
            let _ = tokio::time::timeout(Duration::from_millis(500), self.child.wait()).await;
            self.pid = None;
        }
    }
}

impl Drop for LspProcess {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(pid) = self.pid.take() {
            unsafe {
                libc::kill(-(pid as libc::pid_t), libc::SIGKILL);
            }
        }
        #[cfg(windows)]
        {
            drop(self.job.take());
        }
        let _ = self.child.start_kill();
    }
}

fn build_native_std_command(spec: &SpawnSpec) -> Result<std::process::Command, LspError> {
    #[cfg(windows)]
    let program_path = crate::providers::provider_login::windows_stdio_program(&spec.program)
        .ok_or_else(|| LspError::NotFound(spec.program.clone()))?;
    #[cfg(not(windows))]
    let program_path = PathBuf::from(&spec.program);

    let mut cmd = crate::sys::cmd(&program_path);
    cmd.args(&spec.args);
    if !spec.cwd.as_os_str().is_empty() {
        cmd.current_dir(&spec.cwd);
    }
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }
    Ok(cmd)
}

fn build_wsl_std_command(spec: &SpawnSpec, distro: &str) -> Result<std::process::Command, LspError> {
    location::validate_location(&spec.location, HostOs::current())
        .map_err(|err| LspError::Unsupported(err.to_string()))?;
    #[cfg(windows)]
    {
        let login_path = location::try_wsl_login_path(distro)
            .map_err(|err| LspError::Spawn(err.to_string()))?;
        let linux_cwd =
            location::location_cwd(&spec.cwd.to_string_lossy(), &spec.location, HostOs::Windows)
                .map_err(|err| LspError::InvalidUri(err.to_string()))?;
        let args = build_wsl_launch_args(
            distro,
            Some(&linux_cwd),
            login_path.as_deref(),
            &spec.program,
            &spec.args,
            &spec.env,
        );
        let mut cmd = crate::sys::cmd("wsl.exe");
        cmd.args(args);
        Ok(cmd)
    }
    #[cfg(not(windows))]
    {
        let _ = distro;
        Err(LspError::Unsupported("WSL は Windows ホストでのみ利用できます".into()))
    }
}

#[cfg(any(windows, test))]
pub(crate) fn build_wsl_launch_args(
    distro: &str,
    linux_cwd: Option<&str>,
    login_path: Option<&str>,
    program: &str,
    program_args: &[String],
    env: &[(String, String)],
) -> Vec<String> {
    let mut args = vec!["-d".to_owned(), distro.to_owned()];
    if let Some(cwd) = linux_cwd {
        args.push("--cd".to_owned());
        args.push(cwd.to_owned());
    }
    args.push("--exec".to_owned());
    let has_env = login_path.is_some() || !env.is_empty();
    if has_env {
        args.push("env".to_owned());
        if let Some(path) = login_path {
            args.push(format!("PATH={path}"));
        }
        for (k, v) in env {
            args.push(format!("{k}={v}"));
        }
    }
    args.push("/bin/sh".to_owned());
    args.push("-c".to_owned());
    args.push(WSL_LSP_WRAPPER.replace('\r', ""));
    args.push("hisyocode-lsp".to_owned());
    args.push(program.to_owned());
    args.extend(program_args.iter().cloned());
    args
}

/// Write a single JSON-RPC 2.0 message using `Content-Length` framing.
pub async fn write_message<W: AsyncWrite + Unpin>(
    writer: &mut BufWriter<W>,
    msg: &Value,
) -> Result<(), LspError> {
    let body = serde_json::to_vec(msg).map_err(|err| LspError::Protocol(err.to_string()))?;
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).await?;
    writer.write_all(&body).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a single JSON-RPC 2.0 message using `Content-Length` framing.
/// Returns `Ok(None)` on clean EOF before any header line.
pub async fn read_message<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
) -> Result<Option<Value>, LspError> {
    let mut content_length: Option<usize> = None;
    let mut line = String::new();
    let mut saw_header = false;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await?;
        if n == 0 {
            if !saw_header {
                return Ok(None);
            }
            return Err(LspError::Closed);
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw_header {
                break;
            }
            continue;
        }
        saw_header = true;
        if let Some((name, value)) = trimmed.split_once(':') {
            if name.trim().eq_ignore_ascii_case("content-length") {
                let len = value
                    .trim()
                    .parse::<usize>()
                    .map_err(|err| LspError::Protocol(format!("不正な Content-Length: {err}")))?;
                if len > MAX_CONTENT_LENGTH {
                    return Err(LspError::Protocol("LSP メッセージが大きすぎます".into()));
                }
                content_length = Some(len);
            }
        }
    }
    let len = content_length
        .ok_or_else(|| LspError::Protocol("Content-Length ヘッダがありません".into()))?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).await?;
    let value: Value =
        serde_json::from_slice(&body).map_err(|err| LspError::Protocol(err.to_string()))?;
    Ok(Some(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stderr_ring_extracts_wsl_pid_and_enforces_limits() {
        let buf = StderrBuffer::new();
        buf.push_line("__HISYOCODE_LSP_PID__4242".into());
        assert_eq!(buf.linux_pid(), Some(4242));
        assert!(buf.tail().is_empty());

        for i in 0..250 {
            buf.push_line(format!("line-{i}"));
        }
        let tail = buf.tail();
        assert_eq!(tail.len(), MAX_STDERR_LINES);
        assert_eq!(tail.first().map(String::as_str), Some("line-50"));
        assert_eq!(tail.last().map(String::as_str), Some("line-249"));

        buf.push_line("x".repeat(MAX_STDERR_BYTES + 128));
        let tail = buf.tail();
        assert_eq!(tail.len(), 1);
        assert_eq!(tail[0].len(), MAX_STDERR_BYTES);
    }

    #[test]
    fn wsl_launch_args_avoid_login_shell_and_pass_resolved_path() {
        let args = build_wsl_launch_args(
            "Ubuntu",
            Some("/home/me/proj"),
            Some("/home/me/.cargo/bin:/usr/bin"),
            "rust-analyzer",
            &[],
            &[("FOO".into(), "bar".into())],
        );
        assert!(args.contains(&"-d".to_owned()));
        assert!(args.contains(&"Ubuntu".to_owned()));
        assert!(args.contains(&"--cd".to_owned()));
        assert!(args.contains(&"/home/me/proj".to_owned()));
        assert!(args.contains(&"PATH=/home/me/.cargo/bin:/usr/bin".to_owned()));
        assert!(args.contains(&"FOO=bar".to_owned()));
        assert!(!args.iter().any(|a| a == "-lc" || a == "-lic"));
        assert!(args.iter().any(|a| a.contains("setsid")));
    }
}
