#[cfg(target_os = "linux")]
use super::{linux_gpu, AgentProcess};
use super::{owned_processes, CpuDeltas, Domain, Entry, Owner, Process, ProcessTable, Usage};
use std::collections::HashMap;
use std::time::Instant;

#[derive(Default)]
struct Procfs {
    table: ProcessTable,
    ticks: HashMap<u32, (u64, u64)>,
    system: Option<u64>,
    used_memory: Option<u64>,
    total_memory: Option<u64>,
}

impl Procfs {
    fn stat(&mut self, line: &str) -> Option<u32> {
        let (pid, name) = line.split_once(" (")?;
        let (name, rest) = name.rsplit_once(") ")?;
        let pid = pid.parse().ok()?;
        let mut fields = rest.split_ascii_whitespace();
        let parent = fields.nth(1)?.parse().ok()?; // field 4: ppid
        let user: u64 = fields.nth(9)?.parse().ok()?; // field 14: utime
        let kernel: u64 = fields.next()?.parse().ok()?;
        let born = fields.nth(6)?.parse().ok()?; // field 22: starttime
        let ticks = user.checked_add(kernel)?;
        self.table.insert(
            pid,
            Entry {
                parent,
                name: name.into(),
            },
        );
        self.ticks.insert(pid, (born, ticks));
        Some(pid)
    }

    fn domain(
        &self,
        at: Instant,
        distro: Option<String>,
        roots: Vec<(u32, Owner)>,
        cpu: &mut CpuDeltas,
        rss: impl Fn(u32) -> Option<u64>,
    ) -> Domain {
        let processes = owned_processes(&self.table, roots)
            .into_iter()
            .map(|(pid, owner)| {
                let (born, ticks) = self.ticks[&pid];
                Process {
                    pid,
                    name: self.table[&pid].name.clone(),
                    owner,
                    usage: Usage {
                        cpu: cpu.process(pid, born, ticks, self.system),
                        memory: rss(pid),
                        ..Usage::default()
                    },
                }
            })
            .collect();
        cpu.finish(self.system);
        Domain {
            distro,
            at,
            used_memory: self.used_memory,
            total_memory: self.total_memory,
            processes,
        }
    }
}

fn cpu_total(line: &str) -> Option<u64> {
    // user/nice already include guest/guest_nice.
    let mut fields = line.strip_prefix("cpu ")?.split_ascii_whitespace();
    (0..8).try_fold(0u64, |sum, _| sum.checked_add(fields.next()?.parse().ok()?))
}

pub(super) fn kilobytes(line: &str, label: &str) -> Option<u64> {
    let mut fields = line.strip_prefix(label)?.split_ascii_whitespace();
    let value: u64 = fields.next()?.parse().ok()?;
    (fields.next() == Some("kB"))
        .then(|| value.checked_mul(1024))
        .flatten()
}

fn memory(meminfo: &str) -> (Option<u64>, Option<u64>) {
    let total = meminfo
        .lines()
        .find_map(|line| kilobytes(line, "MemTotal:"));
    let available = meminfo
        .lines()
        .find_map(|line| kilobytes(line, "MemAvailable:"));
    let used = total
        .zip(available)
        .and_then(|(total, available)| total.checked_sub(available));
    (used, total)
}

#[cfg(target_os = "linux")]
pub(super) fn process_rss_bytes(pid: u32) -> Option<u64> {
    std::fs::read_to_string(format!("/proc/{pid}/status"))
        .ok()?
        .lines()
        .find_map(|line| kilobytes(line, "VmRSS:"))
}

#[cfg(target_os = "linux")]
pub(super) fn sample(
    at: Instant,
    cpu: &mut CpuDeltas,
    gpu: &mut linux_gpu::Sampler,
    agents: &[AgentProcess],
    read_gpu: bool,
) -> super::Sample {
    use std::fs;
    use std::sync::OnceLock;
    static DISTRO: OnceLock<Option<String>> = OnceLock::new();

    let distro = DISTRO.get_or_init(|| {
        fs::read_to_string("/proc/sys/kernel/osrelease")
            .ok()
            .filter(|release| release.to_ascii_lowercase().contains("microsoft"))
            .map(|_| std::env::var("WSL_DISTRO_NAME").unwrap_or_else(|_| "WSL".into()))
    });
    sample_host(at, cpu, gpu, agents, distro.clone(), read_gpu)
}

#[cfg(target_os = "linux")]
fn sample_host(
    at: Instant,
    cpu: &mut CpuDeltas,
    gpu: &mut linux_gpu::Sampler,
    agents: &[AgentProcess],
    distro: Option<String>,
    read_gpu: bool,
) -> super::Sample {
    use std::fs;

    let (used_memory, total_memory) = fs::read_to_string("/proc/meminfo")
        .ok()
        .as_deref()
        .map_or((None, None), memory);
    let mut proc = Procfs {
        system: fs::read_to_string("/proc/stat")
            .ok()
            .as_deref()
            .and_then(|stat| stat.lines().next())
            .and_then(cpu_total),
        used_memory,
        total_memory,
        ..Default::default()
    };
    if let Ok(dirs) = fs::read_dir("/proc") {
        for dir in dirs.flatten().filter(|dir| {
            dir.file_name()
                .to_str()
                .is_some_and(|name| name.parse::<u32>().is_ok())
        }) {
            if let Ok(stat) = fs::read(dir.path().join("stat")) {
                proc.stat(&String::from_utf8_lossy(&stat));
            }
        }
    }
    let mut roots = vec![(std::process::id(), Owner::App)];
    // TASK_COMM_LEN truncates the name; confirm the full executable for these candidates.
    roots.extend(proc.table.iter().filter_map(|(&pid, entry)| {
        (entry.name == "hisyocode-serve"
            && fs::read_link(format!("/proc/{pid}/exe"))
                .ok()
                .and_then(|path| {
                    path.file_name().map(|name| {
                        name == "hisyocode-server" || name == "hisyocode-server (deleted)"
                    })
                })
                == Some(true))
        .then_some((pid, Owner::Server))
    }));
    roots.extend(
        agents
            .iter()
            .map(|agent| (agent.pid, Owner::Agent(agent.clone()))),
    );
    let mut host = proc.domain(at, distro, roots, cpu, |pid| {
        fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()?
            .lines()
            .find_map(|line| kilobytes(line, "VmRSS:"))
    });
    if read_gpu {
        gpu.sample(at, &mut host.processes, &proc.ticks);
    } else {
        gpu.skip();
    }
    super::Sample {
        host,
        guests: Vec::new(),
    }
}

// One invocation reads the topology, then only reads status for the owned trees.
#[cfg(any(windows, test))]
pub(super) const WSL_PROC: &str = r#"
    awk -v roots="$*" '
        BEGIN {
            path = "/proc/stat"
            if ((getline line < path) > 0) print line
            close(path)
            path = "/proc/meminfo"
            while ((getline line < path) > 0)
                if (line ~ /^Mem(Total|Available):/) print line
            close(path)
            count = split(roots, pid)
            if (!count) exit
            for (i = 1; i < ARGC; i++) {
                path = ARGV[i]
                if ((getline line < path) > 0) {
                    split(line, head, " ")
                    stat[head[1]] = line
                    sub(/^.*\) /, "", line)
                    split(line, field, " ")
                    parent[head[1]] = field[2]
                }
                close(path)
            }
            for (i = 1; i <= count; i++) owned[pid[i]] = 1
            do {
                changed = 0
                for (p in parent)
                    if (!(p in owned) && parent[p] in owned) { owned[p] = 1; changed = 1 }
            } while (changed)
            for (p in owned) {
                if (!(p in stat)) continue
                print stat[p]
                path = "/proc/" p "/status"
                while ((getline line < path) > 0)
                    if (line ~ /^VmRSS:/) { print p, line; break }
                close(path)
            }
        }
    ' /proc/[0-9]*/stat
"#;

#[cfg(any(windows, test))]
pub(super) fn guest(
    at: Instant,
    distro: String,
    text: &str,
    roots: Vec<(u32, Owner)>,
    cpu: &mut CpuDeltas,
) -> Domain {
    let (used_memory, total_memory) = memory(text);
    let mut proc = Procfs {
        system: text.lines().find_map(cpu_total),
        used_memory,
        total_memory,
        ..Default::default()
    };
    let mut rss = HashMap::new();
    for line in text.lines() {
        if let Some((pid, value)) = line
            .split_once(' ')
            .and_then(|(pid, value)| Some((pid.parse::<u32>().ok()?, kilobytes(value, "VmRSS:")?)))
        {
            rss.insert(pid, value);
        } else {
            proc.stat(line);
        }
    }
    proc.domain(at, Some(distro), roots, cpu, |pid| rss.get(&pid).copied())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proc_stat_handles_spaces_and_parentheses_and_ignores_guest_ticks() {
        let mut proc = Procfs::default();
        let row = "56 (a)b c)) S 55 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23";
        assert_eq!(proc.stat(row), Some(56));
        assert_eq!(proc.table[&56].name, "a)b c)");
        assert_eq!(proc.table[&56].parent, 55);
        assert_eq!(proc.ticks[&56], (21, 27));
        assert_eq!(cpu_total("cpu  10 20 30 40 1 2 3 4 10 20"), Some(110));
        assert_eq!(kilobytes("VmRSS:\t    2048 kB", "VmRSS:"), Some(2_097_152));
        assert_eq!(
            memory("MemTotal: 9000 kB\nMemFree: 1000 kB\nMemAvailable: 5000 kB\n"),
            (Some(4_096_000), Some(9_216_000))
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn native_sampler_reads_app_agent_cpu_rss_and_system_memory() {
        use crate::agent::{location::Location, ProviderId, ThreadId};
        use std::{process::Command, time::Duration};

        let mut child = Command::new("sleep").arg("10").spawn().unwrap();
        let agent = AgentProcess {
            pid: child.id(), provider: ProviderId("codex".into()), thread: ThreadId("test".into()),
            title: None, native_session_id: None, location: Location::Native, guest_pid: None,
        };
        let mut cpu = CpuDeltas::default();
        let mut gpu = linux_gpu::Sampler::default();
        let agents = std::slice::from_ref(&agent);
        sample_host(Instant::now(), &mut cpu, &mut gpu, agents, None, true);
        std::thread::sleep(Duration::from_millis(40));
        let sample = sample_host(Instant::now(), &mut cpu, &mut gpu, agents, None, true);
        child.kill().unwrap();
        child.wait().unwrap();

        assert_eq!(sample.host.distro, None);
        assert!(sample.host.used_memory.is_some_and(|value| value > 0));
        assert!(sample.guests.is_empty());
        let rows = sample.host.processes;
        let app = rows.iter().find(|row| matches!(row.owner, Owner::App)).unwrap();
        let agent_row = rows.iter().find(|row| matches!(&row.owner, Owner::Agent(owner) if owner.pid == agent.pid)).unwrap();
        for row in [app, agent_row] {
            assert!(row.usage.memory.is_some_and(|value| value > 0));
            assert!(row.usage.cpu.is_some());
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wsl_script_reads_selected_tree_and_memory_from_proc() {
        use crate::agent::location::Location;
        let pid = std::process::id();
        let mut child = std::process::Command::new("sleep")
            .arg("10")
            .spawn()
            .unwrap();
        let output = std::process::Command::new("sh")
            .args(["-c", WSL_PROC, "resources", &pid.to_string()])
            .output();
        let _ = child.kill();
        let _ = child.wait();
        let output = output.unwrap();
        assert!(output.status.success());
        let agent = AgentProcess {
            pid,
            provider: crate::agent::ProviderId("codex".into()),
            thread: crate::agent::ThreadId("test".into()),
            title: None,
            native_session_id: None,
            location: Location::Wsl {
                distro: "Ubuntu".into(),
            },
            guest_pid: Some(pid),
        };
        let domain = guest(
            Instant::now(),
            "Ubuntu".into(),
            &String::from_utf8_lossy(&output.stdout),
            vec![(pid, Owner::Agent(agent))],
            &mut CpuDeltas::default(),
        );
        assert!(domain.used_memory.is_some());
        assert!(domain
            .processes
            .iter()
            .any(|p| p.pid == pid && p.usage.memory.is_some()));
        assert!(domain
            .processes
            .iter()
            .any(|p| p.pid == child.id() && p.usage.memory.is_some()));
    }
}
