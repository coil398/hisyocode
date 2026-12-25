use std::{cell::RefCell, rc::Rc, time::Duration};

use gpui::{
    canvas, div, prelude::*, App, BackgroundExecutor, Bounds, ContentMask, Div, EntityId, Pixels, ShapedLine,
    Task, TextStyle, Window,
};
use hisyocode_core::{session::Timestamp, session::tool_view::elapsed_text};
use super::turn_spinner::{paint_shimmer_bands, shape_shimmer_bands};

#[derive(Clone, Copy)]
pub(crate) enum Format {
    Clock,
    Japanese,
    Minutes,
}

impl Format {
    fn text(self, seconds: u64) -> String {
        match self {
            Self::Clock => elapsed_text(0, seconds * 1000),
            Self::Japanese if seconds < 60 => format!("{seconds}秒"),
            Self::Japanese if seconds < 3600 => format!("{}分{}秒", seconds / 60, seconds % 60),
            Self::Japanese => format!(
                "{}時間{}分{}秒",
                seconds / 3600,
                seconds / 60 % 60,
                seconds % 60,
            ),
            Self::Minutes => format!("{}分{:02}秒", seconds / 60, seconds % 60),
        }
    }

    fn sizing_text(self, seconds: u64) -> String {
        match self {
            Self::Clock => self.text(seconds.max(3600)),
            Self::Japanese => format!("{}時間00分00秒", (seconds / 3600).max(1)),
            Self::Minutes => self.text(seconds.max(6000)),
        }
    }
}

pub(crate) fn label(durations: Option<&LiveDurations>, start: Timestamp, format: Format) -> Div {
    label_with_highlight(durations, start, format, None)
}

pub(in crate::root) fn label_with_highlight(
    durations: Option<&LiveDurations>, start: Timestamp, format: Format, highlight: Option<(u32, u32)>,
) -> Div {
    let now = durations.map_or_else(hisyocode_core::sys::now_ms, LiveDurations::now_ms);
    let seconds = now.saturating_sub(start) / 1000;
    let slot = div()
        .relative()
        .flex_shrink_0()
        .whitespace_nowrap()
        .font_family(crate::theme::font_mono())
        .child(div().invisible().child(format.sizing_text(seconds)));
    let Some(durations) = durations.cloned() else {
        return slot.child(div().absolute().inset_0().when(highlight.is_some(), |label| label.text_right())
            .child(format.text(seconds)));
    };
    slot.child(
        canvas(
            |_, _, _| (),
            move |bounds, (), window, _| {
                let mask = window.content_mask().bounds;
                if bounds.intersects(&mask) {
                    let style = window.text_style();
                    let font_size = style.font_size.to_pixels(window.rem_size());
                    durations.state.borrow_mut().labels.push(Label {
                        view: window.current_view(),
                        start,
                        format,
                        bounds,
                        mask: ContentMask {
                            bounds: mask.intersect(&bounds),
                        },
                        style,
                        font_size,
                        line_height: window.line_height(),
                        highlight,
                        bands: None,
                        line: None,
                    });
                }
            },
        )
        .absolute()
        .inset_0(),
    )
}

struct Label {
    view: EntityId,
    start: Timestamp,
    format: Format,
    bounds: Bounds<Pixels>,
    mask: ContentMask<Pixels>,
    style: TextStyle,
    font_size: Pixels,
    line_height: Pixels,
    highlight: Option<(u32, u32)>,
    bands: Option<[(ShapedLine, Pixels); 3]>,
    line: Option<(u64, ShapedLine)>,
}

struct State {
    labels: Vec<Label>,
    timer: Option<(Timestamp, Task<()>)>,
}

#[derive(Clone)]
pub(crate) struct LiveDurations {
    state: Rc<RefCell<State>>,
    clock: BackgroundExecutor,
    #[cfg(test)]
    epoch: (std::time::Instant, Duration),
}

impl LiveDurations {
    pub(in crate::root) fn new(cx: &App) -> Self {
        Self {
            clock: cx.background_executor().clone(),
            #[cfg(test)]
            epoch: (
                cx.background_executor().now(),
                Duration::from_millis(hisyocode_core::sys::now_ms()),
            ),
            state: Rc::new(RefCell::new(State {
                labels: Vec::new(),
                timer: None,
            })),
        }
    }

    pub(in crate::root) fn retain(&self, keep: impl Fn(EntityId) -> bool) {
        self.state.borrow_mut().labels.retain(|label| keep(label.view));
    }

    #[cfg(not(test))]
    pub(in crate::root) fn now(&self) -> Duration {
        std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(in crate::root) fn now(&self) -> Duration {
        let (instant, elapsed) = self.epoch;
        elapsed + self.clock.now().duration_since(instant)
    }

    fn now_ms(&self) -> Timestamp {
        self.now().as_millis() as Timestamp
    }

    // Tick the window overlay while the cached transcript and panels reuse their paint.
    // Returns whether a highlighted label is moving and needs the next animation frame.
    pub(in crate::root) fn paint(
        &self,
        window: &mut Window,
        cx: &mut App,
        active: bool,
        phase: Option<f32>,
        notify: impl FnOnce(&mut App) + 'static,
    ) -> bool {
        let now_ms = self.now_ms();
        let mut state = self.state.borrow_mut();
        let mut next = None::<Timestamp>;
        let mut animating = false;
        for label in &mut state.labels {
            let seconds = now_ms.saturating_sub(label.start) / 1000;
            if label
                .line
                .as_ref()
                .is_none_or(|(shown, _)| *shown != seconds)
            {
                label.line = Some((seconds, shape(label, seconds, window)));
                label.bands = None;
            }
            let (_, line) = label.line.as_ref().unwrap();
            let mut bounds = label.bounds;
            if label.highlight.is_some() {
                let width = line.width.min(bounds.size.width);
                bounds.origin.x = bounds.right() - width;
                bounds.size.width = width;
            }
            window.with_content_mask(Some(label.mask.clone()), |window| {
                let _ = line.paint(bounds.origin, label.line_height, window, cx);
            });
            if let (Some(phase), Some(colors)) = (phase, label.highlight) {
                let bands = label.bands.get_or_insert_with(|| {
                    shape_shimmer_bands(&line.text, &label.style, colors, bounds.size.width, window)
                });
                animating |= paint_shimmer_bands(bands, bounds, label.mask.bounds, label.line_height, phase, window, cx);
            }
            let boundary = label.start + (seconds + 1) * 1000;
            next = Some(next.map_or(boundary, |best| best.min(boundary)));
        }
        let Some(next) = next.filter(|_| active) else {
            state.timer = None;
            return animating;
        };
        if state
            .timer
            .as_ref()
            .is_none_or(|(scheduled, _)| *scheduled != next)
        {
            let tick = self
                .clock
                .timer(Duration::from_millis(next).saturating_sub(self.now()));
            let weak_state = Rc::downgrade(&self.state);
            state.timer = Some((
                next,
                cx.spawn(async move |cx| {
                    tick.await;
                    if let Some(state) = weak_state.upgrade() {
                        state.borrow_mut().timer = None;
                    }
                    let _ = cx.update(notify);
                }),
            ));
        }
        animating
    }
}

fn shape(label: &Label, seconds: u64, window: &mut Window) -> ShapedLine {
    let text = label.format.text(seconds);
    let run = label.style.to_run(text.len());
    window
        .text_system()
        .shape_line(text.into(), label.font_size, &[run], None)
}

#[cfg(test)]
#[gpui::test]
fn visible_elapsed_labels_tick_without_rendering_root(cx: &mut gpui::TestAppContext) {
    use crate::{
        root::{tests::session, RootView},
        ui_diagnostics::measure_frame,
    };
    use hisyocode_core::session::{TurnItem, TurnStatus};

    let clock = cx.executor();
    let mut app_root = None;
    let (_, cx) = cx.add_window_view(|_, cx| {
        let mut row = session("elapsed", "経過時間", TurnStatus::Running);
        row.turns[0].items.push(TurnItem::Reasoning {
            text: "考え中".into(),
        });
        let root = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        app_root = Some(root.clone());
        super::TurnSpinnerWindow::new(root, cx)
    });
    let root = app_root.unwrap();
    let durations = root.read_with(cx, |root, _| root.live_durations.clone().unwrap());
    // Start 250 ms into the elapsed second, so the first tick is due in 750 ms.
    let start = durations.now_ms() - (9 * 60 + 59) * 1000 - 250;
    root.update(cx, |root, cx| {
        root.list.selected_session_mut().unwrap().turns[0].started_at = Some(start);
        cx.notify();
    });
    let labels = || {
        durations
            .state
            .borrow()
            .labels
            .iter()
            .map(|label| (label.bounds, label.line.as_ref().unwrap().1.text.clone()))
            .collect::<Vec<_>>()
    };
    let initial = labels();
    assert_eq!(initial.len(), 3, "sidebar, work log, and turn progress");
    assert!(initial.iter().all(|(_, text)| text.as_ref() == "9:59"));

    for (ms, expected) in [
        (749, "9:59"),
        (1, "10:00"),
        (999, "10:00"),
        (1, "10:01"),
        (1000, "10:02"),
    ] {
        clock.advance_clock(Duration::from_millis(ms));
        let spans = measure_frame(|| cx.run_until_parked());
        let current = labels();
        assert_eq!(current.len(), initial.len());
        for (bounds, text) in current {
            assert!(initial.iter().any(|(original, _)| *original == bounds));
            assert_eq!(text.as_ref(), expected);
        }
        assert!(!spans.iter().any(|(name, _)| matches!(
            *name, "render.transcript" | "render.sidebar" | "render.right_panel"
        )));
    }

    root.update(cx, |root, cx| {
        root.settings.open = true;
        cx.notify();
    });
    assert!(labels().is_empty());
    assert!(durations.state.borrow().timer.is_none());
    clock.advance_clock(Duration::from_secs(5));
    cx.run_until_parked();

    root.update(cx, |root, cx| {
        root.settings.open = false;
        cx.notify();
    });
    assert_eq!(labels().len(), 3);
    assert!(labels().iter().all(|(_, text)| text.as_ref() == "10:07"));
    root.update(cx, |root, cx| {
        let turn = &mut root.list.selected_session_mut().unwrap().turns[0];
        turn.status = TurnStatus::Completed;
        turn.completed_at = Some(durations.now_ms());
        cx.notify();
    });
    assert!(labels().is_empty());
    assert!(durations.state.borrow().timer.is_none());
}
