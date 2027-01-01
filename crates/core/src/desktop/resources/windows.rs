use super::{
    owned_processes, pdh_pid, procfs, AgentProcess, CpuDeltas, Domain, Entry, Owner, Process,
    ProcessTable, Sample, Usage,
};
use crate::agent::location::{self, Location};
use std::collections::{BTreeMap, HashMap};
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Performance::*;
use windows_sys::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorCount, GetProcessTimes, OpenProcess, ALL_PROCESSOR_GROUPS,
    PROCESS_QUERY_LIMITED_INFORMATION,
};

#[derive(Default)]
pub(super) struct Sampler {
    origin: Option<Instant>,
    cpu: CpuDeltas,
    pdh: Option<Query>,
    guests: BTreeMap<String, Guest>,
    next_guest: usize,
    discover_at: Option<Instant>,
    discovered: Option<String>,
}

#[derive(Default)]
struct Guest {
    cpu: CpuDeltas,
    sample: Option<Arc<Domain>>,
}

impl Sampler {
    pub(super) fn sample(&mut self, at: Instant, agents: &[AgentProcess]) -> Sample {
        let cores = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
        let origin = *self.origin.get_or_insert(at);
        // GetProcessTimes counts 100 ns units. Normalize against all logical CPUs.
        let system =
            u64::try_from(at.duration_since(origin).as_nanos() / 100 * u128::from(cores)).ok();
        let table = process_table();
        let mut roots = vec![(std::process::id(), Owner::App)];
        roots.extend(
            agents
                .iter()
                .map(|agent| (agent.pid, Owner::Agent(agent.clone()))),
        );
        let mut has_vm = false;
        for (&pid, entry) in &table {
            if entry.name.eq_ignore_ascii_case("hisyocode-server.exe") {
                roots.push((pid, Owner::Server));
            } else if vm_name(&entry.name).is_some() {
                has_vm = true;
                roots.push((pid, Owner::WslVm));
            }
        }
        let mut processes: Vec<_> = owned_processes(&table, roots)
            .into_iter()
            .map(|(pid, owner)| {
                let (times, mut usage) = process_usage(pid);
                usage.cpu =
                    times.and_then(|(born, ticks)| self.cpu.process(pid, born, ticks, system));
                Process {
                    pid,
                    owner,
                    name: table[&pid].name.clone(),
                    usage,
                }
            })
            .collect();
        self.cpu.finish(system);
        if self.pdh.is_none() {
            self.pdh = Query::open();
        }
        if let Some(pdh) = &mut self.pdh {
            pdh.sample(&mut processes, cores);
        }

        let guests = self.guests(at, has_vm, agents);
        let mut memory = MEMORYSTATUSEX {
            dwLength: size_of::<MEMORYSTATUSEX>() as u32,
            ..Default::default()
        };
        let total_memory =
            (unsafe { GlobalMemoryStatusEx(&mut memory) } != 0).then_some(memory.ullTotalPhys);
        Sample {
            host: Domain {
                distro: None,
                at,
                used_memory: None,
                total_memory,
                processes,
            },
            guests,
        }
    }

    fn guests(&mut self, at: Instant, has_vm: bool, agents: &[AgentProcess]) -> Vec<Arc<Domain>> {
        const TIMEOUT: Duration = Duration::from_secs(1);
        const DISCOVER_EVERY: Duration = Duration::from_secs(15);
        let mut distros = BTreeMap::<_, Vec<_>>::new();
        for agent in agents {
            if let Location::Wsl { distro } = &agent.location {
                let roots = distros.entry(distro.clone()).or_default();
                if let Some(pid) = agent.guest_pid {
                    roots.push((pid, Owner::Agent(agent.clone())));
                }
            }
        }
        // With no owned WSL sessions, discover running distros periodically, then
        // sample one on the next tick. Never query a configured but stopped distro.
        let target = if distros.is_empty() {
            if !has_vm {
                self.guests.clear();
                self.discover_at = None;
                self.discovered = None;
                return Vec::new();
            }
            if self
                .discover_at
                .is_none_or(|last| at.duration_since(last) >= DISCOVER_EVERY)
            {
                self.discover_at = Some(at);
                self.discovered = location::capture_wsl_with_timeout(
                    &["--list".into(), "--running".into(), "--quiet".into()],
                    TIMEOUT,
                )
                .ok()
                .and_then(|output| {
                    location::parse_quiet_distros(&output)
                        .into_iter()
                        .find(|name| !location::is_internal_distro(name))
                });
                self.guests
                    .retain(|name, _| self.discovered.as_ref() == Some(name));
                return self
                    .guests
                    .values()
                    .filter_map(|guest| guest.sample.clone())
                    .collect();
            }
            self.discovered.take().map(|name| (name, Vec::new()))
        } else {
            self.discovered = None;
            self.discover_at = None;
            self.guests.retain(|name, _| distros.contains_key(name));
            let index = self.next_guest % distros.len();
            self.next_guest = index + 1;
            distros.into_iter().nth(index)
        };
        if let Some((distro, roots)) = target {
            let mut args = vec![
                "--distribution".into(),
                distro.clone(),
                "--exec".into(),
                "/bin/sh".into(),
                "-c".into(),
                procfs::WSL_PROC.into(),
                "resources".into(),
            ];
            args.extend(roots.iter().map(|(pid, _)| pid.to_string()));
            if let Ok(output) = location::capture_wsl_with_timeout(&args, TIMEOUT) {
                let state = self.guests.entry(distro.clone()).or_default();
                state.sample = Some(Arc::new(procfs::guest(
                    at,
                    distro,
                    &location::decode_wsl_text(&output),
                    roots,
                    &mut state.cpu,
                )));
            } else {
                self.guests.remove(&distro);
            }
        }
        self.guests
            .values()
            .filter_map(|guest| guest.sample.clone())
            .collect()
    }
}

fn vm_name(name: &str) -> Option<&'static str> {
    let name = name.strip_suffix(".exe").unwrap_or(name);
    ["vmmemWSL", "vmmem"]
        .into_iter()
        .find(|vm| name.eq_ignore_ascii_case(vm))
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

fn process_table() -> ProcessTable {
    let mut table = ProcessTable::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return table;
        }
        let snapshot = Handle(snapshot);
        let mut row = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut ok = Process32FirstW(snapshot.0, &mut row);
        while ok != 0 {
            let len = row
                .szExeFile
                .iter()
                .position(|&ch| ch == 0)
                .unwrap_or(row.szExeFile.len());
            table.insert(
                row.th32ProcessID,
                Entry {
                    parent: row.th32ParentProcessID,
                    name: String::from_utf16_lossy(&row.szExeFile[..len]),
                },
            );
            ok = Process32NextW(snapshot.0, &mut row);
        }
    }
    table
}

pub(super) fn process_rss_bytes(pid: u32) -> Option<u64> {
    process_usage(pid).1.memory
}

fn process_usage(pid: u32) -> (Option<(u64, u64)>, Usage) {
    fn ticks(time: FILETIME) -> u64 {
        u64::from(time.dwHighDateTime) << 32 | u64::from(time.dwLowDateTime)
    }

    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return (None, Usage::default());
        }
        let handle = Handle(handle);
        let mut born = FILETIME::default();
        let mut exited = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let times = (GetProcessTimes(handle.0, &mut born, &mut exited, &mut kernel, &mut user)
            != 0)
            .then(|| (ticks(born), ticks(kernel) + ticks(user)));
        let mut memory = PROCESS_MEMORY_COUNTERS_EX {
            cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
            ..Default::default()
        };
        let read = K32GetProcessMemoryInfo(
            handle.0,
            (&mut memory as *mut PROCESS_MEMORY_COUNTERS_EX).cast(),
            memory.cb,
        ) != 0;
        (
            times,
            Usage {
                memory: read.then_some(memory.WorkingSetSize as u64),
                private_memory: read.then_some(memory.PrivateUsage as u64),
                ..Usage::default()
            },
        )
    }
}

struct Query {
    handle: PDH_HQUERY,
    gpu: PDH_HCOUNTER,
    gpu_memory: PDH_HCOUNTER,
    vm_cpu: PDH_HCOUNTER,
    vm_memory: PDH_HCOUNTER,
    buffer: Vec<PDH_FMT_COUNTERVALUE_ITEM_W>,
}

// The query and its scratch buffer have one owner and are never collected concurrently.
unsafe impl Send for Query {}

impl Drop for Query {
    fn drop(&mut self) {
        unsafe { PdhCloseQuery(self.handle) };
    }
}

impl Query {
    fn open() -> Option<Self> {
        let mut handle = null_mut();
        if unsafe { PdhOpenQueryW(null(), 0, &mut handle) } != 0 {
            return None;
        }
        let add = |name: &str| {
            let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
            let mut counter = null_mut();
            if unsafe { PdhAddEnglishCounterW(handle, name.as_ptr(), 0, &mut counter) } == 0 {
                counter
            } else {
                null_mut()
            }
        };
        Some(Self {
            handle,
            gpu: add(r"\GPU Engine(*)\Utilization Percentage"),
            gpu_memory: add(r"\GPU Process Memory(*)\Dedicated Usage"),
            vm_cpu: add(r"\Process(vmmem*)\% Processor Time"),
            vm_memory: add(r"\Process(vmmem*)\Working Set"),
            buffer: Vec::new(),
        })
    }

    fn sample(&mut self, rows: &mut [Process], cores: u32) {
        if unsafe { PdhCollectQueryData(self.handle) } != 0 {
            return;
        }
        let tracked: HashMap<_, _> = rows
            .iter()
            .enumerate()
            .map(|(i, row)| (row.pid, i))
            .collect();
        self.values(self.gpu, |name, value| {
            if let Some(&i) = pdh_pid(name, true).and_then(|pid| tracked.get(&pid)) {
                *rows[i].usage.gpu.get_or_insert(0.) += value;
            }
        });
        self.values(self.gpu_memory, |name, value| {
            if let Some(&i) = pdh_pid(name, false).and_then(|pid| tracked.get(&pid)) {
                *rows[i].usage.gpu_memory.get_or_insert(0) += value as u64;
            }
        });
        // Windows can deny GetProcessTimes/GetProcessMemoryInfo for the VM.
        if cores > 0
            && rows
                .iter()
                .any(|row| matches!(row.owner, Owner::WslVm) && row.usage.cpu.is_none())
        {
            self.values(self.vm_cpu, |name, value| {
                if let Some(row) = rows.iter_mut().find(|row| {
                    matches!(row.owner, Owner::WslVm)
                        && row.usage.cpu.is_none()
                        && vm_name(&row.name) == vm_name(name)
                }) {
                    row.usage.cpu = Some(value / f64::from(cores));
                }
            });
        }
        if rows
            .iter()
            .any(|row| matches!(row.owner, Owner::WslVm) && row.usage.memory.is_none())
        {
            self.values(self.vm_memory, |name, value| {
                if let Some(row) = rows.iter_mut().find(|row| {
                    matches!(row.owner, Owner::WslVm)
                        && row.usage.memory.is_none()
                        && vm_name(&row.name) == vm_name(name)
                }) {
                    row.usage.memory = Some(value as u64);
                }
            });
        }
    }

    fn values(&mut self, counter: PDH_HCOUNTER, mut consume: impl FnMut(&str, f64)) {
        if counter.is_null() {
            return;
        }
        // PDH_FMT_NOCAP100: the legacy Process counter can exceed 100% before normalization.
        const FORMAT: u32 = PDH_FMT_DOUBLE | 0x8000;
        unsafe {
            let mut bytes = 0;
            let mut count = 0;
            if PdhGetFormattedCounterArrayW(counter, FORMAT, &mut bytes, &mut count, null_mut())
                != PDH_MORE_DATA
            {
                return;
            }
            let len = (bytes as usize).div_ceil(size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>());
            if self.buffer.len() < len {
                self.buffer.resize_with(len, Default::default);
            }
            let buffer = self.buffer.as_mut_ptr();
            if PdhGetFormattedCounterArrayW(counter, FORMAT, &mut bytes, &mut count, buffer) != 0 {
                return;
            }
            // PDH writes the array followed by its NUL-terminated instance names in this buffer.
            for item in self.buffer.iter().take(count as usize) {
                if !matches!(
                    item.FmtValue.CStatus,
                    PDH_CSTATUS_VALID_DATA | PDH_CSTATUS_NEW_DATA
                ) || item.szName.is_null()
                {
                    continue;
                }
                let Some(offset) = item.szName.addr().checked_sub(buffer.addr()) else {
                    continue;
                };
                let max_len = (bytes as usize).saturating_sub(offset) / size_of::<u16>();
                let mut len = 0;
                while len < max_len && *item.szName.add(len) != 0 {
                    len += 1;
                }
                let value = item.FmtValue.Anonymous.doubleValue;
                if len > 0 && len < max_len && value.is_finite() && value >= 0. {
                    let name =
                        String::from_utf16_lossy(std::slice::from_raw_parts(item.szName, len));
                    consume(&name, value);
                }
            }
        }
    }
}
