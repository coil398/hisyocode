use super::*;
use gpui::{ClickEvent, Context, Render};
use hisyocode_core::ui_prefs::ReducedMotion;

struct Controls {
    selected: usize,
    open: bool,
    offscreen: bool,
    renders: Rc<Cell<usize>>,
}

impl Render for Controls {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.set_paint_motion_enabled(!theme::reduce_motion(cx));
        self.renders.set(self.renders.get() + 1);
        let theme = Theme::current();
        let strip = tabs("test-tabs", theme);
        div().size_full().child(strip.row(["短い", "長いラベル", "無効"].into_iter().enumerate().map(|(index, label)| {
            strip.item(("test-tab", index), label, self.selected == index, index != 2)
                .debug_selector(move || format!("test-tab-{index}"))
                .when(index != 2, |item| {
                    item.on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                        view.selected = index;
                        cx.notify();
                    }))
                })
        })))
            .when(self.open, |root| {
                root.child(div().absolute().left_4().top(if self.offscreen { px(900.) } else { px(100.) })
                    .child(surface_motion("test-surface", popover_surface(theme).w(px(180.)).h(px(80.)),
                        theme::MOTION_POP, theme::MOTION_SHIFT)))
            })
    }
}

#[gpui::test]
fn transitions_present_without_rendering_the_view_and_stop_at_rest(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| cx.set_global(theme::MotionPreference { system: false, setting: ReducedMotion::System }));
    let clock = cx.executor();
    let renders = Rc::new(Cell::new(0));
    let (view, cx) = cx.add_window_view(|_, _| Controls {
        selected: 0, open: false, offscreen: false, renders: renders.clone(),
    });
    cx.simulate_resize(gpui::size(px(450.), px(300.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);

    let click = |cx: &mut gpui::VisualTestContext, index| {
        let bounds = cx.debug_bounds(["test-tab-0", "test-tab-1", "test-tab-2"][index]).unwrap();
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    };
    let motion = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.sample_paint_motion(cx));
    assert!(!motion(cx));
    click(cx, 2);
    assert_eq!(view.read_with(cx, |view, _| view.selected), 0);
    click(cx, 1);
    assert_eq!(view.read_with(cx, |view, _| view.selected), 1);
    assert!(motion(cx), "selection is moving");
    let after_click = renders.get();
    clock.advance_clock(theme::MOTION_BASE / 2);
    assert!(motion(cx));
    assert_eq!(renders.get(), after_click);
    clock.advance_clock(theme::MOTION_BASE);
    assert!(!motion(cx), "the selection mark stops presenting frames");
    assert_eq!(renders.get(), after_click);

    view.update(cx, |view, cx| { view.open = true; cx.notify(); });
    assert!(motion(cx), "surface enters");
    clock.advance_clock(theme::MOTION_POP);
    assert!(!motion(cx));
    view.update(cx, |view, cx| { view.open = false; cx.notify(); });
    let after_dismiss = renders.get();
    assert!(motion(cx), "the dismissed surface retains paint only");
    clock.advance_clock(theme::MOTION_FAST);
    assert!(!motion(cx));
    assert_eq!(renders.get(), after_dismiss);

    view.update(cx, |view, cx| { view.offscreen = true; view.open = true; cx.notify(); });
    assert!(!motion(cx), "an offscreen surface has no presentation frames");
}

struct Appearing {
    started: std::time::Instant,
    initialized: Rc<Cell<usize>>,
}

impl Render for Appearing {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let initialized = self.initialized.clone();
        let child = div().id("child").child(gpui::canvas(move |_, window, cx| {
            window.use_keyed_state("state", cx, |_, _| initialized.set(initialized.get() + 1));
        }, |_, _, _, _| {}).size_full());
        let elapsed = cx.background_executor().now().saturating_duration_since(self.started);
        if elapsed < theme::MOTION_BASE {
            timed_appearance(child, self.started, theme::MOTION_BASE, px(0.)).into_any_element()
        } else {
            child.into_any_element()
        }
    }
}

#[gpui::test]
fn finished_appearance_keeps_the_state_of_its_child(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| cx.set_global(theme::MotionPreference { system: false, setting: ReducedMotion::System }));
    let clock = cx.executor();
    let initialized = Rc::new(Cell::new(0));
    let (view, cx) = cx.add_window_view(|_, cx| Appearing {
        started: cx.background_executor().now(), initialized: initialized.clone(),
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(initialized.get(), 1);
    clock.advance_clock(theme::MOTION_BASE);
    view.update(cx, |_, cx| cx.notify());
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert_eq!(initialized.get(), 1, "removing the fade rebuilt its child");
}

#[gpui::test]
fn reduced_motion_applies_the_final_state_immediately(cx: &mut gpui::TestAppContext) {
    cx.update(|cx| cx.set_global(theme::MotionPreference { system: false, setting: ReducedMotion::On }));
    let (view, cx) = cx.add_window_view(|_, _| Controls {
        selected: 0, open: false, offscreen: false, renders: Rc::default(),
    });
    cx.simulate_resize(gpui::size(px(450.), px(300.)));
    view.update(cx, |view, cx| {
        view.selected = 1;
        view.open = true;
        assert!(theme::reduce_motion(cx));
        cx.notify();
    });
    assert!(!cx.update(|window, cx| window.sample_paint_motion(cx)));
    cx.update(|_, cx| cx.set_global(theme::MotionPreference { system: true, setting: ReducedMotion::Off }));
    view.update(cx, |_, cx| assert!(!theme::reduce_motion(cx)));
    cx.update(|_, cx| cx.set_global(theme::MotionPreference { system: true, setting: ReducedMotion::System }));
    view.update(cx, |_, cx| assert!(theme::reduce_motion(cx)));
}
