//! Synthetic desktop workload. This module is compiled only with the bench feature.
#[path = "bench_fixture.rs"]
mod fixture;

use self::fixture::{IMAGES, LONG, LONG_EVENTS, LONG_TURNS, MEDIUM, SHORT};
use super::{Focus, RootView, TurnSpinnerWindow};
use crate::{session_list::TranscriptRow, transcript_image};
use gpui::{
    canvas, div, point, prelude::*, px, size, AnyWindowHandle, App, AsyncApp, BackgroundExecutor,
    Bounds, Context, Entity, ListOffset, Render, ScrollDelta, ScrollWheelEvent, Task,
    Window, WindowBounds, WindowOptions,
};
use hisyocode_core::{
    agent::{AgentEvent, DeltaStream, ItemKind, ThreadEvent, ThreadId, TurnOutcome},
    dlog, events,
    queue::QueueStore,
    threads::ThreadKey,
};
use serde::Serialize;
use serde_json::Value;
use std::{
    cell::RefCell,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
    process::Stdio,
    rc::Rc,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex, OnceLock,
    },
    thread,
    time::{Duration, Instant},
};

const LIMIT_SECS: u64 = 600;
const MIN_VISIBLE_IMAGES: u64 = 8;
const SOAK_ENV: &str = "HISYOCODE_BENCH_SOAK";
static RUN: OnceLock<Run> = OnceLock::new();

fn soak() -> Result<usize, String> {
    let value = match std::env::var(SOAK_ENV) {
        Ok(value) => Some(value),
        Err(std::env::VarError::NotPresent) => None,
        Err(_) => return Err(format!("{SOAK_ENV} は正の整数で指定してください")),
    };
    parse_soak(value.as_deref())
}

fn parse_soak(value: Option<&str>) -> Result<usize, String> {
    let value = value.unwrap_or("1");
    let scale = value
        .parse::<usize>()
        .ok()
        .filter(|scale| *scale > 0)
        .ok_or_else(|| format!("{SOAK_ENV} は正の整数で指定してください"))?;
    let scale_u64 = u64::try_from(scale).map_err(|_| format!("{SOAK_ENV} が大きすぎます"))?;
    [20usize, 10]
        .into_iter()
        .try_for_each(|base| base.checked_mul(scale).map(|_| ()).ok_or(()))
        .map_err(|_| format!("{SOAK_ENV} が大きすぎます"))?;
    [25u64, 15, LIMIT_SECS]
        .into_iter()
        .try_for_each(|base| base.checked_mul(scale_u64).map(|_| ()).ok_or(()))
        .map_err(|_| format!("{SOAK_ENV} が大きすぎます"))?;
    Ok(scale)
}

#[cfg(test)]
mod tests {
    use super::parse_soak;

    #[test]
    fn soak_defaults_to_one_and_accepts_positive_integers() {
        assert_eq!(parse_soak(None).unwrap(), 1);
        assert_eq!(parse_soak(Some("10")).unwrap(), 10);
    }

    #[test]
    fn soak_rejects_invalid_and_overflowing_values() {
        for value in ["", "0", "-1", "1.5", "abc", "18446744073709551615"] {
            assert!(parse_soak(Some(value)).is_err(), "{value}");
        }
    }
}

pub(crate) fn sample_time_ms() -> Option<f64> {
    RUN.get().map(|run| ms(run.started.elapsed()))
}

struct Run {
    home: PathBuf,
    out: PathBuf,
    started: Instant,
    soak: usize,
    limit: Duration,
    fixture: fixture::Fixture,
    sampler: Sampler,
    launch: ActivePhase,
    report: Mutex<Report>,
}

/// Called by the binary before it installs the panic hook or starts desktop services.
pub fn prepare() -> bool {
    let Some(out) = std::env::var_os("HISYOCODE_BENCH_OUT") else {
        return false;
    };
    let result = (|| -> Result<Run, String> {
        let started = Instant::now();
        let soak = soak()?;
        let limit = Duration::from_secs(LIMIT_SECS.checked_mul(soak as u64)
            .ok_or_else(|| format!("{SOAK_ENV} が大きすぎます"))?);
        let home = PathBuf::from(std::env::var_os("HOME").ok_or("HOME が未設定です")?);
        let out = std::path::absolute(out).map_err(|err| err.to_string())?;
        if !cfg!(target_os = "macos") {
            return Err("メモリベンチは macOS で実行してください".into());
        }
        let fixture = fixture::prepare(&home)?;
        std::env::set_current_dir(&home).map_err(|err| err.to_string())?;
        let report = Mutex::new(Report {
            fixture_ms: ms(started.elapsed()),
            fixture_long_bytes: fixture.long_bytes,
            image_scale: fixture.image_scale,
            soak,
            ..Report::default()
        });
        let sampler = Sampler::new();
        sampler.begin();
        let launch = ActivePhase {
            name: "launch",
            start: Instant::now(),
            log_start: fixture::now_ms(),
            disk_start: disk_written(),
            journal_start: fixture.long_bytes,
            images: Default::default(),
        };
        Ok(Run {
            home,
            out,
            started,
            soak,
            limit,
            fixture,
            sampler,
            launch,
            report,
        })
    })();
    match result {
        Ok(run) => {
            eprintln!(
                "bench.start version={} fixture_bytes={} report={:?}",
                env!("CARGO_PKG_VERSION"),
                run.fixture.long_bytes,
                run.out
            );
            let run = RUN.get_or_init(|| run);
            let _ = run.checkpoint(&run.report.lock().unwrap());
            thread::spawn(move || {
                thread::sleep(run.limit.saturating_sub(run.started.elapsed()));
                let mut report = run.report.lock().unwrap();
                report.error = Some(format!("全体の上限 {} 分に達しました", run.limit.as_secs() / 60));
                let _ = run.checkpoint(&report);
                print_report(&report);
                std::process::exit(124);
            });
            true
        }
        Err(error) => {
            eprintln!("bench.start_error {error}");
            std::process::exit(2);
        }
    }
}

pub(super) fn start_sampling(cx: &App) {
    if let Some(run) = RUN.get() {
        run.sampler.start(cx.background_executor());
    }
}

pub(super) fn window_options(mut options: WindowOptions, cx: &App) -> WindowOptions {
    if RUN.get().is_some() {
        options.window_bounds = Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(1600.), px(1000.)),
            cx,
        )));
        options.is_resizable = false;
    }
    options
}

pub(super) fn attach(shell: &Entity<TurnSpinnerWindow>, window: &Window, cx: &mut App) {
    let Some(run) = RUN.get() else { return };
    let shell = shell.clone();
    window.defer(cx, move |window, cx| {
        let root = shell.read(cx).root.clone();
        let frames = Rc::new(RefCell::new(Frames::default()));
        window.replace_root(cx, |_, _| ObservedWindow {
            shell,
            root: root.clone(),
            frames: frames.clone(),
        });
        cx.activate(true);
        window.activate_window();
        #[cfg(target_os = "macos")]
        {
            mac::show(window);
            // Forward the normal GPUI dirtiness signals to AppKit. Some desktop
            // sessions stop receiving display-link callbacks after the first draw.
            window
                .observe(&root, cx, |_, window, _| mac::request_display(window))
                .detach();
        }
        let viewport = window.viewport_size();
        let pixels = [f32::from(viewport.width), f32::from(viewport.height)];
        run.report.lock().unwrap().viewport_px = Some(pixels);
        let mut driver = Driver {
            run,
            root,
            window: window.window_handle(),
            frames,
            phase: None,
            last_seq: LONG_EVENTS,
        };
        cx.spawn(async move |cx| {
            #[cfg(target_os = "macos")]
            let _activity = mac::Activity::start();
            let result = driver.script(cx).await;
            if driver.phase.is_some() {
                driver.end(cx, Value::Null).await;
            }
            let mut report = run.report.lock().unwrap();
            report.error = result.err();
            report.elapsed_ms = ms(run.started.elapsed());
            if let Err(error) = run.checkpoint(&report) {
                eprintln!("bench.report_error_final path={:?} error={error}", run.out);
                std::process::exit(1);
            }
            print_report(&report);
            if report.error.is_some() {
                std::process::exit(1);
            }
            let _ = cx.update(|cx| cx.quit());
        })
        .detach();
    });
}

/// The transparent canvas paints after the normal window and its transcript.
/// It observes layout without requesting redraws.
struct ObservedWindow {
    shell: Entity<TurnSpinnerWindow>,
    root: Entity<RootView>,
    frames: Rc<RefCell<Frames>>,
}

impl Render for ObservedWindow {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let root = self.root.clone();
        let frames = self.frames.clone();
        div().size_full().child(self.shell.clone()).child(
            canvas(
                |_, _, _| (),
                move |_, (), _, cx| {
                    frames
                        .borrow_mut()
                        .paint(root.read(cx), transcript_image::bench_stats(cx));
                },
            )
            .absolute()
            .inset_0(),
        )
    }
}

#[derive(Default)]
struct Frames {
    total: u64,
    ready: Option<(ThreadKey, Instant)>,
    listed_at: Option<Instant>,
    image_frame: Option<(u64, u64, u64)>, // frame number, visible, missing
    image_totals: transcript_image::ImageBenchStats,
    phase: FrameCounts,
    watch: ScrollWatch,
    image_phase: bool,
    last_detail_rows: Option<usize>,
    wheel: Option<WheelFrames>,
}

struct WheelFrames {
    last_offset: ListOffset,
    // Starts at the first input, then advances only when a changed position is painted.
    last_frame: Instant,
    intervals_ms: Vec<f64>,
}

#[derive(Default, Serialize)]
struct FrameCounts {
    drawn: u64,
    scroll_samples: u64,
    jump_frames: u64,
    jump_frames_rows_changed: u64,
    chart_frames: u64,
    largest_visible_images: u64,
    last_offset_px: Option<f32>,
    last_max_offset_px: Option<f32>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    image_scroll_samples: Vec<ImageScrollSample>,
}

#[derive(Serialize)]
struct ImageScrollSample {
    elapsed_ms: f64,
    item_ix: usize,
    offset_in_item_pt: f32,
    scrollbar_offset_pt: f32,
    jumped: bool,
    rows_changed: bool,
}

#[derive(Default)]
enum ScrollWatch {
    #[default]
    Off,
    Bottom,
    CapturePosition,
    Position {
        row: Option<TranscriptRow>,
        in_row: f32,
        offset: f32,
    },
}

impl Frames {
    fn paint(&mut self, root: &RootView, images: transcript_image::ImageBenchStats) {
        if let Some(wheel) = &mut self.wheel {
            let offset = root.detail_list.logical_scroll_top();
            if offset.item_ix != wheel.last_offset.item_ix
                || offset.offset_in_item != wheel.last_offset.offset_in_item
            {
                let now = Instant::now();
                wheel.intervals_ms.push(ms(now - wheel.last_frame));
                wheel.last_frame = now;
                wheel.last_offset = offset;
            }
        }
        self.total += 1;
        self.phase.drawn += 1;
        if self.listed_at.is_none()
            && [LONG, MEDIUM, SHORT, IMAGES]
                .iter()
                .all(|id| root.list.index_of(&fixture::key(id)).is_some())
        {
            self.listed_at = Some(Instant::now());
        }
        let key = root.displayed_key();
        let detail = root.list.selected_detail();
        let ready = key.as_ref().filter(|key| {
            let laid_out = if root.detail_list_key.as_ref() == Some(key) {
                root.detail_list.viewport_bounds().size.height > px(0.)
            } else {
                root.detail_list_key.is_none() && root.detail_scroll.bounds().size.height > px(0.)
            };
            detail
                .is_some_and(|session| !session.turns.is_empty() && ThreadKey::of(session) == **key)
                && root.history_stubs().is_some()
                && laid_out
        });
        if self.ready.as_ref().map(|(key, _)| key) != ready {
            self.ready = ready.cloned().map(|key| (key, Instant::now()));
        }

        let visible = images.requests - self.image_totals.requests;
        let missing = images.not_ready - self.image_totals.not_ready;
        self.image_totals = images;
        if visible != 0 {
            self.image_frame = Some((self.total, visible, missing));
            self.phase.largest_visible_images = self.phase.largest_visible_images.max(visible);
        }
        let watching_images = self.image_phase && key.as_ref() == Some(&fixture::key(IMAGES));
        if root.settings.open
            && root.settings.page() == crate::settings::Page::Resources
            && root.resources.bench_chart().0
        {
            self.phase.chart_frames += 1;
        }
        let row_count = root.detail_rows.len();
        let rows_changed = self
            .last_detail_rows
            .is_some_and(|previous| previous != row_count);
        self.last_detail_rows = Some(row_count);
        if !watching_images
            && (matches!(self.watch, ScrollWatch::Off) || key.as_ref() != Some(&fixture::key(LONG)))
        {
            return;
        }

        let list = &root.detail_list;
        let virtualized = root.detail_list_key == key;
        let (offset, max) = if virtualized {
            let max = list.max_offset_for_scrollbar().height;
            // GPUI represents tail-follow as one past the last row. Its raw
            // scrollbar offset then includes the height of the viewport.
            let offset = if list.logical_scroll_top().item_ix == list.item_count() {
                -max
            } else {
                list.scroll_px_offset_for_scrollbar().y
            };
            (offset, max)
        } else {
            (
                root.detail_scroll.offset().y,
                root.detail_scroll.max_offset().height,
            )
        };
        self.phase.scroll_samples += 1;
        self.phase.last_offset_px = Some(offset.into());
        self.phase.last_max_offset_px = Some(max.into());
        let top = list.logical_scroll_top();
        if matches!(self.watch, ScrollWatch::CapturePosition) {
            self.watch = if top.item_ix == list.item_count() {
                ScrollWatch::Bottom
            } else {
                ScrollWatch::Position {
                    row: top
                        .item_ix
                        .checked_sub(1)
                        .and_then(|index| root.detail_rows.get(index))
                        .cloned(),
                    in_row: top.offset_in_item.into(),
                    offset: offset.into(),
                }
            };
        }
        let jumped = match &self.watch {
            ScrollWatch::Off | ScrollWatch::CapturePosition => false,
            ScrollWatch::Bottom => (offset + max).abs() > px(1.),
            ScrollWatch::Position {
                row: None,
                offset: start,
                ..
            } => (f32::from(offset) - start).abs() > 1.,
            ScrollWatch::Position {
                row: Some(anchor),
                in_row,
                ..
            } => {
                let top = list.logical_scroll_top();
                let current = top
                    .item_ix
                    .checked_sub(1)
                    .and_then(|index| root.detail_rows.get(index));
                if current.is_some_and(|row| row.same_slot(anchor)) {
                    (f32::from(top.offset_in_item) - in_row).abs() > 1.
                } else if let (TranscriptRow::History(turn), Some(current)) = (anchor, current) {
                    let first_row_of_turn = current.turn_pos() == *turn
                        && top.item_ix.checked_sub(2).is_none_or(|index| {
                            root.detail_rows
                                .get(index)
                                .is_none_or(|previous| previous.turn_pos() != *turn)
                        });
                    if first_row_of_turn {
                        (f32::from(top.offset_in_item) - in_row).abs() > 1.
                    } else {
                        let anchor_on_screen = root
                            .detail_rows
                            .iter()
                            .position(|row| row.same_slot(anchor))
                            .and_then(|index| list.bounds_for_item(index + 1));
                        anchor_on_screen.is_none_or(|bounds| {
                            (f32::from(bounds.top() - list.viewport_bounds().top()) + in_row).abs()
                                > 1.
                        })
                    }
                } else {
                    let anchor_on_screen = root
                        .detail_rows
                        .iter()
                        .position(|row| row.same_slot(anchor))
                        .and_then(|index| list.bounds_for_item(index + 1));
                    anchor_on_screen.is_none_or(|bounds| {
                        (f32::from(bounds.top() - list.viewport_bounds().top()) + in_row).abs() > 1.
                    })
                }
            }
        };
        if watching_images && rows_changed && jumped {
            self.phase.jump_frames_rows_changed += 1;
        } else {
            self.phase.jump_frames += u64::from(jumped);
        }
        if watching_images {
            self.phase.image_scroll_samples.push(ImageScrollSample {
                elapsed_ms: sample_time_ms().unwrap(),
                item_ix: top.item_ix,
                offset_in_item_pt: top.offset_in_item.into(),
                scrollbar_offset_pt: offset.into(),
                jumped,
                rows_changed,
            });
        }
    }
}

#[derive(Default, Serialize)]
struct Report {
    image_scale: usize,
    soak: usize,
    fixture_ms: f64,
    fixture_long_bytes: u64,
    viewport_px: Option<[f32; 2]>,
    elapsed_ms: f64,
    phases: Vec<Phase>,
    verdicts: Vec<Verdict>,
    error: Option<String>,
}

#[derive(Serialize)]
struct Verdict {
    check: &'static str,
    status: &'static str,
    reason: String,
}

#[derive(Serialize)]
struct Phase {
    name: &'static str,
    duration_ms: f64,
    samples: usize,
    last: Option<Memory>,
    max: Option<Memory>,
    footprint: Result<Footprint, String>,
    events_reload_long: u64,
    owned_load: u64,
    dropped_log_entries: u64,
    disk_written_bytes: Option<u64>,
    journal_growth_bytes: i64,
    frames: FrameCounts,
    images: Option<ImagePhase>,
    timings: Value,
}

#[derive(Serialize)]
struct ImagePhase {
    decodes: u64,
    evictions: u64,
    requests: u64,
    not_ready: u64,
    cache: transcript_image::ImageBenchStats,
    events: Vec<transcript_image::ImageEvent>,
}

#[derive(Clone, Copy)]
struct ActivePhase {
    name: &'static str,
    start: Instant,
    log_start: u64,
    disk_start: Option<u64>,
    journal_start: u64,
    images: transcript_image::ImageBenchStats,
}

impl Run {
    fn checkpoint(&self, report: &Report) -> Result<(), Box<dyn std::error::Error>> {
        #[derive(Serialize)]
        struct Output<'a> {
            version: &'static str,
            git: Option<&'static str>,
            #[serde(flatten)]
            report: &'a Report,
        }
        (|| -> Result<(), Box<dyn std::error::Error>> {
            let file = File::create(
                self.out
                    .with_extension(format!("{}.tmp", std::process::id())),
            )?;
            serde_json::to_writer_pretty(
                file,
                &Output {
                    version: env!("CARGO_PKG_VERSION"),
                    git: option_env!("HISYOCODE_BENCH_GIT").filter(|hash| !hash.is_empty()),
                    report,
                },
            )?;
            fs::rename(
                self.out
                    .with_extension(format!("{}.tmp", std::process::id())),
                &self.out,
            )?;
            Ok(())
        })().map_err(|err| {
            eprintln!("bench.report_error path={:?} error={err}", self.out);
            err
        })
    }

    fn journal_bytes(&self) -> u64 {
        events::log_path(&self.home, LONG)
            .ok()
            .and_then(|path| path.metadata().ok())
            .map_or(0, |meta| meta.len())
    }
}

struct Driver {
    run: &'static Run,
    root: Entity<RootView>,
    window: AnyWindowHandle,
    frames: Rc<RefCell<Frames>>,
    phase: Option<ActivePhase>,
    last_seq: u64,
}

impl Driver {
    fn begin(&mut self, name: &'static str, cx: &AsyncApp) {
        let mut frames = self.frames.borrow_mut();
        frames.phase = FrameCounts::default();
        frames.image_phase = name.starts_with("images_");
        self.run.sampler.begin();
        self.phase = Some(ActivePhase {
            name,
            start: Instant::now(),
            log_start: fixture::now_ms(),
            disk_start: disk_written(),
            journal_start: self.run.journal_bytes(),
            images: cx
                .update(|cx| transcript_image::bench_stats(cx))
                .unwrap_or_default(),
        });
        eprintln!("bench.phase_start phase={name}");
    }

    async fn end(&mut self, cx: &AsyncApp, timings: Value) {
        let phase = self.phase.take().unwrap();
        let elapsed = phase.start.elapsed();
        let log_end = fixture::now_ms();
        let disk_end = disk_written();
        let journal_growth_bytes = self.run.journal_bytes() as i64 - phase.journal_start as i64;
        let samples = self.run.sampler.end();
        let frames = {
            let mut frames = self.frames.borrow_mut();
            frames.watch = ScrollWatch::Off;
            frames.image_phase = false;
            std::mem::take(&mut frames.phase)
        };
        let images = phase.name.starts_with("images_").then(|| {
            let (now, events) = cx
                .update(|cx| {
                    (
                        transcript_image::bench_stats(cx),
                        transcript_image::bench_events(cx, phase.images.event_count),
                    )
                })
                .unwrap_or_default();
            ImagePhase {
                decodes: now.decodes - phase.images.decodes,
                evictions: now.evictions - phase.images.evictions,
                requests: now.requests - phase.images.requests,
                not_ready: now.not_ready - phase.images.not_ready,
                cache: now,
                events,
            }
        });
        let home = &self.run.home;
        let (footprint, logs) = cx
            .background_executor()
            .spawn(async move {
                let footprint = footprint(home);
                dlog::flush();
                let logs = log_counts(home, phase.log_start, log_end);
                (footprint, logs)
            })
            .await;
        let (reloads, owned_loads, dropped) = logs;
        eprintln!(
            "bench.phase_done phase={} ms={:.0} frames={} reloads={} jumps={}",
            phase.name,
            ms(elapsed),
            frames.drawn,
            reloads,
            frames.jump_frames
        );
        if let Err(error) = &footprint {
            eprintln!("bench.footprint_error phase={} error={error}", phase.name);
        }
        let mut report = self.run.report.lock().unwrap();
        report.phases.push(Phase {
            name: phase.name,
            duration_ms: ms(elapsed),
            samples: samples.count,
            last: samples.last,
            max: samples.max,
            footprint,
            events_reload_long: reloads,
            owned_load: owned_loads,
            dropped_log_entries: dropped,
            disk_written_bytes: disk_end
                .zip(phase.disk_start)
                .map(|(end, start)| end.saturating_sub(start)),
            journal_growth_bytes,
            frames,
            images,
            timings,
        });
        report.elapsed_ms = ms(self.run.started.elapsed());
        let _ = self.run.checkpoint(&report);
    }

    async fn until<T>(
        &self,
        cx: &AsyncApp,
        within: Duration,
        mut read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        let end = (Instant::now() + within).min(self.run.started + self.run.limit);
        loop {
            if let Some(value) = read() {
                return Some(value);
            }
            if Instant::now() >= end {
                return None;
            }
            cx.background_executor()
                .timer(Duration::from_millis(8))
                .await;
        }
    }

    async fn pause(&self, cx: &AsyncApp, duration: Duration) {
        cx.background_executor().timer(duration).await;
    }

    async fn select(&self, cx: &mut AsyncApp, id: &str) -> Result<f64, String> {
        let key = fixture::key(id);
        self.frames.borrow_mut().ready = None;
        let started = Instant::now();
        self.root
            .update(cx, |root, cx| {
                root.select_key(&key);
                root.focus = Focus::List;
                cx.notify();
            })
            .map_err(|err| err.to_string())?;
        self.until(cx, Duration::from_secs(15), || {
            self.frames
                .borrow()
                .ready
                .as_ref()
                .filter(|(shown, _)| shown == &key)
                .map(|(_, at)| ms(at.duration_since(started)))
        })
        .await
        .ok_or_else(|| format!("{id} の詳細描画を 15 秒以内に確認できませんでした"))
    }

    fn scroll(
        &self,
        cx: &mut AsyncApp,
        offset: impl FnOnce(&RootView) -> Result<(), String>,
    ) -> Result<(), String> {
        if self
            .phase
            .is_some_and(|phase| phase.name == "images_scroll")
        {
            self.frames.borrow_mut().watch = ScrollWatch::CapturePosition;
        }
        self.root
            .update(cx, |root, cx| {
                offset(root)?;
                cx.notify();
                Ok(())
            })
            .map_err(|err| err.to_string())?
    }

    async fn after_frame(&self, cx: &AsyncApp, frame: u64) -> Result<(), String> {
        self.until(cx, Duration::from_secs(3), || {
            (self.frames.borrow().total > frame).then_some(())
        })
        .await
        .ok_or_else(|| "スクロール後の描画がありませんでした".into())
    }

    async fn wheel_scroll(&mut self, cx: &mut AsyncApp, images: bool) -> Result<(), String> {
        const INPUTS: u32 = 240;
        const HZ: f64 = 60.;
        const DELTA_PT: f32 = 40.;
        let phase = if images {
            "images_wheel"
        } else {
            "text_wheel"
        };
        let (position, last_offset) = self
            .root
            .read_with(cx, |root, _| {
                let list = &root.detail_list;
                (list.viewport_bounds().center(), list.logical_scroll_top())
            })
            .map_err(|err| err.to_string())?;
        self.begin(phase, cx);
        eprintln!("bench.wheel_start phase={phase} inputs={INPUTS} hz={HZ} delta_pt={DELTA_PT}");
        let start = Instant::now();
        self.frames.borrow_mut().wheel = Some(WheelFrames {
            last_offset,
            last_frame: start,
            intervals_ms: Vec::with_capacity(INPUTS as usize),
        });
        let mut last_input = start;
        let mut input_intervals = Vec::with_capacity(INPUTS as usize - 1);
        for index in 0..INPUTS {
            let due = start + Duration::from_secs_f64(f64::from(index) / HZ);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                self.pause(cx, wait).await;
            }
            let now = Instant::now();
            if index > 0 {
                input_intervals.push(ms(now - last_input));
            }
            last_input = now;
            let dy = if index % 120 < 60 { DELTA_PT } else { -DELTA_PT };
            self.window
                .update(cx, |_, window, cx| {
                    window.dispatch_scroll_wheel(
                        ScrollWheelEvent {
                            position,
                            delta: ScrollDelta::Pixels(point(px(0.), px(dy))),
                            modifiers: Default::default(),
                            touch_phase: Default::default(),
                        },
                        cx,
                    );
                    #[cfg(target_os = "macos")]
                    mac::request_display(window);
                })
                .map_err(|err| err.to_string())?;
        }
        self.pause(cx, Duration::from_secs_f64(2. / HZ)).await;
        let intervals = self.frames.borrow_mut().wheel.take().unwrap().intervals_ms;
        if intervals.is_empty() {
            return Err(format!(
                "{phase} でホイール入力後の位置変化を確認できませんでした"
            ));
        }
        let frame = latency(&intervals);
        eprintln!(
            "bench.wheel_done phase={phase} moving_frames={} p95_ms={} max_ms={}",
            intervals.len(), frame["p95_ms"], frame["max_ms"],
        );
        self.end(
            cx,
            serde_json::json!({
                "wheel_inputs": INPUTS,
                "wheel_hz": HZ,
                "wheel_delta_pt": DELTA_PT,
                "moving_frames": intervals.len(),
                "wheel_frame": frame,
                "wheel_input_interval": latency(&input_intervals),
            }),
        )
        .await;
        Ok(())
    }

    async fn script(&mut self, cx: &mut AsyncApp) -> Result<(), String> {
        use serde_json::json;
        self.phase = Some(self.run.launch);
        eprintln!("bench.phase_start phase=launch");
        // The window may initially be clamped by a display smaller than the requested size.
        let viewport = self.run.report.lock().unwrap().viewport_px;
        if viewport != Some([1600., 1000.]) {
            return Err(format!(
                "1600×1000 のウィンドウを確保できませんでした viewport={viewport:?}"
            ));
        }
        let listed_at = self
            .until(
                cx,
                Duration::from_secs(60).saturating_sub(self.run.started.elapsed()),
                || self.frames.borrow().listed_at,
            )
            .await
            .ok_or("スレッド一覧の描画が 60 秒以内に完了しませんでした")?;
        self.end(
            cx,
            json!({"startup_ms": ms(listed_at.duration_since(self.run.started))}),
        )
        .await;

        self.begin("open_long", cx);
        let first = self.select(cx, LONG).await?;
        self.pause(cx, Duration::from_secs(2)).await;
        self.end(cx, json!({"first_draw_ms": first})).await;

        self.begin("switch", cx);
        let mut switches = Vec::new();
        let mut rounds = Vec::new();
        for _ in 0..20 * self.run.soak {
            for id in [SHORT, MEDIUM, LONG] {
                switches.push(self.select(cx, id).await?);
            }
            rounds.push(memory().map(|sample| sample.phys_footprint));
        }
        let increments: Vec<_> = rounds
            .windows(2)
            .map(|pair| {
                pair[0]
                    .zip(pair[1])
                    .map(|(previous, current)| current as i64 - previous as i64)
            })
            .collect();
        self.end(
            cx,
            json!({
                "switch": latency(&switches), "round_footprint_bytes": rounds,
                "round_footprint_delta_bytes": increments,
                "footprint_slope_bytes_per_round": slope(&rounds),
            }),
        )
        .await;

        let frame = self.frames.borrow().total;
        self.scroll(cx, |root| {
            root.detail_list.scroll_to(ListOffset {
                item_ix: root.detail_list.item_count(),
                offset_in_item: px(0.),
            });
            Ok(())
        })?;
        self.after_frame(cx, frame).await?;
        self.begin("append_bottom", cx);
        self.frames.borrow_mut().watch = ScrollWatch::Bottom;
        self.stream_for(cx, "bottom", Duration::from_secs(25 * self.run.soak as u64))
            .await?;

        let frame = self.frames.borrow().total;
        self.scroll(cx, |root| {
            let row = root
                .detail_rows
                .iter()
                .position(|row| row.turn_pos() == LONG_TURNS * 3 / 10)
                .ok_or("履歴の 30% の位置に移動できませんでした")?;
            root.detail_list.scroll_to(ListOffset {
                item_ix: row + 1,
                offset_in_item: px(0.),
            });
            Ok(())
        })?;
        self.after_frame(cx, frame).await?;
        let anchor = self
            .until(cx, Duration::from_secs(5), || {
                self.root
                    .read_with(cx, |root, _| {
                        let list = &root.detail_list;
                        let top = list.logical_scroll_top();
                        let row = top
                            .item_ix
                            .checked_sub(1)
                            .and_then(|index| root.detail_rows.get(index))?;
                        (row.turn_pos() == LONG_TURNS * 3 / 10
                            && !matches!(row, TranscriptRow::History(_)))
                        .then(|| ScrollWatch::Position {
                            row: Some(row.clone()),
                            in_row: top.offset_in_item.into(),
                            offset: list.scroll_px_offset_for_scrollbar().y.into(),
                        })
                    })
                    .ok()
                    .flatten()
            })
            .await
            .ok_or("履歴の 30% の位置の本文を表示できませんでした")?;
        self.begin("append_scrolled", cx);
        self.frames.borrow_mut().watch = anchor;
        self.stream_for(cx, "scrolled", Duration::from_secs(15 * self.run.soak as u64))
            .await?;

        self.begin("append_switch", cx);
        let mut writer = Writer::start(
            cx.background_executor(),
            &self.run.home,
            self.last_seq,
            "switch",
        );
        let move_between = async {
            let mut switches = Vec::new();
            let mut footprint = Vec::new();
            for _ in 0..10 * self.run.soak {
                for id in [SHORT, LONG] {
                    switches.push(self.select(cx, id).await?);
                    footprint.push(memory().map(|sample| sample.phys_footprint));
                }
            }
            Ok::<_, String>((switches, footprint))
        }
        .await;
        let count = writer.finish().await?;
        self.last_seq += count;
        let (switches, footprints) = move_between?;
        self.end(
            cx,
            json!({"switch": latency(&switches), "footprint_bytes": footprints, "appended": count}),
        )
        .await;

        self.begin("settle", cx);
        self.pause(cx, Duration::from_secs(75)).await;
        let turns = self
            .root
            .read_with(cx, |root, _| {
                root.list
                    .selected_detail()
                    .filter(|detail| detail.id.0 == LONG)
                    .map(|detail| detail.turns.len())
            })
            .map_err(|err| err.to_string())?;
        self.end(cx, json!({"displayed_long_turns": turns})).await;
        self.history_verdicts(turns, cx).await?;

        self.begin("resources_page", cx);
        let chart_points = self
            .root
            .update(cx, |root, cx| {
                root.settings.open = true;
                root.settings.select_page(crate::settings::Page::Resources);
                cx.notify();
                root.resources.bench_chart().1
            })
            .map_err(|err| err.to_string())?;
        self.pause(cx, Duration::from_secs(3)).await;
        self.root
            .update(cx, |root, cx| {
                root.settings.open = false;
                cx.notify();
            })
            .map_err(|err| err.to_string())?;
        self.pause(cx, Duration::from_secs(3)).await;
        self.end(cx, json!({"chart_points": chart_points})).await;

        self.begin("images_open", cx);
        let opened = Instant::now();
        let first = self.select(cx, IMAGES).await?;
        let target = self.gallery(cx).await?;
        let image_ready = self
            .until(
                cx,
                Duration::from_secs(15).saturating_sub(opened.elapsed()),
                || self.ready_images(target).then_some(ms(opened.elapsed())),
            )
            .await;
        self.end(
            cx,
            json!({"first_draw_ms": first, "all_visible_ms": image_ready,
            "load_elapsed_ms": image_ready.unwrap_or(15000.0), "loaded": image_ready.is_some()}),
        )
        .await;

        self.begin("images_idle", cx);
        self.pause(cx, Duration::from_secs(15)).await;
        self.end(cx, Value::Null).await;

        self.begin("images_scroll", cx);
        let frame = self.frames.borrow().total;
        self.scroll(cx, |root| {
            root.detail_list.scroll_to(ListOffset {
                item_ix: 0,
                offset_in_item: px(0.),
            });
            Ok(())
        })?;
        self.after_frame(cx, frame).await?;
        let anchors = self.scroll_images_forward(cx).await?;
        let forward_steps = anchors.len();
        let backward_steps = self.scroll_images_back(cx, &anchors).await?;
        let restored = self.gallery(cx).await?;
        self.pause(cx, Duration::from_secs(5)).await;
        let ready = self.ready_images(restored);
        self.end(
            cx,
            json!({"restored_images_ready": ready, "forward_steps": forward_steps,
            "backward_steps": backward_steps}),
        )
        .await;
        let mut report = self.run.report.lock().unwrap();
        let idle = report
            .phases
            .iter()
            .find(|phase| phase.name == "images_idle")
            .unwrap()
            .images
            .as_ref()
            .unwrap();
        let scroll = report
            .phases
            .iter()
            .find(|phase| phase.name == "images_scroll")
            .unwrap();
        let pass = image_ready.is_some()
            && ready
            && idle.decodes == 0
            && idle.evictions == 0
            && idle.not_ready == 0
            && scroll.frames.jump_frames == 0
            && scroll.frames.jump_frames_rows_changed == 0;
        let reason = format!(
            "初回全表示={} / 無操作中 デコード={} 退避={} 未表示={} / 復帰後全表示={} / 跳ね={} フレーム 行数変化中の跳ね={} フレーム",
            image_ready.is_some(),
            idle.decodes,
            idle.evictions,
            idle.not_ready,
            ready,
            scroll.frames.jump_frames,
            scroll.frames.jump_frames_rows_changed
        );
        report.verdicts.push(verdict("画像の安定", pass, reason));
        drop(report);

        self.wheel_scroll(cx, true).await?;
        self.select(cx, LONG).await?;
        self.wheel_scroll(cx, false).await?;
        Ok(())
    }

    async fn stream_for(
        &mut self,
        cx: &AsyncApp,
        label: &'static str,
        duration: Duration,
    ) -> Result<(), String> {
        let mut writer = Writer::start(
            cx.background_executor(),
            &self.run.home,
            self.last_seq,
            label,
        );
        self.pause(cx, duration).await;
        let count = writer.finish().await?;
        self.last_seq += count;
        self.end(cx, serde_json::json!({"appended": count})).await;
        Ok(())
    }

    async fn history_verdicts(&self, turns: Option<usize>, cx: &AsyncApp) -> Result<(), String> {
        let run = self.run;
        let expected = self.last_seq as usize;
        let (len, first, queue) = cx
            .background_executor()
            .spawn(async move {
                let records = events::load(&run.home, LONG)?;
                let queue = QueueStore::load(&run.home)?;
                Ok::<_, &'static str>((
                    records.len(),
                    records.first() == Some(&run.fixture.first),
                    queue,
                ))
            })
            .await?;
        let mut report = run.report.lock().unwrap();
        let append = report
            .phases
            .iter()
            .filter(|phase| phase.name.starts_with("append_"));
        let reloads: u64 = append.clone().map(|phase| phase.events_reload_long).sum();
        let dropped: u64 = append.map(|phase| phase.dropped_log_entries).sum();
        let (jumps, scroll_samples) = report
            .phases
            .iter()
            .filter(|phase| matches!(phase.name, "append_bottom" | "append_scrolled"))
            .fold((0, 0), |(jumps, samples), phase| {
                (
                    jumps + phase.frames.jump_frames,
                    samples + phase.frames.scroll_samples,
                )
            });
        report.verdicts.extend([
            verdict(
                "会話履歴の再読込",
                reloads == 0 && dropped == 0,
                format!("追記中の L 全件再読込 {reloads} 件 / ログ欠落 {dropped} 件"),
            ),
            verdict(
                "スクロールの跳ね",
                jumps == 0 && scroll_samples > 0,
                format!("全 {scroll_samples} 描画中 {jumps} フレーム"),
            ),
            verdict(
                "履歴の保持",
                len == expected && first && turns == Some(LONG_TURNS + 3),
                format!(
                    "イベント {len}/{expected} 件 / 先頭一致={first} / 画面のターン={turns:?}/{}",
                    LONG_TURNS + 3
                ),
            ),
            verdict(
                "キューの保持",
                queue == run.fixture.queue,
                format!(
                    "L の保留キュー {} 件 / 保存内容一致={}",
                    queue.list(&fixture::key(LONG)).len(),
                    queue == run.fixture.queue
                ),
            ),
        ]);
        Ok(())
    }

    async fn gallery(&self, cx: &mut AsyncApp) -> Result<u64, String> {
        let gallery_row = |root: &RootView| {
            root.detail_rows.iter().position(|row| {
            matches!(row, TranscriptRow::WorkImages { turn, .. } if *turn == fixture::GALLERY_TURN)
        })
        };
        if self
            .root
            .read_with(cx, |root, _| gallery_row(root))
            .map_err(|err| err.to_string())?
            .is_none()
        {
            // Bring the archived turn within the normal history prefetch window.
            self.scroll(cx, |root| {
                let row = root
                    .detail_rows
                    .iter()
                    .position(|row| row.turn_pos() == fixture::GALLERY_TURN)
                    .ok_or("画像ギャラリーのターンがありません")?;
                root.detail_list.scroll_to(ListOffset {
                    item_ix: row + 1,
                    offset_in_item: px(0.),
                });
                Ok(())
            })?;
            self.until(cx, Duration::from_secs(5), || {
                self.root
                    .read_with(cx, |root, _| gallery_row(root))
                    .ok()
                    .flatten()
            })
            .await
            .ok_or("画像ギャラリーの本文を表示できませんでした")?;
        }

        let frame = self.frames.borrow().total;
        self.scroll(cx, |root| {
            let row = gallery_row(root).ok_or("画像ギャラリー行がありません")?;
            root.detail_list.scroll_to(ListOffset {
                item_ix: row + 1,
                offset_in_item: px(0.),
            });
            Ok(())
        })?;
        self.after_frame(cx, frame).await?;
        Ok(frame)
    }

    fn ready_images(&self, after: u64) -> bool {
        self.frames
            .borrow()
            .image_frame
            .is_some_and(|(frame, visible, missing)| {
                frame > after && visible >= MIN_VISIBLE_IMAGES && missing == 0
            })
    }

    async fn scroll_images_forward(
        &self,
        cx: &mut AsyncApp,
    ) -> Result<Vec<(Option<TranscriptRow>, gpui::Pixels)>, String> {
        let mut anchors = Vec::new();
        loop {
            let anchor = self
                .root
                .read_with(cx, |root, _| {
                    let list = &root.detail_list;
                    let top = list.logical_scroll_top();
                    let end = top.item_ix == list.item_count()
                        || list
                            .bounds_for_item(list.item_count().saturating_sub(1))
                            .is_some_and(|bounds| {
                                bounds.bottom() <= list.viewport_bounds().bottom() + px(1.)
                            });
                    (!end).then(|| {
                        let row = top
                            .item_ix
                            .checked_sub(1)
                            .and_then(|index| root.detail_rows.get(index));
                        (row.cloned(), top.offset_in_item)
                    })
                })
                .map_err(|err| err.to_string())?;
            let Some(anchor) = anchor else { break };
            anchors.push(anchor);
            let frame = self.frames.borrow().total;
            self.scroll(cx, |root| {
                root.detail_list.scroll_by(px(300.));
                Ok(())
            })?;
            self.pause(cx, Duration::from_millis(200)).await;
            self.after_frame(cx, frame).await?;
        }
        eprintln!(
            "bench.images_scroll direction=forward steps={}",
            anchors.len()
        );
        Ok(anchors)
    }

    async fn scroll_images_back(
        &self,
        cx: &mut AsyncApp,
        anchors: &[(Option<TranscriptRow>, gpui::Pixels)],
    ) -> Result<usize, String> {
        for (anchor, offset) in anchors.iter().rev() {
            let frame = self.frames.borrow().total;
            self.scroll(cx, |root| {
                // The list drops measured heights when a history window is
                // evicted. Replay the forward 300 px positions so the return
                // trip still visits those parts of the conversation.
                let position = if let Some(anchor) = anchor {
                    let exact = root
                        .detail_rows
                        .iter()
                        .position(|row| row.same_slot(anchor));
                    let row = exact
                        .or_else(|| {
                            root.detail_rows
                                .iter()
                                .position(|row| row.turn_pos() == anchor.turn_pos())
                        })
                        .ok_or("復路のスクロール位置が見つかりませんでした")?;
                    ListOffset {
                        item_ix: row + 1,
                        offset_in_item: exact.map_or(px(0.), |_| *offset),
                    }
                } else {
                    ListOffset {
                        item_ix: 0,
                        offset_in_item: *offset,
                    }
                };
                root.detail_list.scroll_to(position);
                Ok(())
            })?;
            self.pause(cx, Duration::from_millis(200)).await;
            self.after_frame(cx, frame).await?;
        }
        eprintln!(
            "bench.images_scroll direction=backward steps={}",
            anchors.len()
        );
        Ok(anchors.len())
    }
}

struct Writer {
    stop: Arc<AtomicBool>,
    job: Option<Task<Result<u64, String>>>,
}

impl Writer {
    fn start(
        executor: &BackgroundExecutor,
        home: &Path,
        baseline: u64,
        label: &'static str,
    ) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_signal = stop.clone();
        let home = home.to_path_buf();
        let timer = executor.clone();
        let job = executor.spawn(async move {
            let turn = format!("append-{label}");
            let mut seq = baseline;
            let mut push = |event| {
                events::append(
                    &home,
                    &ThreadEvent {
                        thread_id: ThreadId(LONG.into()),
                        seq: seq + 1,
                        at_ms: fixture::now_ms(),
                        event,
                    },
                )
                .map_err(|error| format!("{label} の追記 seq={} error={error}", seq + 1))?;
                seq += 1;
                Ok::<_, String>(())
            };
            push(AgentEvent::TurnStarted {
                turn_id: turn.clone(),
            })?;
            push(fixture::item(
                &turn,
                "user",
                ItemKind::UserMessage,
                "結果の続きをまとめてください。",
            ))?;
            let mut chunk = 0;
            while !stop_signal.load(Ordering::Relaxed) {
                let next = Instant::now() + Duration::from_millis(50);
                push(fixture::delta(
                    &turn,
                    "answer",
                    DeltaStream::Message,
                    fixture::fill(format!("\n\n追記 {chunk:03} "), 200),
                ))?;
                if chunk % 40 == 20 {
                    let tool = format!("command-{chunk}");
                    push(fixture::item(
                        &turn,
                        &tool,
                        ItemKind::Command,
                        "wc -l report.md",
                    ))?;
                    push(fixture::delta(
                        &turn,
                        &tool,
                        DeltaStream::CommandOutput,
                        "42 report.md\n".into(),
                    ))?;
                }
                chunk += 1;
                timer
                    .timer(next.saturating_duration_since(Instant::now()))
                    .await;
            }
            push(AgentEvent::TurnCompleted {
                turn_id: turn,
                outcome: TurnOutcome::Completed,
            })?;
            Ok(seq - baseline)
        });
        Self {
            stop,
            job: Some(job),
        }
    }

    async fn finish(&mut self) -> Result<u64, String> {
        self.stop.store(true, Ordering::Relaxed);
        self.job.take().unwrap().await
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy, Serialize)]
struct Memory {
    phys_footprint: u64,
    process_peak: u64,
    graphics: u64,
    heap_in_use: u64,
    heap_allocated: u64,
}

#[derive(Default)]
struct Samples {
    last: Option<Memory>,
    max: Option<Memory>,
    count: usize,
}

impl Samples {
    fn add(&mut self, sample: Memory) {
        self.count += 1;
        self.last = Some(sample);
        let max = self.max.get_or_insert(sample);
        max.phys_footprint = max.phys_footprint.max(sample.phys_footprint);
        max.process_peak = max.process_peak.max(sample.process_peak);
        max.graphics = max.graphics.max(sample.graphics);
        max.heap_in_use = max.heap_in_use.max(sample.heap_in_use);
        max.heap_allocated = max.heap_allocated.max(sample.heap_allocated);
    }
}

struct Sampler(Arc<Mutex<Option<Samples>>>);

impl Sampler {
    fn new() -> Self {
        Self(Arc::default())
    }

    fn start(&self, executor: &BackgroundExecutor) {
        let observer = self.0.clone();
        let timer = executor.clone();
        executor
            .spawn(async move {
                loop {
                    let next = Instant::now() + Duration::from_millis(100);
                    {
                        let mut phase = observer.lock().unwrap();
                        if let Some(phase) = phase.as_mut() {
                            if let Some(sample) = memory() {
                                phase.add(sample);
                            }
                        }
                    }
                    timer
                        .timer(next.saturating_duration_since(Instant::now()))
                        .await;
                }
            })
            .detach();
    }

    fn begin(&self) {
        let mut current = Samples::default();
        if let Some(sample) = memory() {
            current.add(sample);
        }
        *self.0.lock().unwrap() = Some(current);
    }

    fn end(&self) -> Samples {
        let mut phase = self.0.lock().unwrap().take().unwrap();
        if let Some(sample) = memory() {
            phase.add(sample);
        }
        phase
    }
}

#[cfg(target_os = "macos")]
mod mac {
    use super::Memory;
    use gpui::Window;
    use objc2::{rc::Retained, runtime::ProtocolObject};
    use objc2_app_kit::NSView;
    use objc2_foundation::{NSActivityOptions, NSObjectProtocol, NSProcessInfo, NSString};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use std::ffi::{c_int, c_uint, c_void};

    const TASK_VM_INFO: c_int = 22;
    const RUSAGE_INFO_V4: c_int = 4;

    // macOS SDK mach/task_info.h, TASK_VM_INFO_REV3_COUNT. Keep the fields
    // preceding each used ledger entry in place, including all rev3 ledgers.
    #[repr(C)]
    #[derive(Default)]
    struct VmInfo {
        prefix: [u64; 18],
        phys_footprint: u64,
        min_address: u64,
        max_address: u64,
        process_peak: i64,
        other_ledgers: [i64; 12],
        graphics: i64,
        graphics_compressed: i64,
        remaining_ledgers: [i64; 6],
    }

    #[repr(C)]
    #[derive(Default)]
    struct MallocStatistics {
        blocks_in_use: c_uint,
        size_in_use: usize,
        max_size_in_use: usize,
        size_allocated: usize,
    }

    // macOS SDK sys/resource.h, struct rusage_info_v4 (including the 16-byte UUID).
    #[repr(C)]
    #[derive(Default)]
    struct RUsage {
        prefix: [u64; 19],
        disk_written: u64,
        suffix: [u64; 17],
    }

    unsafe extern "C" {
        static mach_task_self_: c_uint;
        fn task_info(task: c_uint, flavor: c_int, info: *mut c_int, count: *mut c_uint) -> c_int;
        fn malloc_zone_statistics(zone: *const c_void, stats: *mut MallocStatistics);
        fn proc_pid_rusage(pid: c_int, flavor: c_int, buffer: *mut c_void) -> c_int;
    }

    pub(super) struct Activity {
        process: Retained<NSProcessInfo>,
        token: Retained<ProtocolObject<dyn NSObjectProtocol>>,
    }

    impl Activity {
        pub(super) fn start() -> Self {
            // App Nap coalesces timers during idle UI periods. Keep the benchmark
            // workload scheduled without changing the system's sleep settings.
            let process = NSProcessInfo::processInfo();
            let token = process.beginActivityWithOptions_reason(
                NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
                &NSString::from_str("Hisyocode memory benchmark"),
            );
            Self { process, token }
        }
    }

    impl Drop for Activity {
        fn drop(&mut self) {
            // SAFETY: this token was returned by beginActivityWithOptions on this process.
            unsafe { self.process.endActivity(&self.token) };
        }
    }

    pub(super) fn show(window: &Window) {
        if let Some(window) = view(window).and_then(NSView::window) {
            window.orderFrontRegardless();
        }
        request_display(window);
    }

    pub(super) fn request_display(window: &Window) {
        if let Some(view) = view(window) {
            view.setNeedsDisplay(true);
        }
    }

    fn view(window: &Window) -> Option<&NSView> {
        let Ok(handle) = HasWindowHandle::window_handle(window) else {
            return None;
        };
        let RawWindowHandle::AppKit(handle) = handle.as_raw() else {
            return None;
        };
        // SAFETY: the handle borrows this live GPUI window's NSView on the main thread.
        Some(unsafe { &*handle.ns_view.cast::<NSView>().as_ptr() })
    }

    pub(super) fn memory() -> Option<Memory> {
        let mut vm = VmInfo::default();
        let expected = (std::mem::size_of::<VmInfo>() / std::mem::size_of::<c_int>()) as c_uint;
        let mut count = expected;
        // SAFETY: the writable buffer holds count Mach integers and the task port is our own.
        let status = unsafe {
            task_info(
                mach_task_self_,
                TASK_VM_INFO,
                (&mut vm as *mut VmInfo).cast(),
                &mut count,
            )
        };
        if status != 0 || count < expected {
            return None;
        }
        let mut malloc = MallocStatistics::default();
        // SAFETY: null asks libmalloc to sum all zones into this writable statistics struct.
        unsafe { malloc_zone_statistics(std::ptr::null(), &mut malloc) };
        Some(Memory {
            phys_footprint: vm.phys_footprint,
            process_peak: vm.process_peak.max(0) as u64,
            graphics: vm.graphics.saturating_add(vm.graphics_compressed).max(0) as u64,
            heap_in_use: malloc.size_in_use as u64,
            heap_allocated: malloc.size_allocated as u64,
        })
    }

    pub(super) fn disk_written() -> Option<u64> {
        let mut usage = RUsage::default();
        // SAFETY: the buffer is exactly the size and alignment of rusage_info_v4.
        let status = unsafe {
            proc_pid_rusage(
                std::process::id() as c_int,
                RUSAGE_INFO_V4,
                (&mut usage as *mut RUsage).cast(),
            )
        };
        (status == 0).then_some(usage.disk_written)
    }
}

#[cfg(target_os = "macos")]
use mac::{disk_written, memory};
#[cfg(not(target_os = "macos"))]
fn memory() -> Option<Memory> {
    None
}
#[cfg(not(target_os = "macos"))]
fn disk_written() -> Option<u64> {
    None
}

#[derive(Serialize)]
struct Footprint {
    total: u64,
    heap: u64,
    malloc_dirty: u64,
    graphics: u64,
    other: u64,
}

fn footprint(home: &Path) -> Result<Footprint, String> {
    let path = home.join("bench-footprint.json");
    let stderr = home.join("bench-footprint.stderr");
    let _ = fs::remove_file(&path); // footprint requires a new JSON output file.
    let mut child = hisyocode_core::sys::cmd("/usr/bin/footprint")
        .arg("-j")
        .arg(&path)
        .arg("-p")
        .arg(std::process::id().to_string())
        .stdout(Stdio::null())
        .stderr(File::create(&stderr).map_err(|err| err.to_string())?)
        .spawn()
        .map_err(|err| err.to_string())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(status) = child.try_wait().map_err(|err| err.to_string())? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().map_err(|err| err.to_string())?;
            child.wait().map_err(|err| err.to_string())?;
            return Err("footprint が 5 秒以内に完了しませんでした".into());
        }
        thread::sleep(Duration::from_millis(20));
    };
    if !status.success() {
        let message = fs::read_to_string(stderr).unwrap_or_default();
        return Err(format!(
            "{status} {}",
            message.lines().take(3).collect::<Vec<_>>().join(" ")
        ));
    }
    let graphics = memory()
        .map(|sample| sample.graphics)
        .ok_or("footprint 直後の graphics ledger を取得できませんでした")?;
    let raw = File::open(path).map_err(|err| err.to_string())?;
    let json: Value = serde_json::from_reader(raw).map_err(|err| err.to_string())?;
    let total = json["total footprint"]
        .as_u64()
        .ok_or("footprint の合計がありません")?;
    let categories = json["processes"]
        .as_array()
        .and_then(|processes| {
            processes
                .iter()
                .find(|process| process["pid"].as_u64() == Some(u64::from(std::process::id())))
        })
        .and_then(|process| process["categories"].as_object())
        .ok_or("footprint のプロセス分類がありません")?;
    let mut malloc_dirty = 0;
    let mut other = 0;
    for (category, bytes) in categories {
        let dirty = bytes["dirty"].as_u64().unwrap_or_default();
        let charge = dirty + bytes["swapped"].as_u64().unwrap_or_default();
        if category.starts_with("Malloc") {
            malloc_dirty += dirty;
        } else if category.starts_with("IOSurface")
            || category.starts_with("IOAccelerator")
            || category.ends_with("(graphics)")
        {
            continue;
        } else {
            other += charge;
        }
    }
    let heap = total.saturating_sub(graphics).saturating_sub(other);
    Ok(Footprint {
        total,
        heap,
        malloc_dirty,
        graphics,
        other,
    })
}

fn log_counts(home: &Path, start: u64, end: u64) -> (u64, u64, u64) {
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

fn ms(time: Duration) -> f64 {
    time.as_secs_f64() * 1000.
}

fn latency(values: &[f64]) -> Value {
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

fn slope(rounds: &[Option<u64>]) -> Option<f64> {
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

fn verdict(check: &'static str, pass: bool, reason: String) -> Verdict {
    Verdict {
        check,
        status: if pass { "PASS" } else { "FAIL" },
        reason,
    }
}

fn print_report(report: &Report) {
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
