use super::*;
use gpui::{canvas, FontWeight, Hsla, Size};
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub(crate) struct LabelMetrics {
    pub bounds: Bounds<Pixels>,
    pub text_size: Size<Pixels>,
    pub weight: FontWeight,
    pub color: Hsla,
}

pub(crate) struct Labels(pub HashMap<SharedString, Option<LabelMetrics>>);
impl Global for Labels {}

// Hover styles are applied during paint, after layout has measured the text.
pub(crate) fn measure_label(label: Div, text: SharedString) -> Div {
    label.child(canvas(|_, _, _| (), move |bounds, (), window, cx| {
        record_label(&text, bounds, window, cx);
    }).absolute().inset_0())
}

pub(super) fn record_label(text: &SharedString, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
    if !cx.has_global::<Labels>() {
        return;
    }
    if let Some(metrics) = cx.global_mut::<Labels>().0.get_mut(text) {
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let run = style.to_run(text.len());
        let line = window.text_system().shape_line(text.clone(), font_size, &[run], None);
        *metrics = Some(LabelMetrics {
            bounds,
            text_size: size(line.width, window.line_height()),
            weight: style.font_weight,
            color: style.color,
        });
    }
}
