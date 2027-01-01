//! Local process usage. Sampling does OS I/O and belongs on a background thread.

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
use std::collections::{HashMap, VecDeque};
use std::time::Instant;

use crate::agent::{ProviderId, ThreadId};

#[cfg(any(target_os = "linux", target_os = "macos", test))]
mod gpu;
#[cfg(target_os = "linux")]
mod linux_gpu;
#[cfg(any(target_os = "linux", windows, test))]
mod procfs;
#[cfg(any(target_os = "macos", test))]
mod macos;
#[cfg(windows)]
mod windows;

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentProcess {
    pub pid: u32,
    pub provider: ProviderId,
    pub thread: ThreadId,
    pub title: Option<String>,
    pub native_session_id: Option<String>,
    pub location: crate::agent::location::Location,
    pub guest_pid: Option<u32>,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Usage {
    pub cpu: Option<f64>,
    pub memory: Option<u64>,
    pub resident: Option<u64>,
    pub private_memory: Option<u64>,
    pub gpu: Option<f64>,
    pub gpu_memory: Option<u64>,
}

impl std::iter::Sum for Usage {
    fn sum<I: Iterator<Item = Self>>(iter: I) -> Self {
        fn add<T: std::ops::Add<Output = T>>(a: Option<T>, b: Option<T>) -> Option<T> {
            match (a, b) {
                (Some(a), Some(b)) => Some(a + b),
                (a, b) => a.or(b),
            }
        }
        iter.fold(Self::default(), |a, b| Self {
            cpu: add(a.cpu, b.cpu),
            memory: add(a.memory, b.memory),
            resident: add(a.resident, b.resident),
            private_memory: add(a.private_memory, b.private_memory),
            gpu: add(a.gpu, b.gpu),
            gpu_memory: add(a.gpu_memory, b.gpu_memory),
        })
    }
}

#[derive(Clone, Debug)]
pub enum Owner {
    App,
    Server,
    Agent(AgentProcess),
    WslVm,
}

#[derive(Clone, Debug)]
pub struct Process {
    pub pid: u32,
    pub name: String,
    pub owner: Owner,
    pub usage: Usage,
}

pub struct Domain {
    pub distro: Option<String>,
    pub at: Instant,
    pub used_memory: Option<u64>,
    pub total_memory: Option<u64>,
    pub processes: Vec<Process>,
}

pub struct Sample {
    pub host: Domain,
    pub guests: Vec<std::sync::Arc<Domain>>,
}

/// Read the resident set size (bytes) of a single local process.
pub fn process_rss_bytes(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        return procfs::process_rss_bytes(pid);
    }
    #[cfg(target_os = "macos")]
    {
        return macos::process_rss_bytes(pid);
    }
    #[cfg(windows)]
    {
        return windows::process_rss_bytes(pid);
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        None
    }
}

#[cfg(any(windows, test))]
const WSL_MULTI_RSS_SCRIPT: &str = r#"for p in "$@"; do awk -v pid="$p" '/^VmRSS:/ {print pid, $0; exit}' "/proc/$p/status" 2>/dev/null; done"#;

#[cfg(any(windows, test))]
fn parse_wsl_multi_rss(text: &str) -> HashMap<u32, u64> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        let Some((pid_str, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let Ok(pid) = pid_str.parse::<u32>() else {
            continue;
        };
        if pid == 0 {
            continue;
        }
        if let Some(bytes) = procfs::kilobytes(rest.trim(), "VmRSS:") {
            out.insert(pid, bytes);
        }
    }
    out
}

/// Read the resident set size (bytes) of multiple Linux processes inside a WSL2 distribution
/// using a single `wsl.exe` invocation.
pub fn wsl_processes_rss_bytes(distro: &str, linux_pids: &[u32]) -> HashMap<u32, u64> {
    if linux_pids.is_empty() || crate::agent::location::validate_distro(distro).is_err() {
        return HashMap::new();
    }
    let mut unique = Vec::with_capacity(linux_pids.len());
    for &pid in linux_pids {
        if pid != 0 && !unique.contains(&pid) {
            unique.push(pid);
        }
    }
    if unique.is_empty() {
        return HashMap::new();
    }
    #[cfg(windows)]
    {
        let mut args = Vec::with_capacity(7 + unique.len());
        args.extend([
            "--distribution".into(),
            distro.into(),
            "--exec".into(),
            "/bin/sh".into(),
            "-c".into(),
            WSL_MULTI_RSS_SCRIPT.into(),
            "rss".into(),
        ]);
        args.extend(unique.into_iter().map(|pid| pid.to_string()));
        let Ok(output) = crate::agent::location::capture_wsl_with_timeout(
            &args,
            std::time::Duration::from_secs(2),
        ) else {
            return HashMap::new();
        };
        let text = crate::agent::location::decode_wsl_text(&output);
        return parse_wsl_multi_rss(&text);
    }
    #[cfg(not(windows))]
    {
        let _ = (distro, unique);
        HashMap::new()
    }
}

/// Read the resident set size (bytes) of a Linux process inside a WSL2 distribution.
pub fn wsl_process_rss_bytes(distro: &str, linux_pid: u32) -> Option<u64> {
    wsl_processes_rss_bytes(distro, &[linux_pid]).remove(&linux_pid)
}

/// Return free heap pages on Linux and macOS after releasing rebuildable caches.
pub fn release_unused_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    unsafe {
        libc::malloc_trim(0);
    }
    #[cfg(target_os = "macos")]
    unsafe {
        extern "C" {
            fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
        }
        malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
    }
}

#[derive(Default)]
pub struct Sampler {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    cpu: CpuDeltas,
    #[cfg(target_os = "linux")]
    gpu: linux_gpu::Sampler,
    #[cfg(target_os = "macos")]
    gpu: macos::GpuSampler,
    #[cfg(target_os = "macos")]
    started: Option<Instant>,
    #[cfg(windows)]
    windows: windows::Sampler,
    thresholds: Thresholds,
}

impl Sampler {
    pub const SUPPORTED: bool = cfg!(any(target_os = "linux", target_os = "macos", windows));

    /// GPU readings can start external commands, so they are taken only for the detail view.
    pub fn sample(&mut self, agents: &[AgentProcess], gpu: bool) -> Sample {
        let at = Instant::now();
        #[cfg(target_os = "linux")]
        let sample = procfs::sample(at, &mut self.cpu, &mut self.gpu, agents, gpu);
        #[cfg(target_os = "macos")]
        let sample = macos::sample(
            at,
            *self.started.get_or_insert(at),
            &mut self.cpu,
            &mut self.gpu,
            agents,
            gpu,
        );
        // Windows reads every counter from one query without starting a process.
        #[cfg(windows)]
        let sample = {
            let _ = gpu;
            self.windows.sample(at, agents)
        };
        #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
        let sample = {
            let _ = (agents, gpu);
            Sample {
                host: Domain {
                    distro: None,
                    at,
                    used_memory: None,
                    total_memory: None,
                    processes: Vec::new(),
                },
                guests: Vec::new(),
            }
        };
        let app = sample
            .host
            .processes
            .iter()
            .find(|p| matches!(p.owner, Owner::App));
        if let Some(app) = app {
            self.thresholds.record(at, app);
        }
        sample
    }
}

/// 空きが足りなくなったもの。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Strain {
    Memory,
    Disk,
}

/// メモリとディスクの逼迫を見張る。入ったときに一度だけ知らせ、回復するまで繰り返さない。
#[derive(Default)]
pub struct StrainWatch {
    memory: bool,
    disk: bool,
}

impl StrainWatch {
    const MEMORY_ENTER_PCT: u64 = 90;
    const MEMORY_LEAVE_PCT: u64 = 85;
    const DISK_ENTER: u64 = 5 * 1024 * 1024 * 1024;
    const DISK_LEAVE: u64 = 7 * 1024 * 1024 * 1024;

    /// 新しく逼迫に入ったものを返す。取得できなかった値は前の判定を保つ。
    pub fn observe(&mut self, memory: Option<(u64, u64)>, disk_free: Option<u64>) -> Vec<Strain> {
        let mut entered = Vec::new();
        if let Some((used, total)) = memory.filter(|(_, total)| *total > 0) {
            let percent = used.saturating_mul(100) / total;
            if !self.memory && percent >= Self::MEMORY_ENTER_PCT {
                self.memory = true;
                entered.push(Strain::Memory);
            } else if self.memory && percent < Self::MEMORY_LEAVE_PCT {
                self.memory = false;
            }
        }
        if let Some(free) = disk_free {
            if !self.disk && free < Self::DISK_ENTER {
                self.disk = true;
                entered.push(Strain::Disk);
            } else if self.disk && free > Self::DISK_LEAVE {
                self.disk = false;
            }
        }
        entered
    }

    pub fn active(&self) -> Vec<Strain> {
        let mut active = Vec::new();
        if self.memory {
            active.push(Strain::Memory);
        }
        if self.disk {
            active.push(Strain::Disk);
        }
        active
    }
}

#[derive(Default)]
struct Thresholds {
    cpu_since: Option<Instant>,
    cpu_reported: bool,
    memory_high: bool,
    memory_reported_at: Option<Instant>,
}

impl Thresholds {
    fn record(&mut self, at: Instant, app: &Process) {
        use std::time::Duration;
        const CPU: f64 = 50.;
        const CPU_FOR: Duration = Duration::from_secs(10);
        const MEMORY_COOLDOWN: Duration = Duration::from_secs(60);
        const MEMORY: u64 = 2 * 1024 * 1024 * 1024;

        if app.usage.cpu.is_some_and(|cpu| cpu > CPU) {
            let since = *self.cpu_since.get_or_insert(at);
            if !self.cpu_reported && at.duration_since(since) >= CPU_FOR {
                self.cpu_reported = true;
                log_threshold(app, "cpu", &CPU.to_string(), CPU_FOR.as_secs());
            }
        } else {
            self.cpu_since = None;
            self.cpu_reported = false;
        }
        if let Some(bytes) = app.usage.memory {
            if bytes > MEMORY
                && !self.memory_high
                && self
                    .memory_reported_at
                    .is_none_or(|last| at.duration_since(last) >= MEMORY_COOLDOWN)
            {
                self.memory_reported_at = Some(at);
                log_threshold(app, "memory", &MEMORY.to_string(), 0);
            }
            self.memory_high = bytes > MEMORY;
        }
    }
}

fn log_threshold(app: &Process, metric: &str, limit: &str, seconds: u64) {
    let mut fields = vec![
        ("pid", app.pid.to_string()),
        ("metric", metric.to_owned()),
        ("threshold", limit.to_owned()),
        ("duration_s", seconds.to_string()),
    ];
    if let Some(cpu) = app.usage.cpu {
        fields.push(("cpu_pct", format!("{cpu:.1}")));
    }
    if let Some(bytes) = app.usage.memory {
        fields.push(("memory_bytes", bytes.to_string()));
    }
    let fields: Vec<_> = fields
        .iter()
        .map(|(key, value)| (*key, value.as_str()))
        .collect();
    crate::dlog::kv("resources.threshold", &fields);
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
struct Entry {
    parent: u32,
    name: String,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
type ProcessTable = HashMap<u32, Entry>;

/// Assign each descendant to its nearest explicitly owned root, at most once.
#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
fn owned_processes(table: &ProcessTable, roots: Vec<(u32, Owner)>) -> Vec<(u32, Owner)> {
    let explicit: HashMap<_, _> = roots
        .into_iter()
        .filter(|(pid, _)| table.contains_key(pid))
        .collect();
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    for (&pid, entry) in table {
        children.entry(entry.parent).or_default().push(pid);
    }
    let mut pending = VecDeque::from_iter(explicit.iter().map(|(&pid, owner)| (pid, owner)));
    let mut owners = HashMap::new();
    while let Some((pid, owner)) = pending.pop_front() {
        if owners.insert(pid, owner).is_some() {
            continue;
        }
        if let Some(children) = children
            .get(&pid)
            .filter(|_| matches!(owner, Owner::Agent(_)))
        {
            pending.extend(
                children
                    .iter()
                    .filter(|child| !explicit.contains_key(child))
                    .map(|&child| (child, owner)),
            );
        }
    }
    let mut owned: Vec<_> = owners
        .into_iter()
        .map(|(pid, owner)| (pid, owner.clone()))
        .collect();
    owned.sort_unstable_by_key(|(pid, _)| *pid);
    owned
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
#[derive(Default)]
struct CpuDeltas {
    previous: HashMap<u32, (u64, u64)>,
    current: HashMap<u32, (u64, u64)>,
    previous_system: Option<u64>,
}

#[cfg(any(target_os = "linux", target_os = "macos", windows, test))]
impl CpuDeltas {
    fn process(&mut self, pid: u32, born: u64, ticks: u64, system: Option<u64>) -> Option<f64> {
        self.current.insert(pid, (born, ticks));
        let (previous_born, previous_ticks) = *self.previous.get(&pid)?;
        let system_delta = system?.checked_sub(self.previous_system?)?;
        (born == previous_born && system_delta > 0)
            .then(|| {
                ticks
                    .checked_sub(previous_ticks)
                    .map(|delta| delta as f64 * 100. / system_delta as f64)
            })
            .flatten()
    }

    fn finish(&mut self, system: Option<u64>) {
        std::mem::swap(&mut self.previous, &mut self.current);
        self.current.clear();
        self.previous_system = system;
    }
}

#[cfg(any(windows, test))]
fn pdh_pid(instance: &str, engine_3d: bool) -> Option<u32> {
    let (pid, suffix) = instance.strip_prefix("pid_")?.split_once('_')?;
    // PDH appends #n if multiple instances have the same name.
    let suffix = suffix.split('#').next()?;
    if engine_3d && !suffix.ends_with("_engtype_3D") && !suffix.ends_with("_engtype_3d") {
        return None;
    }
    pid.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn gpu_commands_run_only_for_the_detail_view() {
        let mut sampler = Sampler::default();
        let mut commands = |detail| {
            let before = gpu::COMMANDS.get();
            sampler.sample(&[], detail);
            gpu::COMMANDS.get() - before
        };
        assert_eq!(commands(false), 0);
        assert!(commands(true) > 0);
        assert_eq!(commands(false), 0);
    }

    #[test]
    fn strain_is_reported_once_until_it_recovers() {
        const GIB: u64 = 1024 * 1024 * 1024;
        let mut watch = StrainWatch::default();
        assert!(watch.observe(Some((80, 100)), Some(50 * GIB)).is_empty());
        assert_eq!(watch.observe(Some((92, 100)), Some(4 * GIB)), [Strain::Memory, Strain::Disk]);
        assert!(watch.observe(Some((95, 100)), Some(3 * GIB)).is_empty());
        assert!(watch.observe(Some((87, 100)), Some(6 * GIB)).is_empty());
        assert_eq!(watch.active(), [Strain::Memory, Strain::Disk]);
        assert!(watch.observe(Some((80, 100)), Some(8 * GIB)).is_empty());
        assert!(watch.active().is_empty());
        assert_eq!(watch.observe(Some((91, 100)), None), [Strain::Memory]);
    }

    #[test]
    fn cpu_deltas_use_all_logical_cpus_and_ignore_reused_pids() {
        let mut cpu = CpuDeltas::default();
        assert_eq!(cpu.process(10, 42, 400, Some(1_000)), None);
        assert_eq!(cpu.process(11, 43, 300, Some(1_000)), None);
        cpu.finish(Some(1_000));
        assert_eq!(cpu.process(10, 42, 500, Some(1_400)), Some(25.));
        assert_eq!(cpu.process(11, 44, 600, Some(1_400)), None);
        cpu.finish(Some(1_400));
        assert_eq!(cpu.process(10, 42, 501, Some(1_400)), None);
        assert_eq!(cpu.process(10, 42, 490, Some(1_800)), None);
    }

    #[test]
    fn pdh_instances_parse_exact_pid_and_3d_engine() {
        let gpu = "pid_123_luid_0x00000000_0x000134D0_phys_0_eng_0_engtype_3D#1";
        assert_eq!(pdh_pid(gpu, true), Some(123));
        assert_eq!(pdh_pid(&gpu.replace("3D", "Copy"), true), None);
        assert_eq!(
            pdh_pid("pid_1234_luid_0x00000000_0x000134D0_phys_0", false),
            Some(1234)
        );
        assert_eq!(pdh_pid("pid_123a_luid_0", false), None);
    }

    #[test]
    fn nested_roots_do_not_double_count_descendants() {
        let table = [
            (1, 0, "hisyocode"),
            (2, 1, "server"),
            (3, 2, "child"),
            (4, 3, "helper"),
            (5, 0, "other"),
        ]
        .into_iter()
        .map(|(pid, parent, name)| {
            (
                pid,
                Entry {
                    parent,
                    name: name.into(),
                },
            )
        })
        .collect();
        let agent = |pid| {
            Owner::Agent(AgentProcess {
                pid,
                provider: ProviderId("codex".into()),
                thread: ThreadId(pid.to_string()),
                title: None,
                native_session_id: None,
                location: crate::agent::location::Location::Native,
                guest_pid: None,
            })
        };
        let rows = owned_processes(&table, vec![(1, Owner::App), (2, agent(2)), (3, agent(3))]);
        assert_eq!(
            rows.iter().map(|(pid, _)| *pid).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert!(matches!(&rows[3].1, Owner::Agent(agent) if agent.pid == 3));
    }

    #[cfg(any(target_os = "linux", target_os = "macos", windows))]
    #[test]
    fn process_rss_bytes_reports_current_process() {
        assert_eq!(process_rss_bytes(0), None);
        assert!(process_rss_bytes(std::process::id()).is_some_and(|b| b > 0));
        assert_eq!(wsl_process_rss_bytes("Ubuntu", 0), None);
        assert!(wsl_processes_rss_bytes("Ubuntu", &[]).is_empty());
        assert!(wsl_processes_rss_bytes("Ubuntu", &[0]).is_empty());
    }

    #[test]
    fn parse_wsl_multi_rss_extracts_multiple_pids() {
        let sample = "101 VmRSS:\t    2048 kB\n202 VmRSS:\t    512 kB\nbad line\n0 VmRSS:\t    10 kB\n";
        let parsed = parse_wsl_multi_rss(sample);
        assert_eq!(parsed.get(&101), Some(&(2048 * 1024)));
        assert_eq!(parsed.get(&202), Some(&(512 * 1024)));
        assert_eq!(parsed.len(), 2);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_multi_rss_script_reads_multiple_live_pids_in_one_call() {
        let pid = std::process::id();
        let mut child = crate::sys::cmd("sleep").arg("10").spawn().unwrap();
        let child_pid = child.id();
        let output = crate::sys::cmd("/bin/sh")
            .args([
                "-c",
                WSL_MULTI_RSS_SCRIPT,
                "rss",
                &pid.to_string(),
                &child_pid.to_string(),
            ])
            .output();
        let _ = child.kill();
        let _ = child.wait();
        let output = output.unwrap();
        assert!(output.status.success());
        let parsed = parse_wsl_multi_rss(&String::from_utf8_lossy(&output.stdout));
        assert!(parsed.get(&pid).is_some_and(|&b| b > 0));
        assert!(parsed.get(&child_pid).is_some_and(|&b| b > 0));
    }
}
