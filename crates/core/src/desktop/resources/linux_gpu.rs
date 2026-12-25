use super::{gpu, Process};
use std::{
    collections::{HashMap, HashSet},
    fs,
    time::Instant,
};

type Engine = (u32, u64, String, u64, String);

#[derive(Default)]
pub(super) struct Sampler {
    started: Option<Instant>,
    drm: gpu::Deltas<Engine>,
}

impl Sampler {
    /// Forget the last counters, so that the next reading does not average over the pause.
    pub(super) fn skip(&mut self) {
        self.drm.finish();
    }

    pub(super) fn sample(
        &mut self,
        at: Instant,
        rows: &mut [Process],
        ticks: &HashMap<u32, (u64, u64)>,
    ) {
        let elapsed = at
            .duration_since(*self.started.get_or_insert(at))
            .as_nanos() as u64;
        // A DRM client can be open through several descriptors, including inherited ones.
        let mut seen = HashSet::new();
        for row in rows.iter_mut() {
            let pid = row.pid;
            if let Ok(files) = fs::read_dir(format!("/proc/{pid}/fdinfo")) {
                for file in files.flatten() {
                    if let Ok(text) = fs::read_to_string(file.path()) {
                        self.drm_client(row, ticks[&pid].0, elapsed, &text, &mut seen);
                    }
                }
            }
        }
        self.drm.finish();

        let memory = gpu::command_output(
            "nvidia-smi",
            &[
                "--query-compute-apps=pid,used_gpu_memory",
                "--format=csv,noheader,nounits",
            ],
        )
        .map_or_else(HashMap::new, |text| nvidia_memory(&text));
        let utilization = gpu::command_output("nvidia-smi", &["pmon", "-c", "1", "-s", "u"])
            .map_or_else(HashMap::new, |text| nvidia_utilization(&text));
        for row in rows {
            if let Some(bytes) = memory.get(&row.pid) {
                *row.usage.gpu_memory.get_or_insert(0) += bytes;
            }
            if let Some(percent) = utilization.get(&row.pid) {
                *row.usage.gpu.get_or_insert(0.) += percent;
            }
        }
    }

    fn drm_client(
        &mut self,
        row: &mut Process,
        born: u64,
        elapsed: u64,
        text: &str,
        seen: &mut HashSet<(String, u64)>,
    ) {
        if !text.contains("drm-client-id:") {
            return;
        }
        let fields: HashMap<_, _> = text
            .lines()
            .filter_map(|line| line.split_once(':'))
            .map(|(key, value)| (key, value.trim()))
            .collect();
        if !matches!(
            fields.get("drm-driver").copied(),
            Some("amdgpu" | "i915" | "xe")
        ) {
            return;
        }
        let Some(id) = fields
            .get("drm-client-id")
            .and_then(|value| value.parse::<u64>().ok())
        else {
            return;
        };
        let device = fields.get("drm-pdev").copied().unwrap_or_default();
        if !seen.insert((device.into(), id)) {
            return;
        }
        for (&key, &value) in &fields {
            let (engine, busy, total) = if let Some(engine) = key.strip_prefix("drm-cycles-") {
                if fields.contains_key(format!("drm-engine-{engine}").as_str()) {
                    continue;
                }
                let Some(total) = fields
                    .get(format!("drm-total-cycles-{engine}").as_str())
                    .and_then(|value| value.parse().ok())
                else {
                    continue;
                };
                (engine, value.parse().ok(), total)
            } else if let Some(engine) = key.strip_prefix("drm-engine-") {
                (
                    engine,
                    value
                        .strip_suffix(" ns")
                        .and_then(|n| n.trim_end().parse().ok()),
                    elapsed,
                )
            } else {
                continue;
            };
            let Some(busy) = busy else { continue };
            let capacity = fields
                .get(format!("drm-engine-capacity-{engine}").as_str())
                .and_then(|value| value.parse().ok())
                .unwrap_or(1);
            let key = (row.pid, born, device.into(), id, engine.into());
            if let Some(percent) = self.drm.usage(key, busy, total, capacity) {
                *row.usage.gpu.get_or_insert(0.) += percent;
            }
        }
        for (&key, &value) in &fields {
            // amdgpu's legacy drm-memory field aliases drm-resident for the same region.
            let region = key.strip_prefix("drm-resident-").or_else(|| {
                let region = key.strip_prefix("drm-memory-")?;
                (!fields.contains_key(format!("drm-resident-{region}").as_str())).then_some(region)
            });
            if region
                .is_some_and(|region| region.starts_with("vram") || region.starts_with("local"))
            {
                if let Some(bytes) = drm_bytes(value) {
                    *row.usage.gpu_memory.get_or_insert(0) += bytes;
                }
            }
        }
    }
}

fn drm_bytes(value: &str) -> Option<u64> {
    let mut words = value.split_ascii_whitespace();
    let count = words.next()?.parse::<u64>().ok()?;
    let unit = match words.next() {
        None | Some("B") => 1,
        Some("KiB") => 1024,
        Some("MiB") => 1024 * 1024,
        _ => return None,
    };
    count.checked_mul(unit)
}

fn nvidia_memory(text: &str) -> HashMap<u32, u64> {
    let mut memory = HashMap::new();
    for line in text.lines() {
        if let Some((pid, mib)) = line.split_once(',').and_then(|(pid, mib)| {
            Some((pid.trim().parse().ok()?, mib.trim().parse::<u64>().ok()?))
        }) {
            *memory.entry(pid).or_insert(0) += mib * 1024 * 1024;
        }
    }
    memory
}

fn nvidia_utilization(text: &str) -> HashMap<u32, f64> {
    let mut utilization = HashMap::new();
    for line in text.lines() {
        let mut columns = line.split_ascii_whitespace();
        let Some(pid) = columns.nth(1).and_then(|field| field.parse().ok()) else {
            continue;
        };
        // pmon columns: GPU index, PID, context type, SM utilization, ...
        if let Some(sm) = columns.nth(1).and_then(|field| field.parse::<u32>().ok()) {
            *utilization.entry(pid).or_insert(0.) += f64::from(sm);
        }
    }
    utilization
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::resources::{Owner, Usage};

    #[test]
    fn drm_fdinfo_uses_counter_deltas_and_counts_duplicate_clients_once() {
        let amd = "drm-driver: amdgpu\n\
                   drm-pdev: 0000:01:00.0\n\
                   drm-client-id: 3\n\
                   drm-engine-gfx: 150 ns\n\
                   drm-engine-capacity-gfx: 2\n\
                   drm-resident-vram: 2 MiB\n\
                   drm-memory-vram: 2 MiB\n\
                   drm-memory-gtt: 4 MiB\n";
        let intel = "drm-driver: xe\n\
                     drm-pdev: 0000:02:00.0\n\
                     drm-client-id: 3\n\
                     drm-cycles-rcs: 200\n\
                     drm-total-cycles-rcs: 1000\n\
                     drm-resident-vram0: 0\n";
        let mut sampler = Sampler::default();
        let mut row = Process {
            pid: 42,
            name: "gpu".into(),
            owner: Owner::App,
            usage: Usage::default(),
        };
        let mut seen = HashSet::new();
        sampler.drm_client(&mut row, 30, 1000, amd, &mut seen);
        sampler.drm_client(&mut row, 30, 1000, amd, &mut seen);
        sampler.drm_client(&mut row, 30, 1000, intel, &mut seen);
        assert_eq!(row.usage.gpu, None);
        assert_eq!(row.usage.gpu_memory, Some(2 * 1024 * 1024));
        sampler.drm.finish();

        seen.clear();
        row.usage = Usage::default();
        let amd = amd.replace("150 ns", "650 ns");
        let intel = intel.replace("1000", "2000");
        sampler.drm_client(&mut row, 30, 2000, &amd, &mut seen);
        assert_eq!(row.usage.gpu, Some(25.));
        row.usage = Usage::default();
        sampler.drm_client(&mut row, 30, 2000, &intel, &mut seen);
        assert_eq!(row.usage.gpu, Some(0.));
        assert_eq!(row.usage.gpu_memory, Some(0));
        sampler.drm.finish();

        seen.clear();
        row.usage = Usage::default();
        sampler.drm_client(&mut row, 31, 3000, &amd, &mut seen);
        assert_eq!(row.usage.gpu, None);
    }

    #[test]
    fn nvidia_smi_distinguishes_missing_values_from_zero_and_sums_gpus() {
        let memory = nvidia_memory("42, 4\n42, 5\n43, 0\n44, [N/A]\n");
        assert_eq!(memory, HashMap::from([(42, 9 * 1024 * 1024), (43, 0)]));
        let utilization = nvidia_utilization(
            "# gpu pid type sm mem enc dec command\n\
            0 42 C 10 2 - - compute\n1 42 C 25 8 - - compute\n\
            0 43 G 0 12 - - graphics\n1 44 C - 13 - - compute\n1 - - - - - - -\n",
        );
        assert_eq!(utilization, HashMap::from([(42, 35.), (43, 0.)]));
    }
}
