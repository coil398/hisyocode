use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gpui::{
    canvas, div, percentage, prelude::*, px, rgb, size, Animation, AnimationElement, AnimationExt,
    AnyElement, AnyView, App, Bounds, ContentMask, Context, Entity, Global, Pixels, ShapedLine, Svg,
    SharedString, TextRun, TextStyle, Transformation, Window,
};

use super::{live_duration::LiveDurations, RootView};
use crate::ui::{icon, Icon};

const SIZE: Pixels = px(14.);

#[derive(Clone, Copy)]
struct Placement {
    bounds: Bounds<Pixels>,
    clip: Bounds<Pixels>,
    color: u32,
}

#[derive(Clone, Default)]
pub(super) struct ShimmerPlacement {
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
pub(super) struct TurnSpinner {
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
    pub(super) fn clear(&self) {
        self.placement.set(None);
        self.shimmers.borrow_mut().clear();
    }

    pub(super) fn clear_sidebar_shimmers(&self) {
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

    pub(super) fn shimmer_text(
        &self, id: impl Into<String>, text: impl Into<gpui::SharedString>, base: u32, highlight: u32,
    ) -> gpui::Div {
        Self::shimmer_slot(&self.shimmers, id, text, base, highlight)
    }

    pub(super) fn sidebar_shimmer(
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

    pub(super) fn clear_shimmer(&self, id: &str) {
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

pub(super) fn shimmer_phase() -> f32 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let period = crate::theme::MOTION_SHIMMER;
    (now.as_millis() % period.as_millis()) as f32 / period.as_millis() as f32
}

pub(super) fn shape_shimmer_bands(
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

pub(super) fn paint_shimmer_bands(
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

fn paint_shimmers(slots: &ShimmerSlots, window: &mut Window, cx: &mut App, allowed: bool) {
    if !allowed || !window.is_window_active() || slots.borrow().is_empty() {
        return;
    }
    let phase = shimmer_phase();
    let mut animated = false;
    for slot in slots.borrow().values() {
        if let Some(row) = slot.borrow().as_ref() {
            animated |= paint_shimmer_bands(&row.bands, row.bounds, row.clip, row.line_height, phase, window, cx);
        }
    }
    if animated {
        window.request_animation_frame();
    }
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
    pub(super) fn can_paint_over_main_view(&self) -> bool {
        self.lightbox.is_none()
            && !self.palette.open
            && self.workspace_editor.is_none()
            && self.sidebar_context.is_none()
            && self.pending_confirm.is_none()
            && self.settings.mcp.pending.is_none()
            && self.lightbox.is_none()
    }

    pub(super) fn turn_spinner_icon(&self, color: u32) -> AnyElement {
        if let Some(spinner) = self.turn_spinner.as_ref().filter(|_| self.can_paint_over_main_view()) {
            return spinner.slot(color).into_any_element();
        }
        icon(Icon::LoaderCircle, SIZE, color).into_any_element()
    }
}

fn animated_icon(color: u32) -> AnimationElement<Svg> {
    icon(Icon::LoaderCircle, SIZE, color).with_animation(
        "turn-progress-spin",
        Animation::new(Duration::from_secs(3)).repeat(),
        |svg, delta| {
            #[cfg(test)]
            ANIMATION_PHASE.set(Some(delta));
            svg.with_transformation(Transformation::rotate(percentage(delta)))
        },
    )
}

pub(super) struct TurnSpinnerWindow {
    pub(super) root: Entity<RootView>,
    spinner: TurnSpinner,
    durations: LiveDurations,
}

impl TurnSpinnerWindow {
    pub(super) fn new(root: Entity<RootView>, cx: &mut App) -> Self {
        let spinner = TurnSpinner::default();
        let durations = LiveDurations::new(cx);
        root.update(cx, |root, _| {
            root.turn_spinner = Some(spinner.clone());
            root.live_durations = Some(durations.clone());
        });
        Self { root, spinner, durations }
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
                let mut icon = if animate {
                    animated_icon(color).into_any_element()
                } else {
                    icon(Icon::LoaderCircle, SIZE, color).into_any_element()
                };
                window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                    icon.prepaint_as_root(bounds.origin, bounds.size.into(), window, cx);
                });
                Some((icon, clip))
            },
            move |_, icon, window, cx| {
                if let Some((mut icon, clip)) = icon {
                    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
                        icon.paint(window, cx);
                    });
                }
                durations.paint(window, cx, active, show_sidebar && shimmer_allowed && animate, move |cx| {
                    let _ = handle.update(cx, |_, cx| cx.notify());
                });
                paint_shimmers(&shimmers, window, cx, shimmer_allowed && animate);
                paint_shimmers(&sidebar_shimmers, window, cx, show_sidebar && shimmer_allowed && animate);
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
fn spinner_uses_gpui_animation_element() {
    let spinner: AnimationElement<Svg> = animated_icon(0);
    assert_eq!(
        gpui::Element::id(&spinner),
        Some("turn-progress-spin".into())
    );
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
        let events: Vec<_> = include_str!("../../core/tests/fixtures/agy/progress.jsonl")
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
    let mut costs = [Duration::ZERO; 60];
    for cost in &mut costs {
        // TestWindow draws on notification. Deliver the same notification as
        // GPUI's animation frame callback once for each simulated frame.
        clock.advance_clock(Duration::from_secs_f64(1. / 60.));
        let started = Instant::now();
        let spans = measure_frame(|| layer.update(cx, |_, cx| cx.notify()));
        *cost = started.elapsed();
        assert!(!spans.iter().any(|(name, _)| matches!(
            *name, "render.transcript" | "render.sidebar" | "render.right_panel"
        )));
        let phase = ANIMATION_PHASE.take().expect("spinner advanced");
        assert_ne!(phase, previous);
        previous = phase;
    }
    costs.sort();
    eprintln!(
        "spinner: 60 frames, draw p50={:?} p95={:?} max={:?}",
        costs[30], costs[56], costs[59],
    );

    for open in [true, false] {
        root.update(cx, |root, cx| {
            root.palette.open = open;
            cx.notify();
        });
        assert_eq!(ANIMATION_PHASE.take().is_none(), open);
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
}
