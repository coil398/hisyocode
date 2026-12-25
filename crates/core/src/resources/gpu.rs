use std::{collections::HashMap, hash::Hash};

#[derive(Default)]
pub(super) struct Deltas<K> {
    previous: HashMap<K, (u64, u64)>,
    current: HashMap<K, (u64, u64)>,
}

impl<K: Eq + Hash> Deltas<K> {
    pub(super) fn usage(&mut self, key: K, busy: u64, total: u64, capacity: u64) -> Option<f64> {
        let previous = self.previous.get(&key).copied();
        // DRM counters can briefly go backwards. Keep the high-water mark until they catch up.
        let baseline = previous.map_or(busy, |(old, _)| old.max(busy));
        self.current.insert(key, (baseline, total));
        let (old_busy, old_total) = previous?;
        let elapsed = total.checked_sub(old_total)?.checked_mul(capacity)?;
        let delta = busy.checked_sub(old_busy)?;
        (elapsed > 0).then(|| delta as f64 * 100. / elapsed as f64)
    }

    pub(super) fn finish(&mut self) {
        std::mem::swap(&mut self.previous, &mut self.current);
        self.current.clear();
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
thread_local! {
    pub(super) static COMMANDS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
pub(super) fn command_output(program: &'static str, args: &[&str]) -> Option<String> {
    #[cfg(test)]
    COMMANDS.set(COMMANDS.get() + 1);
    let _slow = crate::dlog::slow(program);
    match crate::sys::cmd(program).args(args).output() {
        Ok(output) if output.status.success() => {
            Some(String::from_utf8_lossy(&output.stdout).into_owned())
        }
        Ok(output) => {
            crate::dlog::kv(
                "resources.gpu.command",
                &[
                    ("program", program),
                    ("query", args[0]),
                    ("status", &output.status.to_string()),
                ],
            );
            None
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
        Err(err) => {
            crate::dlog::kv(
                "resources.gpu.command",
                &[
                    ("program", program),
                    ("query", args[0]),
                    ("error", &err.to_string()),
                ],
            );
            None
        }
    }
}
