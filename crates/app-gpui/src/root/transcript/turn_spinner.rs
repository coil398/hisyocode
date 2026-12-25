use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::Duration,
};

use gpui::{
    canvas, div, percentage, prelude::*, px, rgb, size, AnyElement, AnyView, App, Bounds, ContentMask,
    Context, Entity, Global, Pixels, ShapedLine, SharedString, Task, TextRun, TextStyle,
    Transformation, Window,
};

use super::{live_duration::LiveDurations, RootView};
use crate::ui::{icon, Icon};

const SIZE: Pixels = px(14.);
const TURN: Duration = Duration::from_secs(3);
/// 回る印と光る文字を描き直す間隔。動きは時刻から決めるので、画面の更新周期には合わせない。
const FRAME: Duration = Duration::from_millis(33);

#[derive(Clone, Copy)]
struct Placement {
    bounds: Bounds<Pixels>,
    clip: Bounds<Pixels>,
    color: u32,
}

#[derive(Clone, Default)]
pub(in crate::root) struct ShimmerPlacement {
    bounds: Bounds<Pixels>,
    clip: Bounds<Pixels>,
    bands: [(ShapedLine, Pixels); 3],
    line_height: Pixels,
}

type ShimmerSlots = Rc<RefCell<HashMap<String, Rc<RefCell<Option<ShimmerPlacement>>>>>>;

struct ShimmerText {
    font_size: Pixels,
    run: TextRun,
    colors: (u32, u32),
    lines: [ShapedLine; 3],
}

#[derive(Default)]
struct ShimmerTextCache(RefCell<HashMap<SharedString, ShimmerText>>);

impl Global for ShimmerTextCache {}

#[derive(Clone)]
pub(in crate::root) struct TurnSpinner {
    placement: Rc<Cell<Option<Placement>>>,
    shimmers: ShimmerSlots,
    sidebar_shimmers: ShimmerSlots,
}

impl Default for TurnSpinner {
    fn default() -> Self {
        Self {
            placement: Rc::new(Cell::new(None)),
            shimmers: Rc::default(),
            sidebar_shimmers: Rc::default(),
        }
    }
}

impl TurnSpinner {
    pub(in crate::root) fn clear(&self) {
        self.placement.set(None);
        self.shimmers.borrow_mut().clear();
    }

    pub(in crate::root) fn clear_sidebar_shimmers(&self) {
        self.sidebar_shimmers.borrow_mut().clear();
    }

    fn slot(&self, color: u32) -> impl IntoElement {
        let placement = self.placement.clone();
        canvas(
            move |bounds, window, _| {
                let clip = window.content_mask().bounds;
                placement.set(bounds.intersects(&clip).then_some(Placement { bounds, clip, color }));
            },
            |_, (), _, _| {},
        )
        .size(SIZE)
        .flex_shrink_0()
    }

    pub(in crate::root) fn shimmer_text(
        &self, id: impl Into<String>, text: impl Into<gpui::SharedString>, base: u32, highlight: u32,
    ) -> gpui::Div {
        Self::shimmer_slot(&self.shimmers, id, text, base, highlight)
    }

    pub(in crate::root) fn sidebar_shimmer(
        &self, id: impl Into<String>, text: impl Into<gpui::SharedString>, base: u32, highlight: u32,
    ) -> gpui::Div {
        Self::shimmer_slot(&self.sidebar_shimmers, id, text, base, highlight)
    }

    fn shimmer_slot(
        slots: &ShimmerSlots, id: impl Into<String>, text: impl Into<gpui::SharedString>, base: u32, highlight: u32,
    ) -> gpui::Div {
        let id = id.into();
        let text = text.into();
        let placement = {
            let mut slots = slots.borrow_mut();
            slots.entry(id.clone())
                .or_insert_with(|| Rc::new(RefCell::new(None)))
                .clone()
        };
        div()
            .relative()
            .whitespace_nowrap()
            .text_color(rgb(base))
            .child(text.clone())
            .child(canvas(
                |_, _, _| (),
                move |bounds, (), window, cx| {
                    let clip = window.content_mask().bounds.intersect(&bounds);
                    if clip.is_empty() {
                        *placement.borrow_mut() = None;
                        return;
                    }
                    let style = window.text_style();
                    let font_size = style.font_size.to_pixels(window.rem_size());
                    let mut run = style.to_run(text.len());
                    run.color = rgb(base).into();
                    if cx.try_global::<ShimmerTextCache>().is_none() {
                        cx.set_global(ShimmerTextCache::default());
                    }
                    let mut cache = cx.global::<ShimmerTextCache>().0.borrow_mut();
                    let colors = (base, highlight);
                    if cache.get(&text).is_none_or(|cached| {
                        cached.font_size != font_size || cached.run != run || cached.colors != colors
                    }) {
                        if cache.len() == 512 && !cache.contains_key(&text) {
                            cache.clear();
                        }
                        let lines = shape_shimmer_lines(&text, font_size, &run, colors, window);
                        cache.insert(text.clone(), ShimmerText { font_size, run, colors, lines });
                    }
                    *placement.borrow_mut() = Some(ShimmerPlacement {
                        bounds,
                        clip,
                        bands: shimmer_bands(cache[&text].lines.clone(), bounds.size.width),
                        line_height: window.line_height(),
                    });
                },
            ).absolute().inset_0())
    }

    pub(in crate::root) fn clear_shimmer(&self, id: &str) {
        self.shimmers.borrow_mut().remove(id);
    }
}

fn mix_color(base: u32, highlight: u32, amount: f32) -> u32 {
    let channel = |shift: u32| {
        let base = (base >> shift) & 0xffu32;
        let highlight = (highlight >> shift) & 0xffu32;
        (base as f32 + (highlight as f32 - base as f32) * amount).round() as u32
    };
    (channel(16) << 16) | (channel(8) << 8) | channel(0)
}

/// 時刻 `now` が、`period` ごとにくり返す動きのどこに当たるか。
pub(in crate::root) fn loop_phase(now: Duration, period: Duration) -> f32 {
    (now.as_millis() % period.as_millis()) as f32 / period.as_millis() as f32
}

pub(in crate::root) fn shape_shimmer_bands(
    text: &SharedString, style: &TextStyle, colors: (u32, u32), width: Pixels, window: &Window,
) -> [(ShapedLine, Pixels); 3] {
    let font_size = style.font_size.to_pixels(window.rem_size());
    let lines = shape_shimmer_lines(text, font_size, &style.to_run(text.len()), colors, window);
    shimmer_bands(lines, width)
}

fn shape_shimmer_lines(
    text: &SharedString, font_size: Pixels, run: &TextRun, (base, highlight): (u32, u32), window: &Window,
) -> [ShapedLine; 3] {
    let shape = |color| {
        let mut run = run.clone();
        run.color = rgb(color).into();
        window.text_system().shape_line(text.clone(), font_size, &[run], None)
    };
    [shape(mix_color(base, highlight, 0.28)), shape(mix_color(base, highlight, 0.62)), shape(highlight)]
}

fn shimmer_bands([outer, inner, highlight]: [ShapedLine; 3], width: Pixels) -> [(ShapedLine, Pixels); 3] {
    [
        (outer, px(42.).min(width * 0.8)),
        (inner, px(24.).min(width * 0.5)),
        (highlight, px(10.).min(width * 0.25)),
    ]
}

pub(in crate::root) fn paint_shimmer_bands(
    bands: &[(ShapedLine, Pixels); 3], bounds: Bounds<Pixels>, clip: Bounds<Pixels>,
    line_height: Pixels, phase: f32, window: &mut Window, cx: &mut App,
) -> bool {
    let visible = window.content_mask().bounds;
    let Some(clip) = visible_shimmer_clip(bounds, clip, visible) else { return false };
    for (line, band) in bands {
        let left = bounds.left() - *band + (bounds.size.width + *band * 2.) * phase;
        let stripe = Bounds::new(gpui::point(left, bounds.top()), size(*band, bounds.size.height));
        let stripe = clip.intersect(&stripe);
        if stripe.is_empty() { continue; }
        window.with_content_mask(Some(ContentMask { bounds: stripe }), |window| {
            let _ = line.paint(bounds.origin, line_height, window, cx);
        });
    }
    true
}

fn paint_shimmers(slots: &ShimmerSlots, phase: f32, window: &mut Window, cx: &mut App) -> bool {
    let mut animated = false;
    for slot in slots.borrow().values() {
        if let Some(row) = slot.borrow().as_ref() {
            animated |= paint_shimmer_bands(&row.bands, row.bounds, row.clip, row.line_height, phase, window, cx);
        }
    }
    animated
}

fn visible_shimmer_clip(
    bounds: Bounds<Pixels>,
    clip: Bounds<Pixels>,
    visible: Bounds<Pixels>,
) -> Option<Bounds<Pixels>> {
    let clip = clip.intersect(&visible).intersect(&bounds);
    (!clip.is_empty()).then_some(clip)
}

impl RootView {
    pub(in crate::root) fn can_paint_over_main_view(&self) -> bool {
        self.lightbox.is_none()
            && !self.palette.open
            && !self.folder_editor_open()
            && self.sidebar_context.is_none()
            && self.pending_confirm.is_none()
            && self.settings.mcp.pending.is_none()
            && self.lightbox.is_none()
    }

    pub(in crate::root) fn turn_spinner_icon(&self, color: u32) -> AnyElement {
        if let Some(spinner) = self.turn_spinner.as_ref().filter(|_| self.can_paint_over_main_view()) {
            return spinner.slot(color).into_any_element();
        }
        icon(Icon::LoaderCircle, SIZE, color).into_any_element()
    }
}

pub(in crate::root) struct TurnSpinnerWindow {
    pub(in crate::root) root: Entity<RootView>,
    spinner: TurnSpinner,
    durations: LiveDurations,
    frame: Rc<RefCell<Option<Task<()>>>>,
}

impl TurnSpinnerWindow {
    pub(in crate::root) fn new(root: Entity<RootView>, cx: &mut App) -> Self {
        let spinner = TurnSpinner::default();
        let durations = LiveDurations::new(cx);
        root.update(cx, |root, _| {
            root.turn_spinner = Some(spinner.clone());
            root.live_durations = Some(durations.clone());
        });
        Self { root, spinner, durations, frame: Rc::default() }
    }
}

impl Render for TurnSpinnerWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // GPUI forces descendants to repaint when a cached parent is dirty.
        // Keep the shell uncached so the composer and animation reuse its child caches.
        let root = AnyView::from(self.root.clone());
        let placement = self.spinner.placement.clone();
        let shimmers = self.spinner.shimmers.clone();
        let sidebar_shimmers = self.spinner.sidebar_shimmers.clone();
        let show_sidebar = !self.root.read(cx).settings.open && !self.root.read(cx).sidebar.collapsed;
        let durations = self.durations.clone();
        let now = durations.now();
        let frame = self.frame.clone();
        let handle = cx.weak_entity();
        let active = !self.root.read(cx).desktop_services || window.is_window_active();
        let animate = active
            && (cx.try_global::<crate::theme::MotionPreference>().is_none() || !crate::theme::reduce_motion(cx));
        let shimmer_allowed = self.root.read(cx).can_paint_over_main_view();
        let layer = canvas(
            move |_, window, cx| {
                let Placement {
                    bounds,
                    clip,
                    color,
                } = placement.get()?;
                let mut icon = icon(Icon::LoaderCircle, SIZE, color).when(animate, |icon| {
                    let turned = loop_phase(now, TURN);
                    #[cfg(test)]
                    ANIMATION_PHASE.set(Some(turned));
                    icon.with_transformation(Transformation::rotate(percentage(turned)))
                }).into_any_element();
                window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                    icon.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                });
                Some((icon, clip))
            },
            move |_, icon, window, cx| {
                let mut moving = false;
                if let Some((mut icon, clip)) = icon {
                    moving = animate;
                    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                        icon.paint(window, cx);
                    });
                }
                let shimmer = shimmer_allowed && animate;
                let phase = loop_phase(now, crate::theme::MOTION_SHIMMER);
                let tick = handle.clone();
                moving |= durations.paint(window, cx, active, (show_sidebar && shimmer).then_some(phase), move |cx| {
                    let _ = tick.update(cx, |_, cx| cx.notify());
                });
                if shimmer && window.is_window_active() {
                    moving |= paint_shimmers(&shimmers, phase, window, cx);
                    if show_sidebar {
                        moving |= paint_shimmers(&sidebar_shimmers, phase, window, cx);
                    }
                }
                let mut pending = frame.borrow_mut();
                if !moving {
                    *pending = None;
                } else if pending.is_none() {
                    let timer = cx.background_executor().timer(FRAME);
                    let frame = Rc::downgrade(&frame);
                    *pending = Some(cx.spawn(async move |cx| {
                        timer.await;
                        if let Some(frame) = frame.upgrade() {
                            *frame.borrow_mut() = None;
                        }
                        let _ = handle.update(cx, |_, cx| cx.notify());
                    }));
                }
            },
        )
        .absolute();
        div().size_full().child(root).child(layer)
    }
}

#[cfg(test)]
thread_local! {
    static ANIMATION_PHASE: Cell<Option<f32>> = const { Cell::new(None) };
}

#[cfg(test)]
#[test]
fn shimmer_does_not_schedule_frames_for_hidden_or_offscreen_text() {
    let bounds = Bounds::new(gpui::point(px(10.), px(10.)), size(px(80.), px(18.)));
    let visible = Bounds::new(gpui::point(px(0.), px(0.)), size(px(100.), px(100.)));
    let offscreen = Bounds::new(gpui::point(px(120.), px(120.)), size(px(20.), px(20.)));
    assert!(visible_shimmer_clip(bounds, bounds, offscreen).is_none());
    assert!(visible_shimmer_clip(bounds, bounds, visible).is_some());
}

#[cfg(test)]
#[gpui::test]
fn spinner_frames_reuse_the_running_turn_layout(cx: &mut gpui::TestAppContext) {
    use crate::ui_diagnostics::{draw_for_bounds, measure_frame};
    use hisyocode_core::{event_replay::session_from_events, session::TurnStatus};
    use std::time::Instant;

    let clock = cx.executor();
    let (layer, cx) = cx.add_window_view(|_, cx| {
        let events: Vec<_> = include_str!("../../../../core/tests/fixtures/agy/progress.jsonl")
            .lines()
            .take(1511)
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let root = cx.new(|_| {
            let mut root =
                RootView::with_sessions(vec![session_from_events("spinner", None, &events)]);
            root.list.select(0);
            root
        });
        TurnSpinnerWindow::new(root, cx)
    });
    let root = layer.read_with(cx, |layer, _| layer.root.clone());
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(draw_for_bounds);
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    draw(cx);
    draw(cx);
    assert!(cx.debug_bounds("turn-progress").is_some());
    assert!(layer.read_with(cx, |layer, _| layer.spinner.shimmers.borrow()
        .get("turn-progress-activity").is_some_and(|slot| slot.borrow().is_some())));

    let mut previous = ANIMATION_PHASE.take().unwrap();
    let mut costs = Vec::new();
    // A 120 Hz display passes 120 refreshes per second. Only the timer may redraw the window.
    for _ in 0..120 {
        let started = Instant::now();
        let spans = measure_frame(|| {
            clock.advance_clock(Duration::from_secs_f64(1. / 120.));
            cx.run_until_parked();
        });
        assert!(!spans.iter().any(|(name, _)| matches!(
            *name, "render.transcript" | "render.sidebar" | "render.right_panel"
        )));
        let drawn = spans.iter().filter(|(name, _)| *name == "render.root").count();
        assert_eq!(ANIMATION_PHASE.take().map(|phase| phase != std::mem::replace(&mut previous, phase)),
            (drawn > 0).then_some(true), "the spinner advances whenever the window is drawn");
        costs.extend(std::iter::repeat_n(started.elapsed(), drawn));
    }
    // The elapsed label adds one draw at the turn of the second.
    assert!((25..=33).contains(&costs.len()), "{} draws in one second", costs.len());
    costs.sort();
    eprintln!("spinner: {} draws in one second, p50={:?} max={:?}", costs.len(), costs[costs.len() / 2], costs[costs.len() - 1]);

    for open in [true, false] {
        root.update(cx, |root, cx| {
            root.palette.open = open;
            cx.notify();
        });
        assert_eq!(ANIMATION_PHASE.take().is_none(), open);
        assert_eq!(layer.read_with(cx, |layer, _| layer.frame.borrow().is_none()), open);
    }

    root.update(cx, |root, cx| {
        root.list
            .selected_session_mut()
            .unwrap()
            .turns
            .last_mut()
            .unwrap()
            .status = TurnStatus::Completed;
        cx.notify();
    });
    draw(cx);
    assert!(layer.read_with(cx, |layer, _| layer.spinner.placement.get().is_none()));
    assert!(layer.read_with(cx, |layer, _| !layer.spinner.shimmers.borrow()
        .contains_key("turn-progress-activity")));
    assert!(ANIMATION_PHASE.take().is_none());
    assert!(layer.read_with(cx, |layer, _| layer.frame.borrow().is_none()), "nothing schedules a frame at rest");
}
