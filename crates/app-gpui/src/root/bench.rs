//! Synthetic desktop workload. This module is compiled only with the bench feature.
mod fixture;

use self::fixture::{IMAGES, LONG, LONG_EVENTS, LONG_TURNS, MEDIUM, SHORT};
use super::{Focus, RootView, TurnSpinnerWindow};
use crate::{session_list::TranscriptRow, transcript::image as transcript_image};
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

mod driver;
mod report;
mod sampler;

use driver::Driver;
use report::{latency, log_counts, ms, print_report, slope, verdict};
use sampler::{Footprint, Memory, Sampler, Writer, footprint};
#[cfg(not(target_os = "macos"))]
use sampler::{disk_written, memory};
#[cfg(target_os = "macos")]
use sampler::mac;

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
mod tests;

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
            log_start: hisyocode_core::sys::now_ms(),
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

#[cfg(target_os = "macos")]
use mac::{disk_written, memory};
