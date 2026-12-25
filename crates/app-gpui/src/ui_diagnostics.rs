use std::cell::RefCell;
use std::sync::{mpsc, Arc, Mutex, Weak};
use std::time::{Duration, Instant};

const STALL: Duration = Duration::from_millis(500);
const SLOW: Duration = Duration::from_millis(50);
const SAMPLE: Duration = Duration::from_millis(100);

thread_local! {
    static UI: RefCell<Weak<Monitor>> = const { RefCell::new(Weak::new()) };
}

#[cfg(test)]
thread_local! {
    static FRAME_SAMPLE: RefCell<Option<Vec<(&'static str, Duration)>>> = const { RefCell::new(None) };
}

#[cfg(test)]
pub(crate) fn measure_frame(draw: impl FnOnce()) -> Vec<(&'static str, Duration)> {
    FRAME_SAMPLE.with(|sample| *sample.borrow_mut() = Some(Vec::new()));
    draw();
    FRAME_SAMPLE.with(|sample| sample.take().unwrap())
}

#[cfg(test)]
pub(crate) fn draw_for_bounds(window: &mut gpui::Window, cx: &mut gpui::App) {
    // GPUI replays cached hit boxes and scene data, but writes debug selectors only during paint.
    // Drop the selectors of earlier frames too, so an element that is gone has no bounds.
    window.refresh();
    window.clear_debug_bounds();
    window.draw(cx).clear();
}

pub(crate) struct Monitor {
    state: Mutex<Heartbeat>,
    log: mpsc::SyncSender<Record>,
}

struct Heartbeat {
    last: Instant,
    span: &'static str,
    watch: Watch,
}

struct Record {
    kind: &'static str,
    span: &'static str,
    elapsed: Duration,
}

impl Record {
    fn write(self) {
        hisyocode_core::dlog::kv(
            self.kind,
            &[
                ("span", self.span),
                ("ms", &self.elapsed.as_millis().to_string()),
                ("pid", &std::process::id().to_string()),
            ],
        );
    }
}

#[derive(Default)]
struct Watch {
    stalled: Option<&'static str>,
}

impl Watch {
    fn sample(&mut self, elapsed: Duration, span: &'static str) -> Option<Record> {
        if self.stalled.is_none() && elapsed > STALL {
            self.stalled = Some(span);
            return Some(Record {
                kind: "ui.stall",
                span,
                elapsed,
            });
        }
        None
    }

    fn recover(&mut self, elapsed: Duration, span: &'static str) -> [Option<Record>; 2] {
        // A heartbeat can arrive between the 500 ms threshold and the next watchdog sample.
        let start = self.sample(elapsed, span);
        let end = self.stalled.take().map(|span| Record {
            kind: "ui.stall.end",
            span,
            elapsed,
        });
        [start, end]
    }
}

impl Monitor {
    pub(crate) fn start() -> Arc<Self> {
        let (log, incoming) = mpsc::sync_channel::<Record>(128);
        let monitor = Arc::new(Self {
            state: Mutex::new(Heartbeat {
                last: Instant::now(),
                span: "event_loop",
                watch: Watch::default(),
            }),
            log,
        });
        UI.with(|ui| *ui.borrow_mut() = Arc::downgrade(&monitor));
        let weak = Arc::downgrade(&monitor);
        std::thread::spawn(move || loop {
            match incoming.recv_timeout(SAMPLE) {
                Ok(record) => record.write(),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            let Some(monitor) = weak.upgrade() else { break };
            let record = {
                let mut heartbeat = monitor.state.lock().unwrap();
                let elapsed = heartbeat.last.elapsed();
                let span = heartbeat.span;
                heartbeat.watch.sample(elapsed, span)
            };
            if let Some(record) = record {
                record.write();
            }
        });
        monitor
    }
}

pub(crate) fn beat() {
    UI.with(|ui| {
        if let Some(monitor) = ui.borrow().upgrade() {
            let records = {
                let mut heartbeat = monitor.state.lock().unwrap();
                let now = Instant::now();
                let elapsed = now - heartbeat.last;
                heartbeat.last = now;
                let span = heartbeat.span;
                heartbeat.watch.recover(elapsed, span)
            };
            for record in records.into_iter().flatten() {
                let _ = monitor.log.try_send(record);
            }
        }
    });
}

pub(crate) struct Span(
    Option<ActiveSpan>,
    #[cfg(test)] Option<(&'static str, Instant)>,
);

struct ActiveSpan {
    monitor: Arc<Monitor>,
    name: &'static str,
    previous: &'static str,
    start: Instant,
}

pub(crate) fn span(name: &'static str) -> Span {
    let active = UI.with(|ui| {
        let monitor = ui.borrow().upgrade()?;
        let previous = std::mem::replace(&mut monitor.state.lock().unwrap().span, name);
        Some(ActiveSpan {
            monitor,
            name,
            previous,
            start: Instant::now(),
        })
    });
    Span(
        active,
        #[cfg(test)]
        FRAME_SAMPLE.with(|sample| sample.borrow().is_some().then(|| (name, Instant::now()))),
    )
}

fn span_record(span: &'static str, elapsed: Duration) -> Option<Record> {
    (elapsed > SLOW).then_some(Record {
        kind: "ui.span",
        span,
        elapsed,
    })
}

impl Drop for Span {
    fn drop(&mut self) {
        #[cfg(test)]
        if let Some((name, start)) = self.1 {
            FRAME_SAMPLE.with(|sample| {
                if let Some(records) = sample.borrow_mut().as_mut() {
                    records.push((name, start.elapsed()));
                }
            });
        }
        if let Some(active) = &self.0 {
            active.monitor.state.lock().unwrap().span = active.previous;
            if let Some(record) = span_record(active.name, active.start.elapsed()) {
                let _ = active.monitor.log.try_send(record);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn watchdog_reports_once_and_measures_recovery_at_the_heartbeat() {
        let last = Instant::now();
        let since = |ms| (last + Duration::from_millis(ms)) - last;
        let mut watch = Watch::default();
        assert!(watch.sample(since(500), "approval.answer").is_none());
        let stall = watch.sample(since(520), "approval.answer").unwrap();
        assert_eq!(
            (stall.kind, stall.span, stall.elapsed.as_millis()),
            ("ui.stall", "approval.answer", 520)
        );
        assert!(watch.sample(since(600), "approval.answer").is_none());
        let [start, end] = watch.recover(since(650), "event_loop");
        assert!(start.is_none());
        let end = end.unwrap();
        assert_eq!(
            (end.kind, end.span, end.elapsed.as_millis()),
            ("ui.stall.end", "approval.answer", 650)
        );
    }

    #[test]
    fn recovery_detects_stalls_between_samples() {
        let mut watch = Watch::default();
        let [start, end] = watch.recover(Duration::from_millis(507), "event_loop");
        assert_eq!(start.unwrap().kind, "ui.stall");
        assert_eq!(end.unwrap().elapsed.as_millis(), 507);
        assert!(watch
            .recover(Duration::from_millis(40), "event_loop")
            .into_iter()
            .all(|record| record.is_none()));
    }

    #[test]
    fn span_records_only_operations_over_the_threshold() {
        assert!(span_record("render.transcript", SLOW).is_none());
        let record = span_record("render.transcript", SLOW + Duration::from_millis(1)).unwrap();
        assert_eq!(
            (record.kind, record.span, record.elapsed.as_millis()),
            ("ui.span", "render.transcript", 51)
        );
    }
}

pub(crate) struct TimedElement<E>(pub E);

impl<E: gpui::Element> gpui::IntoElement for TimedElement<E> {
    type Element = Self;

    fn into_element(self) -> Self {
        self
    }
}

impl<E: gpui::Element> gpui::Element for TimedElement<E> {
    type RequestLayoutState = E::RequestLayoutState;
    type PrepaintState = E::PrepaintState;

    fn id(&self) -> Option<gpui::ElementId> {
        self.0.id()
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        self.0.source_location()
    }

    fn request_layout(
        &mut self,
        id: Option<&gpui::GlobalElementId>,
        inspector: Option<&gpui::InspectorElementId>,
        window: &mut gpui::Window,
        cx: &mut gpui::App,
    ) -> (gpui::LayoutId, Self::RequestLayoutState) {
        let _span = span("frame.layout");
        self.0.request_layout(id, inspector, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&gpui::GlobalElementId>,
        inspector: Option<&gpui::InspectorElementId>,
        bounds: gpui::Bounds<gpui::Pixels>,
        layout: &mut Self::RequestLayoutState,
        window: &mut gpui::Window,
        cx: &mut gpui::App,
    ) -> Self::PrepaintState {
        let _span = span("frame.prepaint");
        self.0.prepaint(id, inspector, bounds, layout, window, cx)
    }

    fn paint(
        &mut self,
        id: Option<&gpui::GlobalElementId>,
        inspector: Option<&gpui::InspectorElementId>,
        bounds: gpui::Bounds<gpui::Pixels>,
        layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut gpui::Window,
        cx: &mut gpui::App,
    ) {
        let _span = span("frame.paint");
        self.0
            .paint(id, inspector, bounds, layout, prepaint, window, cx);
    }
}
