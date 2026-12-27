//! 添付した画像に線・四角・矢印を描き足してから送る。

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use gpui::{
    canvas, div, img, point, prelude::*, px, rgb, Bounds, Context, FocusHandle, MouseButton,
    MouseDownEvent, MouseMoveEvent, ObjectFit, PathBuilder, Pixels, Window,
};

use crate::composer::Attachment;
use crate::root::RootView;
use crate::theme::{self, Theme};
use crate::ui::{self, ButtonVariant};

/// 画像の幅と高さに対する割合（0〜1）で持つ座標。
type Pt = (f32, f32);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Tool {
    Pen,
    Rect,
    Arrow,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Shape {
    Pen(Vec<Pt>),
    Rect(Pt, Pt),
    Arrow(Pt, Pt),
}

impl Shape {
    fn start(tool: Tool, at: Pt) -> Self {
        match tool {
            Tool::Pen => Self::Pen(vec![at]),
            Tool::Rect => Self::Rect(at, at),
            Tool::Arrow => Self::Arrow(at, at),
        }
    }

    fn drag_to(&mut self, to: Pt) {
        match self {
            Self::Pen(points) => {
                if points.last().is_none_or(|last| (last.0 - to.0).hypot(last.1 - to.1) > 0.002) {
                    points.push(to);
                }
            }
            Self::Rect(_, end) | Self::Arrow(_, end) => *end = to,
        }
    }

    /// 動かしていない点だけの図形は描かない。
    fn is_empty(&self) -> bool {
        match self {
            Self::Pen(points) => points.len() < 2,
            Self::Rect(a, b) | Self::Arrow(a, b) => (a.0 - b.0).abs() < 0.002 && (a.1 - b.1).abs() < 0.002,
        }
    }

    /// 画像の画素座標での折れ線。画面の描画と書き出しで同じものを使う。
    fn polylines(&self, width: f32, height: f32, stroke: f32) -> Vec<Vec<(f32, f32)>> {
        let px = |p: &Pt| (p.0 * width, p.1 * height);
        match self {
            Self::Pen(points) => vec![points.iter().map(px).collect()],
            Self::Rect(a, b) => {
                let (a, b) = (px(a), px(b));
                vec![vec![a, (b.0, a.1), b, (a.0, b.1), a]]
            }
            Self::Arrow(a, b) => {
                let (a, b) = (px(a), px(b));
                let (dx, dy) = (a.0 - b.0, a.1 - b.1);
                let length = dx.hypot(dy).max(f32::EPSILON);
                let head = (stroke * 6.).max(24.).min(length * 0.6);
                let base = dy.atan2(dx);
                let wing = |turn: f32| (b.0 + head * (base + turn).cos(), b.1 + head * (base + turn).sin());
                let turn = 28f32.to_radians();
                vec![vec![a, b], vec![wing(turn), b, wing(-turn)]]
            }
        }
    }
}

/// 線の太さ（画像の画素）。画像の大きさに合わせる。
fn stroke_width(width: u32, height: u32) -> f32 {
    (width.min(height) as f32 / 160.).max(3.)
}

fn stamp(image: &mut image::RgbaImage, at: (f32, f32), radius: f32, color: image::Rgba<u8>) {
    let (width, height) = image.dimensions();
    let reach = radius.ceil() as i32;
    for dy in -reach..=reach {
        for dx in -reach..=reach {
            if (dx * dx + dy * dy) as f32 > radius * radius {
                continue;
            }
            let (x, y) = (at.0.round() as i32 + dx, at.1.round() as i32 + dy);
            if x >= 0 && y >= 0 && (x as u32) < width && (y as u32) < height {
                image.put_pixel(x as u32, y as u32, color);
            }
        }
    }
}

/// 図形を画像に焼き込む。
pub(crate) fn rasterize(mut image: image::RgbaImage, shapes: &[Shape], color: u32) -> image::RgbaImage {
    let (width, height) = image.dimensions();
    let stroke = stroke_width(width, height);
    let color = image::Rgba([(color >> 16) as u8, (color >> 8) as u8, color as u8, 255]);
    for shape in shapes {
        for line in shape.polylines(width as f32, height as f32, stroke) {
            if let [only] = line.as_slice() {
                stamp(&mut image, *only, stroke / 2., color);
            }
            for pair in line.windows(2) {
                let (from, to) = (pair[0], pair[1]);
                let steps = (to.0 - from.0).abs().max((to.1 - from.1).abs()).ceil().max(1.) as u32;
                for step in 0..=steps {
                    let t = step as f32 / steps as f32;
                    stamp(&mut image, (from.0 + (to.0 - from.0) * t, from.1 + (to.1 - from.1) * t), stroke / 2., color);
                }
            }
        }
    }
    image
}

pub(crate) struct Annotation {
    path: PathBuf,
    size: (u32, u32),
    tool: Tool,
    shapes: Vec<Shape>,
    drawing: Option<Shape>,
    /// 画像を表示している範囲。描画のたびに更新する。
    area: Rc<Cell<Bounds<Pixels>>>,
    focus: FocusHandle,
    saving: bool,
}

impl Annotation {
    fn normalized(&self, position: gpui::Point<Pixels>) -> Option<Pt> {
        let area = self.area.get();
        let (width, height) = (f32::from(area.size.width), f32::from(area.size.height));
        if width <= 0. || height <= 0. {
            return None;
        }
        Some((
            (f32::from(position.x - area.origin.x) / width).clamp(0., 1.),
            (f32::from(position.y - area.origin.y) / height).clamp(0., 1.),
        ))
    }

    pub(crate) fn focus(&self, window: &mut Window) {
        self.focus.focus(window);
    }
}

/// A compressed conversation image keeps its original extension, so the bytes decide the format.
fn image_reader(path: &Path) -> image::ImageResult<image::ImageReader<std::io::BufReader<std::fs::File>>> {
    Ok(image::ImageReader::open(path)?.with_guessed_format()?)
}

impl RootView {
    pub(crate) fn open_annotation(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let size = match image_reader(path).and_then(|reader| reader.into_dimensions()) {
            Ok(size) if size.0 > 0 && size.1 > 0 => size,
            _ => {
                self.last_error = Some("画像を開けませんでした".into());
                cx.notify();
                return;
            }
        };
        let focus = cx.focus_handle();
        focus.focus(window);
        self.annotation = Some(Annotation {
            path: path.to_path_buf(),
            size,
            tool: Tool::Pen,
            shapes: Vec::new(),
            drawing: None,
            area: Rc::new(Cell::new(Bounds::default())),
            focus,
            saving: false,
        });
        cx.notify();
    }

    pub(crate) fn close_annotation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.annotation.take().is_some() {
            self.ensure_focus(cx).focus(window);
        }
        cx.notify();
    }

    /// 描いている図形を、マウスの位置まで伸ばす。
    fn annotation_drag(&mut self, position: gpui::Point<Pixels>) {
        if let Some(annotation) = &mut self.annotation {
            if let Some(at) = annotation.normalized(position) {
                if let Some(shape) = &mut annotation.drawing {
                    shape.drag_to(at);
                }
            }
        }
    }

    /// 描いている図形を確定する。
    fn annotation_release(&mut self) {
        if let Some(annotation) = &mut self.annotation {
            if let Some(shape) = annotation.drawing.take().filter(|shape| !shape.is_empty()) {
                annotation.shapes.push(shape);
            }
        }
    }

    fn undo_annotation(&mut self) {
        if let Some(annotation) = &mut self.annotation {
            if annotation.drawing.take().is_none() {
                annotation.shapes.pop();
            }
        }
    }

    /// 描き足した画像を新しい添付にして、元の添付と入れ替える。
    fn finish_annotation(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(annotation) = &mut self.annotation else { return };
        if annotation.saving {
            return;
        }
        if annotation.shapes.is_empty() {
            self.close_annotation(window, cx);
            return;
        }
        annotation.saving = true;
        let (path, shapes) = (annotation.path.clone(), annotation.shapes.clone());
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let color = Theme::DARK.danger;
        cx.spawn_in(window, async move |root, cx| {
            let saved = cx.background_executor().spawn(async move {
                let source = image_reader(&path).and_then(|reader| reader.decode()).map_err(|err| err.to_string())?.to_rgba8();
                let mut png = std::io::Cursor::new(Vec::new());
                rasterize(source, &shapes, color)
                    .write_to(&mut png, image::ImageFormat::Png).map_err(|err| err.to_string())?;
                Attachment::save_image(&home, gpui::ImageFormat::Png, png.into_inner(), true).map(|item| (path, item))
            }).await;
            let _ = root.update_in(cx, |root, window, cx| {
                match saved {
                    Ok((old, item)) => {
                        root.composer.replace_attachment(&old, item);
                        root.close_annotation(window, cx);
                    }
                    Err(error) => {
                        if let Some(annotation) = &mut root.annotation {
                            annotation.saving = false;
                        }
                        root.last_error = Some(format!("画像を保存できませんでした\n{error}"));
                    }
                }
                cx.notify();
            });
        }).detach();
    }

    pub(crate) fn annotation_key(&mut self, key: &str, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.annotation.is_none() {
            return false;
        }
        match key {
            "escape" => self.close_annotation(window, cx),
            "ctrl-z" | "cmd-z" => {
                self.undo_annotation();
                cx.notify();
            }
            _ => {}
        }
        true
    }

    pub(crate) fn render_annotation(&self, window: &Window, cx: &mut Context<Self>) -> Option<gpui::Stateful<gpui::Div>> {
        let annotation = self.annotation.as_ref()?;
        let theme = Theme::DARK;
        let (natural_width, natural_height) = (annotation.size.0 as f32, annotation.size.1 as f32);
        let view = window.viewport_size();
        let toolbar = theme::CONTROL_SM_H.to_pixels(window.rem_size()) + theme::SP_3;
        let scale = (f32::from(view.width) * 0.85 / natural_width)
            .min((f32::from(view.height) * 0.85 - f32::from(toolbar)) / natural_height)
            .min(1.)
            .max(0.05);
        let (width, height) = (px(natural_width * scale), px(natural_height * scale));
        let stroke = stroke_width(annotation.size.0, annotation.size.1) * scale;
        let color = theme.danger;
        let shapes: Vec<Shape> = annotation.shapes.iter().chain(annotation.drawing.iter()).cloned().collect();
        let area = annotation.area.clone();
        let (image_width, image_height) = (natural_width, natural_height);
        let tools = [(Tool::Pen, "ペン", "annotate-pen"), (Tool::Rect, "四角", "annotate-rect"), (Tool::Arrow, "矢印", "annotate-arrow")];
        let toolbar_row = div().flex().items_center().gap(theme::SP_2)
            .children(tools.into_iter().map(|(tool, label, id)| {
                ui::compact_button(id, label, ButtonVariant::Secondary, annotation.tool == tool, true, theme)
                    .on_click(cx.listener(move |root, _, _, cx| {
                        if let Some(annotation) = &mut root.annotation {
                            annotation.tool = tool;
                        }
                        cx.notify();
                    }))
            }))
            .child(ui::compact_button("annotate-undo", "元に戻す", ButtonVariant::Secondary, false,
                    !annotation.shapes.is_empty() || annotation.drawing.is_some(), theme)
                .on_click(cx.listener(|root, _, _, cx| {
                    root.undo_annotation();
                    cx.notify();
                })))
            .child(ui::compact_button("annotate-cancel", "キャンセル", ButtonVariant::Secondary, false, true, theme)
                .on_click(cx.listener(|root, _, window, cx| root.close_annotation(window, cx))))
            .child(ui::compact_button("annotate-done", "完了", ButtonVariant::Primary, false, !annotation.saving, theme)
                .debug_selector(|| "annotate-done".into())
                .on_click(cx.listener(|root, _, window, cx| root.finish_annotation(window, cx))));
        let picture = div()
            .image_cache(ui::file_image_cache(&annotation.path))
            .id("annotate-image")
            .debug_selector(|| "annotate-image".into())
            .relative()
            .occlude()
            .cursor_crosshair()
            .w(width)
            .h(height)
            .on_mouse_down(MouseButton::Left, cx.listener(|root, event: &MouseDownEvent, _, cx| {
                if let Some(annotation) = &mut root.annotation {
                    if let Some(at) = annotation.normalized(event.position) {
                        annotation.drawing = Some(Shape::start(annotation.tool, at));
                        cx.notify();
                    }
                }
            }))
            .on_mouse_move(cx.listener(|root, event: &MouseMoveEvent, _, cx| {
                root.annotation_drag(event.position);
                cx.notify();
            }))
            .on_mouse_up(MouseButton::Left, cx.listener(|root, _, _, cx| {
                root.annotation_release();
                cx.notify();
            }))
            .child(img(annotation.path.clone()).w(width).h(height).object_fit(ObjectFit::Fill))
            .child(canvas(
                move |bounds, _, _| area.set(bounds),
                move |bounds, (), window, _| {
                    let to_screen = |p: (f32, f32)| point(
                        bounds.origin.x + px(p.0 / image_width * f32::from(bounds.size.width)),
                        bounds.origin.y + px(p.1 / image_height * f32::from(bounds.size.height)),
                    );
                    for shape in &shapes {
                        let mut builder = PathBuilder::stroke(px(stroke));
                        for line in shape.polylines(image_width, image_height, stroke / scale) {
                            let mut points = line.into_iter().map(to_screen);
                            let Some(first) = points.next() else { continue };
                            builder.move_to(first);
                            let mut moved = false;
                            for next in points {
                                builder.line_to(next);
                                moved = true;
                            }
                            if !moved {
                                builder.line_to(first + point(px(0.1), px(0.)));
                            }
                        }
                        if let Ok(path) = builder.build() {
                            window.paint_path(path, rgb(color));
                        }
                    }
                },
            ).absolute().inset_0());
        Some(
            div()
                .absolute()
                .inset_0()
                .size_full()
                .id("image-annotate")
                .track_focus(&annotation.focus)
                .debug_selector(|| "image-annotate".into())
                .child(div().id("annotate-backdrop").absolute().inset_0().occlude().bg(theme.scrim())
                    .on_mouse_move(cx.listener(|root, event: &MouseMoveEvent, _, cx| {
                        root.annotation_drag(event.position);
                        cx.notify();
                    }))
                    .on_mouse_up(MouseButton::Left, cx.listener(|root, _, _, cx| {
                        root.annotation_release();
                        cx.notify();
                    })))
                .child(
                    div().absolute().inset_0().flex().flex_col().items_center().justify_center()
                        .gap(theme::SP_3)
                        .child(toolbar_row)
                        .child(picture),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rect_and_arrow_cover_their_outline() {
        let base = image::RgbaImage::from_pixel(200, 200, image::Rgba([255, 255, 255, 255]));
        let out = rasterize(base, &[Shape::Rect((0.25, 0.25), (0.75, 0.75)), Shape::Arrow((0.1, 0.9), (0.4, 0.9))], 0xFF0000);
        assert_eq!(out.get_pixel(50, 100).0, [255, 0, 0, 255], "rect left edge");
        assert_eq!(out.get_pixel(100, 50).0, [255, 0, 0, 255], "rect top edge");
        assert_eq!(out.get_pixel(60, 180).0, [255, 0, 0, 255], "arrow shaft");
        assert_eq!(out.get_pixel(100, 100).0, [255, 255, 255, 255], "inside stays untouched");
    }

    #[test]
    fn a_stationary_click_draws_nothing() {
        let mut shape = Shape::start(Tool::Arrow, (0.5, 0.5));
        shape.drag_to((0.5, 0.5));
        assert!(shape.is_empty());
        let mut pen = Shape::start(Tool::Pen, (0.5, 0.5));
        assert!(pen.is_empty());
        pen.drag_to((0.6, 0.6));
        assert!(!pen.is_empty());
    }
}
