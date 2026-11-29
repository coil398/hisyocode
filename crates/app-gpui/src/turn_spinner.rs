use std::{cell::Cell, rc::Rc, time::Duration};

use gpui::{
    canvas, div, percentage, prelude::*, px, Animation, AnimationElement, AnimationExt, AnyElement,
    AnyView, App, Bounds, ContentMask, Context, Entity, Pixels, Svg, Transformation, Window,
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
pub(super) struct TurnSpinner(Rc<Cell<Option<Placement>>>);

impl TurnSpinner {
    pub(super) fn clear(&self) {
        self.0.set(None);
    }

    fn slot(&self, color: u32) -> impl IntoElement {
        let placement = self.0.clone();
        canvas(
            move |bounds, window, _| {
                placement.set(Some(Placement {
                    bounds,
                    clip: window.content_mask().bounds,
                    color,
                }))
            },
            |_, (), _, _| {},
        )
        .size(SIZE)
        .flex_shrink_0()
    }
}

impl RootView {
    pub(super) fn can_paint_over_main_view(&self) -> bool {
        !self.palette.open
            && self.workspace_editor.is_none()
            && self.sidebar_context.is_none()
            && self.pending_confirm.is_none()
            && self.settings.mcp.pending.is_none()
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
    root: Entity<RootView>,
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
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // Keep the app adjacent to the animation layer so ticks reuse its layout and paint.
        let root = AnyView::from(self.root.clone()).cached(
            div().size_full().min_w(crate::theme::WIDE_W).style().clone(),
        );
        let placement = self.spinner.0.clone();
        let durations = self.durations.clone();
        let handle = cx.weak_entity();
        let layer = canvas(
            move |_, window, cx| {
                let Placement {
                    bounds,
                    clip,
                    color,
                } = placement.get()?;
                let mut icon = animated_icon(color).into_any_element();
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
                durations.paint(window, cx, move |cx| {
                    let _ = handle.update(cx, |_, cx| cx.notify());
                });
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
#[gpui::test]
fn spinner_frames_reuse_the_running_turn_layout(cx: &mut gpui::TestAppContext) {
    use crate::ui_diagnostics::ROOT_RENDER_COUNT;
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
    let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
    cx.simulate_resize(gpui::size(px(960.), px(720.)));
    draw(cx);
    draw(cx);
    assert!(cx.debug_bounds("turn-progress").is_some());

    ROOT_RENDER_COUNT.set(0);
    let mut previous = ANIMATION_PHASE.take().unwrap();
    let mut costs = [Duration::ZERO; 60];
    for cost in &mut costs {
        // TestWindow draws on notification. Deliver the same notification as
        // GPUI's animation frame callback once for each simulated frame.
        clock.advance_clock(Duration::from_secs_f64(1. / 60.));
        let started = Instant::now();
        layer.update(cx, |_, cx| cx.notify());
        *cost = started.elapsed();
        let phase = ANIMATION_PHASE.take().expect("spinner advanced");
        assert_ne!(phase, previous);
        previous = phase;
    }
    costs.sort();
    let renders = ROOT_RENDER_COUNT.get();
    eprintln!(
        "spinner: {renders} render.root spans per 60 frames, draw p50={:?} p95={:?} max={:?}",
        costs[30], costs[56], costs[59],
    );
    assert_eq!(renders, 0);

    for open in [true, false] {
        root.update(cx, |root, cx| {
            root.palette.open = open;
            cx.notify();
        });
        assert_eq!(ANIMATION_PHASE.take().is_none(), open);
    }

    ROOT_RENDER_COUNT.set(0);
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
    assert_eq!(ROOT_RENDER_COUNT.get(), 1);
    assert!(layer.read_with(cx, |layer, _| layer.spinner.0.get().is_none()));
    assert!(ANIMATION_PHASE.take().is_none());
}
