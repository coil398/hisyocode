use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use gpui::{
    canvas, div, percentage, prelude::*, px, rgb, size, Animation, AnimationElement, AnimationExt,
    AnyElement, AnyView, App, Bounds, ContentMask, Context, Entity, Pixels, ShapedLine, Svg,
    Transformation, Window,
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
struct ShimmerPlacement {
    bounds: Bounds<Pixels>,
    clip: Bounds<Pixels>,
    bands: [(ShapedLine, Pixels); 3],
    line_height: Pixels,
}

type ShimmerSlots = Rc<RefCell<HashMap<String, Rc<RefCell<Option<ShimmerPlacement>>>>>>;

#[derive(Clone)]
pub(super) struct TurnSpinner {
    placement: Rc<Cell<Option<Placement>>>,
    shimmers: ShimmerSlots,
    sidebar_shimmers: ShimmerSlots,
    sidebar_pulses: Rc<RefCell<Vec<Placement>>>,
}

impl Default for TurnSpinner {
    fn default() -> Self {
        Self {
            placement: Rc::new(Cell::new(None)),
            shimmers: Rc::default(),
            sidebar_shimmers: Rc::default(),
            sidebar_pulses: Rc::default(),
        }
    }
}

impl TurnSpinner {
    pub(super) fn clear(&self) {
        self.placement.set(None);
        self.shimmers.borrow_mut().clear();
    }

    pub(super) fn clear_sidebar_pulses(&self) {
        self.sidebar_pulses.borrow_mut().clear();
        self.sidebar_shimmers.borrow_mut().clear();
    }

    pub(super) fn pulse_dot(&self, color: u32) -> impl IntoElement {
        let pulses = self.sidebar_pulses.clone();
        canvas(move |bounds, window, _| {
            let clip = window.content_mask().bounds.intersect(&bounds);
            if !clip.is_empty() {
                pulses.borrow_mut().push(Placement { bounds, clip, color });
            }
        }, |_, (), _, _| {}).size(crate::theme::SP_1_5).flex_shrink_0()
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
                move |bounds, (), window, _| {
                    let clip = window.content_mask().bounds.intersect(&bounds);
                    if clip.is_empty() {
                        *placement.borrow_mut() = None;
                        return;
                    }
                    let style = window.text_style();
                    let font_size = style.font_size.to_pixels(window.rem_size());
                    let shape = |color| {
                        let mut style = style.clone();
                        style.color = rgb(color).into();
                        let run = style.to_run(text.len());
                        window.text_system().shape_line(text.clone(), font_size, &[run], None)
                    };
                    *placement.borrow_mut() = Some(ShimmerPlacement {
                        bounds,
                        clip,
                        bands: [
                            (shape(mix_color(base, highlight, 0.28)), px(42.)),
                            (shape(mix_color(base, highlight, 0.62)), px(24.)),
                            (shape(highlight), px(10.)),
                        ],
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

fn paint_shimmers(slots: &ShimmerSlots, window: &mut Window, cx: &mut App, allowed: bool) {
    if !allowed || !window.is_window_active() {
        return;
    }
    let slots = slots.borrow();
    if slots.is_empty() {
        return;
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
    let period = crate::theme::MOTION_SHIMMER;
    let phase = (now.as_millis() % period.as_millis()) as f32 / period.as_millis() as f32;
    let visible = window.content_mask().bounds;
    let mut animated = false;
    for placement in slots.values().filter_map(|slot| slot.borrow().as_ref().map(|row| {
        (row.bounds, row.clip, row.bands.clone(), row.line_height)
    })) {
        let (bounds, clip, bands, line_height) = placement;
        let Some(clip) = visible_shimmer_clip(bounds, clip, visible) else { continue };
        animated = true;
        for (line, band) in bands {
            let left = bounds.left() - band + (bounds.size.width + band * 2.) * phase;
            let stripe = Bounds::new(gpui::point(left, bounds.top()), size(band, bounds.size.height));
            let stripe = clip.intersect(&stripe);
            if stripe.is_empty() { continue; }
            window.with_content_mask(Some(ContentMask { bounds: stripe }), |window| {
                let _ = line.paint(bounds.origin, line_height, window, cx);
            });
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
        let pulses = self.spinner.sidebar_pulses.clone();
        let sidebar_shimmers = self.spinner.sidebar_shimmers.clone();
        let show_pulses = !self.root.read(cx).settings.open && !self.root.read(cx).sidebar.collapsed;
        let durations = self.durations.clone();
        let handle = cx.weak_entity();
        let animate = (!self.root.read(cx).desktop_services || window.is_window_active())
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
                durations.paint(window, cx, animate, move |cx| {
                    let _ = handle.update(cx, |_, cx| cx.notify());
                });
                paint_shimmers(&shimmers, window, cx, shimmer_allowed && animate);
                paint_shimmers(&sidebar_shimmers, window, cx, show_pulses && shimmer_allowed && animate);
                let pulses = pulses.borrow();
                if show_pulses && !pulses.is_empty() {
                    let opacity = if animate && shimmer_allowed {
                        let period = crate::theme::MOTION_PULSE;
                        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
                        let phase = (now.as_millis() % period.as_millis()) as f32 / period.as_millis() as f32;
                        window.request_animation_frame();
                        0.75 + 0.25 * (phase * std::f32::consts::TAU).cos()
                    } else { 1. };
                    for &Placement { bounds, clip, color } in pulses.iter() {
                        window.with_content_mask(Some(ContentMask { bounds: clip }), |window| window.paint_quad(
                            gpui::quad(bounds, crate::theme::R_FULL, gpui::Hsla::from(rgb(color)).opacity(opacity), gpui::Edges::default(),
                                gpui::transparent_black(), gpui::BorderStyle::default())
                        ));
                    }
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
