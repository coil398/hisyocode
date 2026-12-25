use super::*;
use gpui::{Modifiers, Render, ScrollDelta, VisualTestContext};

fn bounds_of(cx: &mut VisualTestContext, selector: String) -> Bounds<Pixels> {
    let name: &'static str = Box::leak(selector.into_boxed_str());
    cx.debug_bounds(name).unwrap_or_else(|| panic!("missing {name}"))
}

pub(crate) fn draw(cx: &mut VisualTestContext) {
    cx.update(crate::ui_diagnostics::draw_for_bounds);
}

pub(crate) fn wheel(cx: &mut VisualTestContext, position: gpui::Point<Pixels>, x: f32, y: f32) {
    cx.simulate_event(ScrollWheelEvent {
        position,
        delta: ScrollDelta::Pixels(point(px(x), px(y))),
        ..Default::default()
    });
    draw(cx);
}

/// `bar` の中に、溝とつまみが目に見える形で描かれている。角丸が高さの半分を超えた四角は画面に出ない。
pub(crate) fn assert_bar_is_visible(cx: &mut VisualTestContext, bar: Bounds<Pixels>) {
    let quads: Vec<_> = cx.update(|window, _| window.painted_quads()).into_iter()
        .filter(|(quad, _)| quad.size.height == theme::SP_2 && bar.contains(&quad.center())
            && quad.left() >= bar.left() - px(1.) && quad.right() <= bar.right() + px(1.))
        .collect();
    assert_eq!(quads.len(), 2, "track and thumb: {quads:?} {bar:?}");
    for (quad, radii) in quads {
        assert!(radii.max() <= quad.size.height / 2., "{quad:?} {radii:?}");
    }
}

/// つまみを左端から右端、また左端へ動かす。`content` が枠の右端とそろい、元に戻ることを確かめる。
fn drag_to_both_ends(cx: &mut VisualTestContext, bar: String, content: impl Fn(&mut VisualTestContext) -> Bounds<Pixels>) {
    let bar = bounds_of(cx, bar);
    assert!(bar.size.height >= theme::SP_4 && bar.size.width > theme::SP_8, "{bar:?}");
    assert_bar_is_visible(cx, bar);
    let at = |x| point(x, bar.center().y);
    let right = at(bar.right() + px(40.));
    // Start clear of the panel edges, which have their own resize handles.
    for (from, to) in [(at(bar.left() + px(12.)), right), (at(bar.right() - px(12.)), at(bar.left() - px(40.)))] {
        cx.simulate_mouse_move(from, None, Modifiers::default());
        cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
        cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
        draw(cx);
        draw(cx);
        let content = content(cx);
        if to == right {
            assert!((content.right() - bar.right()).abs() <= px(1.5), "right end: {content:?} {bar:?}");
        } else {
            assert!((content.left() - bar.left()).abs() <= px(1.5), "left end: {content:?} {bar:?}");
        }
    }
}

/// `HorizontalScroll` の `column` 列目が、横ホイールとバーのドラッグの両方で動き、描き直しても戻らない。
pub(crate) fn assert_scrolls_sideways(cx: &mut VisualTestContext, id: &str, column: usize) {
    draw(cx);
    let content = |cx: &mut VisualTestContext| bounds_of(cx, format!("{id}-content-{column}"));
    let bar = bounds_of(cx, format!("{id}-scrollbar-{column}"));
    let start = content(cx);
    assert!(start.right() > bar.right() + px(80.), "{start:?} {bar:?}");
    wheel(cx, point(bar.center().x, bar.top() - px(3.)), -40., 0.);
    assert_eq!(content(cx).left(), start.left() - px(40.), "{id}: wheel");
    draw(cx);
    assert_eq!(content(cx).left(), start.left() - px(40.), "{id}: redraw");
    drag_to_both_ends(cx, format!("{id}-scrollbar-{column}"), content);
}

/// 自分でスクロールする枠の下に置いたバーのドラッグで、中身が両端まで動く。`first` は左端、`last` は右端の部品。
pub(crate) fn assert_bar_row_drags(cx: &mut VisualTestContext, id: &str, first: &'static str, last: &'static str) {
    draw(cx);
    drag_to_both_ends(cx, format!("{id}-scrollbar"), |cx| {
        cx.debug_bounds(first).unwrap().union(&cx.debug_bounds(last).unwrap())
    });
}

struct Page {
    columns: usize,
    width: Pixels,
    rows: usize,
    scroll: ScrollHandle,
    renders: usize,
}

impl Render for Page {
    fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
        self.renders += 1;
        let theme = Theme::current();
        let block = |width| div().h(px(20.) * self.rows).w(width).into_any_element();
        div().id("page").size_full().overflow_y_scroll().track_scroll(&self.scroll).child(
            div().h(px(2000.)).child(div().debug_selector(|| "block".into()).child(
                HorizontalScroll::new("wide", theme)
                    .cells((0..self.columns).map(|column| block(self.width * (column + 1) as f32)))
                    .pinned(div().debug_selector(|| "pinned".into()).h(px(10.)).child("コメント".repeat(80)))
                    .cells((0..self.columns).map(|_| block(px(10.)))),
            )),
        )
    }
}

fn page(cx: &mut gpui::TestAppContext, columns: usize, width: f32, rows: usize)
    -> (gpui::Entity<Page>, &mut VisualTestContext)
{
    let (view, cx) = cx.add_window_view(|_, _| Page {
        columns, width: px(width), rows, scroll: ScrollHandle::new(), renders: 0,
    });
    cx.simulate_resize(size(px(400.), px(300.)));
    draw(cx);
    (view, cx)
}

#[gpui::test]
fn a_wide_block_scrolls_sideways_without_taking_the_vertical_wheel(cx: &mut gpui::TestAppContext) {
    let (view, cx) = page(cx, 1, 900., 5);
    let vertical = |cx: &mut VisualTestContext| view.read_with(cx, |page, _| page.scroll.offset().y);
    assert_scrolls_sideways(cx, "wide", 0);
    assert_eq!(vertical(cx), px(0.), "a sideways wheel leaves the page alone");
    assert_eq!(cx.debug_bounds("pinned").unwrap().size.width, px(400.), "notes keep the visible width");

    wheel(cx, point(px(200.), px(30.)), -60., 0.);
    let moved = bounds_of(cx, "wide-content-0".into()).left();
    wheel(cx, point(px(200.), px(30.)), 0., -70.);
    assert_eq!((vertical(cx), bounds_of(cx, "wide-content-0".into()).left()), (px(-70.), moved));
}

#[gpui::test]
fn columns_scroll_separately(cx: &mut gpui::TestAppContext) {
    let (view, cx) = page(cx, 2, 500., 5);
    let other = bounds_of(cx, "wide-content-1".into());
    assert_scrolls_sideways(cx, "wide", 0);
    assert_eq!(bounds_of(cx, "wide-content-1".into()), other);
    assert_scrolls_sideways(cx, "wide", 1);

    for columns in [0, 1] {
        view.update(cx, |page, cx| { page.columns = columns; cx.notify(); });
        draw(cx);
    }
    assert_scrolls_sideways(cx, "wide", 0);
}

#[gpui::test]
fn the_bar_takes_room_only_when_the_block_overflows(cx: &mut gpui::TestAppContext) {
    let (view, cx) = page(cx, 1, 390., 5);
    assert!(cx.debug_bounds("wide-scrollbar-0").is_none());
    assert_eq!(cx.debug_bounds("block").unwrap().size.height, px(210.));

    // The first frame already has the final height, so nothing below shifts afterwards.
    let before = view.read_with(cx, |page, _| page.renders);
    view.update(cx, |page, cx| { page.width = px(900.); cx.notify(); });
    assert_eq!(view.read_with(cx, |page, _| page.renders), before + 1);
    assert_eq!(cx.debug_bounds("block").unwrap().size.height, px(210.) + SCROLLBAR_H);
    assert!(cx.debug_bounds("wide-scrollbar-0").is_some());
}

#[gpui::test]
fn the_bar_stays_in_view_when_the_block_is_taller_than_the_page(cx: &mut gpui::TestAppContext) {
    let (_, cx) = page(cx, 1, 900., 40);
    assert_eq!(bounds_of(cx, "wide-scrollbar-0".into()).bottom(), px(300.));
    assert_scrolls_sideways(cx, "wide", 0);
    wheel(cx, point(px(200.), px(30.)), 0., -1500.);
    let block = cx.debug_bounds("block").unwrap();
    assert!(block.bottom() < px(300.));
    assert_eq!(bounds_of(cx, "wide-scrollbar-0".into()).bottom(), block.bottom());
}

#[test]
fn the_thumb_stands_out_from_the_track_and_surfaces() {
    fn luminance(color: u32) -> f64 {
        let channel = |shift: u32| {
            let srgb = f64::from((color >> shift) & 0xff) / 255.0;
            if srgb <= 0.04045 { srgb / 12.92 } else { ((srgb + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    }
    for preset in theme::ThemePreset::ALL {
        for light in [false, true] {
            let theme = preset.theme(light);
            let thumb = luminance(theme.fg[2]);
            for behind in [theme.line, theme.log, theme.card, theme.bg[1]] {
                let behind = luminance(behind);
                let ratio = (thumb.max(behind) + 0.05) / (thumb.min(behind) + 0.05);
                assert!(ratio >= 3.0, "{preset:?} light={light} ratio={ratio:.2}");
            }
        }
    }
}
