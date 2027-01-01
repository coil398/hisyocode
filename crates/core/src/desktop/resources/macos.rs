#[cfg(target_os = "macos")]
use super::{
    owned_processes, AgentProcess, CpuDeltas, Domain, Entry, Owner, Process, ProcessTable, Sample,
    Usage,
};
use super::gpu;
use std::collections::HashMap;
#[cfg(target_os = "macos")]
use std::{mem::MaybeUninit, path::Path, sync::OnceLock, time::Instant};

#[cfg(target_os = "macos")]
#[repr(C)]
struct MachTimebase {
    numer: u32,
    denom: u32,
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn mach_timebase_info(info: *mut MachTimebase) -> libc::kern_return_t;
    fn mach_host_self() -> libc::mach_port_t;
    // mach_task_self() in the SDK expands to this port name.
    static mach_task_self_: libc::mach_port_t;
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

fn cpu_nanos(ticks: u64, numerator: u32, denominator: u32) -> Option<u64> {
    let nanos = (u128::from(ticks) * u128::from(numerator)).checked_div(u128::from(denominator))?;
    u64::try_from(nanos).ok()
}

fn process_name(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn memory_bytes(
    internal: u32,
    purgeable: u32,
    wired: u32,
    compressed: u32,
    page_size: u64,
) -> Option<u64> {
    let pages =
        u64::from(internal.saturating_sub(purgeable)) + u64::from(wired) + u64::from(compressed);
    pages.checked_mul(page_size)
}

#[cfg(target_os = "macos")]
pub(super) fn sample(
    at: Instant,
    started: Instant,
    cpu: &mut CpuDeltas,
    gpu: &mut GpuSampler,
    agents: &[AgentProcess],
    read_gpu: bool,
) -> Sample {
    static TIMEBASE: OnceLock<Option<(u32, u32)>> = OnceLock::new();
    let timebase = TIMEBASE.get_or_init(|| {
        let mut info = MaybeUninit::<MachTimebase>::uninit();
        // mach_timebase_info initializes the struct on success.
        unsafe {
            if mach_timebase_info(info.as_mut_ptr()) != libc::KERN_SUCCESS {
                return None;
            }
            let info = info.assume_init();
            Some((info.numer, info.denom))
        }
    });
    let elapsed = at.duration_since(started).as_nanos();
    // CpuDeltas divides by the CPU time available across all logical CPUs.
    let system = std::thread::available_parallelism()
        .ok()
        .and_then(|count| u64::try_from(elapsed * count.get() as u128).ok());
    let mut table = ProcessTable::new();
    let mut stats = HashMap::new();
    let mut roots = vec![(std::process::id(), Owner::App)];
    for pid in all_pids() {
        let mut info = MaybeUninit::<libc::proc_taskallinfo>::uninit();
        let size = size_of::<libc::proc_taskallinfo>() as libc::c_int;
        // Exited or inaccessible processes return a short result or an error.
        let info = unsafe {
            let read = libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTASKALLINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            );
            if read != size {
                continue;
            }
            info.assume_init()
        };
        let pid = pid as u32;
        let bsd = info.pbsd;
        let task = info.ptinfo;
        let name = process_name(&bsd.pbi_name.map(|byte| byte as u8));
        let name = if name.is_empty() {
            process_name(&bsd.pbi_comm.map(|byte| byte as u8))
        } else {
            name
        };
        if name.starts_with("hisyocode-serve") && server_executable(pid) {
            roots.push((pid, Owner::Server));
        }
        table.insert(
            pid,
            Entry {
                parent: bsd.pbi_ppid,
                name,
            },
        );
        let born = bsd.pbi_start_tvsec * 1_000_000 + bsd.pbi_start_tvusec;
        let ticks = task.pti_total_user.saturating_add(task.pti_total_system);
        stats.insert(pid, (born, ticks, task.pti_resident_size));
    }
    roots.extend(
        agents
            .iter()
            .filter(|agent| matches!(agent.location, crate::agent::location::Location::Native))
            .map(|agent| (agent.pid, Owner::Agent(agent.clone()))),
    );
    let mut processes: Vec<_> = owned_processes(&table, roots)
        .into_iter()
        .map(|(pid, owner)| {
            let (born, ticks, rss) = stats[&pid];
            let memory = process_footprint(pid).unwrap_or(rss);
            let cpu_pct = timebase
                .and_then(|(numer, denom)| cpu_nanos(ticks, numer, denom))
                .and_then(|nanos| cpu.process(pid, born, nanos, system));
            Process {
                pid,
                name: table[&pid].name.clone(),
                owner,
                usage: Usage {
                    cpu: cpu_pct,
                    memory: Some(memory),
                    resident: Some(rss),
                    ..Usage::default()
                },
            }
        })
        .collect();
    cpu.finish(system);
    let registry = read_gpu.then(|| gpu::command_output(
        "/usr/sbin/ioreg",
        &["-r", "-l", "-w0", "-c", "IOAccelerator"],
    )).flatten();
    gpu.sample(elapsed as u64, &mut processes, &stats, registry.as_deref());
    Sample {
        host: Domain {
            distro: None,
            at,
            used_memory: used_memory(),
            total_memory: total_memory(),
            processes,
        },
        guests: Vec::new(),
    }
}

#[cfg(target_os = "macos")]
pub(super) fn process_rss_bytes(pid: u32) -> Option<u64> {
    let mut info = MaybeUninit::<libc::proc_taskallinfo>::uninit();
    let size = size_of::<libc::proc_taskallinfo>() as libc::c_int;
    let read = unsafe {
        libc::proc_pidinfo(
            pid as libc::c_int,
            libc::PROC_PIDTASKALLINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    (read == size).then(|| unsafe { info.assume_init().ptinfo.pti_resident_size })
}

#[cfg(target_os = "macos")]
fn process_footprint(pid: u32) -> Option<u64> {
    let mut usage = MaybeUninit::<libc::rusage_info_v2>::uninit();
    let result = unsafe {
        libc::proc_pid_rusage(
            pid as libc::c_int,
            libc::RUSAGE_INFO_V2,
            usage.as_mut_ptr().cast(),
        )
    };
    (result == 0).then(|| unsafe { usage.assume_init().ri_phys_footprint })
}

#[derive(Default)]
pub(super) struct GpuSampler {
    clients: gpu::Deltas<(u32, u64, u64)>,
}

impl GpuSampler {
    #[cfg(target_os = "macos")]
    fn sample(
        &mut self,
        elapsed: u64,
        rows: &mut [Process],
        stats: &HashMap<u32, (u64, u64, u64)>,
        registry: Option<&str>,
    ) {
        let clients = registry.map_or_else(HashMap::new, ioreg_clients);
        for row in rows {
            if let Some(clients) = clients.get(&row.pid) {
                row.usage.gpu = self.process(row.pid, stats[&row.pid].0, elapsed, clients);
            }
        }
        self.clients.finish();
    }

    fn process(
        &mut self,
        pid: u32,
        born: u64,
        elapsed: u64,
        clients: &HashMap<u64, u64>,
    ) -> Option<f64> {
        clients
            .iter()
            .filter_map(|(&id, &nanos)| self.clients.usage((pid, born, id), nanos, elapsed, 1))
            .reduce(|total, value| total + value)
    }
}

fn ioreg_clients(text: &str) -> HashMap<u32, HashMap<u64, u64>> {
    let mut clients = HashMap::<u32, HashMap<u64, u64>>::new();
    for node in text.split("+-o ").skip(1) {
        let mut lines = node.lines();
        let Some(id) = lines.next().and_then(|line| {
            let (_, id) = line.split_once(", id 0x")?;
            u64::from_str_radix(id.split_once(',')?.0, 16).ok()
        }) else {
            continue;
        };
        let mut pid = None;
        let mut direct_time = None;
        let mut app_time = None;
        for line in lines {
            let line = line.trim_start_matches([' ', '|']);
            if let Some(creator) = line.strip_prefix("\"IOUserClientCreator\" = \"pid ") {
                pid = creator
                    .split_once(',')
                    .and_then(|(pid, _)| pid.parse::<u32>().ok());
            } else if let Some(nanos) = line.strip_prefix("\"accumulatedGPUTime\" = ") {
                direct_time = nanos.parse::<u64>().ok();
            } else if let Some(usage) = line.strip_prefix("\"AppUsage\" = ") {
                app_time = usage
                    .split("\"accumulatedGPUTime\"=")
                    .skip(1)
                    .filter_map(|field| field.split([',', '}']).next()?.parse::<u64>().ok())
                    .reduce(u64::saturating_add);
            }
        }
        // PerformanceStatistics describes the accelerator as a whole, not its user clients.
        if let (Some(pid), Some(nanos)) = (pid, direct_time.or(app_time)) {
            clients.entry(pid).or_default().insert(id, nanos);
        }
    }
    clients
}

#[cfg(target_os = "macos")]
fn all_pids() -> Vec<libc::pid_t> {
    // A null buffer requests the count. Allow for processes started between calls.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0; count as usize + 128];
    let bytes = std::mem::size_of_val(pids.as_slice()) as libc::c_int;
    let count = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(count.max(0) as usize);
    pids.retain(|&pid| pid > 0);
    pids
}

#[cfg(target_os = "macos")]
fn server_executable(pid: u32) -> bool {
    let mut path = [0; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe { libc::proc_pidpath(pid as _, path.as_mut_ptr().cast(), path.len() as _) };
    len > 0 && Path::new(&process_name(&path)).ends_with("hisyocode-server")
}

#[cfg(target_os = "macos")]
fn total_memory() -> Option<u64> {
    static TOTAL: OnceLock<Option<u64>> = OnceLock::new();
    *TOTAL.get_or_init(|| {
        let mut capacity = 0u64;
        let mut size = size_of::<u64>();
        let result = unsafe {
            libc::sysctlbyname(
                c"hw.memsize".as_ptr(),
                (&mut capacity as *mut u64).cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        (result == 0 && size == size_of::<u64>() && capacity > 0).then_some(capacity)
    })
}

#[cfg(target_os = "macos")]
fn used_memory() -> Option<u64> {
    // Start with zeroed trailing fields for kernels with an older vm_statistics64 layout.
    let mut stats = MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    let result = unsafe {
        let host = mach_host_self();
        let result = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            stats.as_mut_ptr().cast(),
            &mut count,
        );
        mach_port_deallocate(mach_task_self_, host);
        result
    };
    let required =
        std::mem::offset_of!(libc::vm_statistics64, internal_page_count) + size_of::<u32>();
    if result != libc::KERN_SUCCESS || (count as usize) * size_of::<libc::integer_t>() < required {
        crate::dlog::kv(
            "resources.macos.memory",
            &[
                ("status", &result.to_string()),
                ("count", &count.to_string()),
            ],
        );
        return None;
    }
    let stats = unsafe { stats.assume_init() };
    let page_size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    memory_bytes(
        stats.internal_page_count,
        stats.purgeable_count,
        stats.wire_count,
        stats.compressor_page_count,
        u64::try_from(page_size).ok()?,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn darwin_ioreg_attributes_gpu_time_to_live_clients_only() {
        let registry = r#"
+-o AGXAccelerator <class AGXAccelerator, id 0x100, registered>
  |   "PerformanceStatistics" = {"Device Utilization %"=100}
  +-o AGXDeviceUserClient <class AGXDeviceUserClient, id 0x101, !registered>
  |   "AppUsage" = ({"API"="Metal","accumulatedGPUTime"=200},{"API"="Metal","accumulatedGPUTime"=100})
  |   "IOUserClientCreator" = "pid 42, WindowServer"
  | +-o AGXSharedUserClient <class AGXSharedUserClient, id 0x102, !registered>
  |     "IOUserClientCreator" = "pid 42, WindowServer"
  +-o IOAccelDevice2 <class IOAccelDevice2, id 0x103, !registered>
      "IOUserClientCreator" = "pid 42, WindowServer"
      "accumulatedGPUTime" = 700
  +-o AGXDeviceUserClient <class AGXDeviceUserClient, id 0x104, !registered>
      "IOUserClientCreator" = "pid 43, idle"
      "AppUsage" = ({"accumulatedGPUTime"=0})
"#;
        let clients = ioreg_clients(registry);
        assert_eq!(clients[&42], HashMap::from([(0x101, 300), (0x103, 700)]));
        assert_eq!(clients[&43], HashMap::from([(0x104, 0)]));

        let mut gpu = GpuSampler::default();
        assert_eq!(gpu.process(42, 1, 1000, &clients[&42]), None);
        assert_eq!(gpu.process(43, 1, 1000, &clients[&43]), None);
        gpu.clients.finish();
        // The second client closed. Its old accumulated time must not cancel the first client's work.
        assert_eq!(gpu.process(42, 1, 2000, &HashMap::from([(0x101, 550)])), Some(25.));
        assert_eq!(gpu.process(43, 1, 2000, &clients[&43]), Some(0.));
    }

    #[test]
    fn darwin_ticks_convert_to_nanoseconds() {
        assert_eq!(cpu_nanos(24, 125, 3), Some(1000));
        assert_eq!(cpu_nanos(24, 1, 0), None);
        assert_eq!(cpu_nanos(u64::MAX, 125, 3), None);
    }

    #[test]
    fn darwin_process_names_end_at_nul() {
        assert_eq!(
            process_name(b"hisyocode-server\0unused"),
            "hisyocode-server"
        );
        assert_eq!(process_name(b"full"), "full");
    }

    #[test]
    fn darwin_memory_excludes_purgeable_pages() {
        assert_eq!(memory_bytes(100, 10, 40, 20, 16_384), Some(150 * 16_384));
        assert_eq!(memory_bytes(3, 4, 2, 1, 4096), Some(3 * 4096));
    }
}
