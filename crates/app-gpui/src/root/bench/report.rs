use super::*;

pub(super) fn log_counts(home: &Path, start: u64, end: u64) -> (u64, u64, u64) {
    let mut reloads = 0;
    let mut owned = 0;
    let mut dropped = 0;
    let dir = home.join(".hisyocode/debug");
    for entry in fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
    {
        let path = entry.path();
        if path
            .extension()
            .is_none_or(|extension| extension != "jsonl")
        {
            continue;
        }
        let Ok(file) = File::open(path) else { continue };
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            if !["events.reload", "app.owned.load", "dlog.queue_full"]
                .iter()
                .any(|kind| line.contains(kind))
            {
                continue;
            }
            let Ok(log) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if !log["at"]
                .as_u64()
                .is_some_and(|time| (start..end).contains(&time))
            {
                continue;
            }
            match log["kind"].as_str() {
                Some("events.reload") if log["thread"] == LONG => reloads += 1,
                Some("app.owned.load") => owned += 1,
                Some("dlog.queue_full") => {
                    dropped += log["dropped"]
                        .as_str()
                        .and_then(|value| value.parse::<u64>().ok())
                        .unwrap_or(1)
                }
                _ => {}
            }
        }
    }
    (reloads, owned, dropped)
}

pub(super) fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.
}

pub(super) fn latency(values: &[f64]) -> Value {
    let mut sorted = values.to_vec();
    sorted.sort_by(f64::total_cmp);
    let n = sorted.len();
    serde_json::json!({
        "samples_ms": values,
        "median_ms": (sorted[(n-1)/2] + sorted[n/2]) / 2.,
        "p95_ms": sorted[(n * 95).div_ceil(100) - 1],
        "max_ms": sorted[n - 1],
    })
}

pub(super) fn slope(rounds: &[Option<u64>]) -> Option<f64> {
    let y = rounds
        .iter()
        .map(|value| value.map(|bytes| bytes as f64))
        .collect::<Option<Vec<_>>>()?;
    let mean = y.iter().sum::<f64>() / y.len() as f64;
    let midpoint = (y.len() - 1) as f64 / 2.;
    let (sum, squares) = y
        .iter()
        .enumerate()
        .fold((0., 0.), |(sum, squares), (x, y)| {
            let dx = x as f64 - midpoint;
            (sum + dx * (y - mean), squares + dx * dx)
        });
    Some(sum / squares)
}

pub(super) fn verdict(check: &'static str, pass: bool, reason: String) -> Verdict {
    Verdict {
        check,
        status: if pass { "PASS" } else { "FAIL" },
        reason,
    }
}

pub(super) fn print_report(report: &Report) {
    let mib = |bytes: Option<u64>| {
        bytes.map_or_else(
            || "—".into(),
            |value| format!("{:.1}", value as f64 / 1048576.),
        )
    };
    println!(
        "\n{:18} {:>9} {:>9} {:>9} {:>9} {:>11} {:>9} {:>9} {:>9}",
        "phase",
        "total MiB",
        "heap MiB",
        "gfx MiB",
        "max MiB",
        "time ms",
        "reload L",
        "list load",
        "jump"
    );
    for phase in &report.phases {
        let footprint = phase.footprint.as_ref().ok();
        let time = [
            "startup_ms",
            "all_visible_ms",
            "load_elapsed_ms",
            "first_draw_ms",
        ]
        .iter()
        .find_map(|key| phase.timings[key].as_f64())
        .or_else(|| phase.timings["switch"]["median_ms"].as_f64())
        .unwrap_or(phase.duration_ms);
        println!(
            "{:18} {:>9} {:>9} {:>9} {:>9} {:11.1} {:9} {:9} {:9}",
            phase.name,
            mib(footprint.map(|fp| fp.total)),
            mib(footprint.map(|fp| fp.heap)),
            mib(footprint.map(|fp| fp.graphics)),
            mib(phase.max.map(|sample| sample.phys_footprint)),
            time,
            phase.events_reload_long,
            phase.owned_load,
            phase.frames.jump_frames
        );
    }
    println!();
    for verdict in &report.verdicts {
        println!("{} {}  {}", verdict.status, verdict.check, verdict.reason);
    }
    if let Some(error) = &report.error {
        println!("INCOMPLETE  {error}");
    }
}
