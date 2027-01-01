//! iOS シミュレーターと Android エミュレーターを右パネルで動かす。

use std::cell::Cell;
use std::collections::BTreeSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    canvas, div, img, prelude::*, px, rgb, AnyElement, Bounds, ClickEvent, Context, MouseButton, MouseDownEvent,
    ObjectFit, Pixels, RenderImage, Window,
};
use hisyocode_core::desktop::devices::{self, Device, Input, Platform, ScreenSize};

use super::{input_field, panel_heading, panel_scroll, Focus, InputField, RootView};
use crate::{
    latest::Latest,
    theme::{self, single_line, Theme},
    ui::{self, ButtonVariant},
};

const LIST_INTERVAL: Duration = Duration::from_secs(3);
const FRAME_INTERVAL: Duration = Duration::from_millis(600);

struct Frame {
    image: Arc<RenderImage>,
    png: Arc<Vec<u8>>,
    size: ScreenSize,
}

#[derive(Default)]
pub(super) struct DevicePanel {
    list: Latest<Vec<Device>>,
    listing: bool,
    selected: Option<String>,
    frame: Option<Frame>,
    frame_error: Option<String>,
    framing: bool,
    retired: Vec<Arc<RenderImage>>,
    starting: BTreeSet<String>,
    text: String,
    queued: Vec<Input>,
    screen: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl DevicePanel {
    pub(super) fn text(&self) -> &str {
        &self.text
    }

    pub(super) fn set_text(&mut self, text: String) {
        self.text = text;
    }

    fn selected_device(&self) -> Option<&Device> {
        let id = self.selected.as_deref()?;
        self.list.data.as_ref()?.iter().find(|device| device.id == id)
    }

    fn select(&mut self, id: Option<String>) {
        if self.selected != id {
            self.selected = id;
            self.retire_frame();
        }
    }

    fn accept_list(&mut self, list: Result<Vec<Device>, String>) -> bool {
        let changed = self.list.accept(list);
        if self.selected.is_some() && self.selected_device().is_none() {
            self.select(None);
        }
        changed
    }

    fn accept_shot(&mut self, shot: Result<Decoded, String>) -> bool {
        match shot {
            Ok(shot) => {
                let recovered = self.frame_error.take().is_some();
                if self.frame.as_ref().is_some_and(|frame| frame.png == shot.png) {
                    return recovered;
                }
                let old = self.frame.replace(Frame { image: shot.image, png: shot.png, size: shot.size });
                self.retired.extend(old.map(|frame| frame.image));
            }
            Err(error) => {
                if self.frame_error.as_ref() == Some(&error) {
                    return false;
                }
                hisyocode_core::dlog::err("devices.screenshot", &error);
                self.frame_error = Some(error);
            }
        }
        true
    }

    fn retire_frame(&mut self) {
        self.frame_error = None;
        if let Some(frame) = self.frame.take() {
            self.retired.push(frame.image);
        }
    }
}

struct Decoded {
    image: Arc<RenderImage>,
    png: Arc<Vec<u8>>,
    size: ScreenSize,
}

fn decode(png: Vec<u8>) -> Result<Decoded, String> {
    let mut rgba = image::load_from_memory_with_format(&png, image::ImageFormat::Png)
        .map_err(|error| error.to_string())?
        .into_rgba8();
    let size = ScreenSize { width: rgba.width(), height: rgba.height() };
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    Ok(Decoded {
        image: Arc::new(RenderImage::new(vec![image::Frame::new(rgba)])),
        png: Arc::new(png),
        size,
    })
}

impl RootView {
    pub(super) fn sync_devices(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for image in std::mem::take(&mut self.right_panel.devices.retired) {
            let _ = window.drop_image(image);
        }
        if self.panel_tab() != Some(super::PanelTab::Devices) {
            if self.focus == Focus::DeviceText {
                self.focus_composer();
            }
            return;
        }
        if !self.right_panel.devices.listing {
            self.right_panel.devices.listing = true;
            cx.spawn(async move |root, cx| {
                let list = cx.background_executor().spawn(async { devices::list() }).await;
                let _ = root.update(cx, |root, cx| {
                    if root.right_panel.devices.accept_list(list) {
                        root.notify_right_panel(cx);
                    }
                });
                cx.background_executor().timer(LIST_INTERVAL).await;
                let _ = root.update(cx, |root, cx| {
                    root.right_panel.devices.listing = false;
                    root.notify_right_panel(cx);
                });
            })
            .detach();
        }
        for input in std::mem::take(&mut self.right_panel.devices.queued) {
            self.send_to_device(input, cx);
        }
        let state = &mut self.right_panel.devices;
        let Some(device) = state.selected_device().filter(|device| device.booted).cloned() else {
            if state.frame.is_some() {
                state.retire_frame();
            }
            return;
        };
        if state.framing {
            return;
        }
        state.framing = true;
        cx.spawn(async move |root, cx| {
            let shot = cx
                .background_executor()
                .spawn({
                    let device = device.clone();
                    async move { devices::screenshot(&device).and_then(decode) }
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                let state = &mut root.right_panel.devices;
                if state.selected.as_deref() != Some(device.id.as_str()) {
                    return;
                }
                if state.accept_shot(shot) {
                    root.notify_right_panel(cx);
                }
            });
            cx.background_executor().timer(FRAME_INTERVAL).await;
            let _ = root.update(cx, |root, cx| {
                root.right_panel.devices.framing = false;
                root.notify_right_panel(cx);
            });
        })
        .detach();
    }

    fn boot_device(&mut self, device: Device, cx: &mut Context<Self>) {
        let id = device.id.clone();
        if !self.right_panel.devices.starting.insert(id.clone()) {
            return;
        }
        cx.spawn(async move |root, cx| {
            let result = cx.background_executor().spawn(async move { devices::boot(&device) }).await;
            // Android's adb lists the emulator only after it boots, so keep the row busy for a while.
            if result.is_ok() {
                for _ in 0..60 {
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    let done = root
                        .update(cx, |root, _| {
                            root.right_panel.devices.list.data.as_ref()
                                .is_some_and(|list| list.iter().any(|d| d.id == id && d.booted))
                        })
                        .unwrap_or(true);
                    if done {
                        break;
                    }
                }
            }
            let _ = root.update(cx, |root, cx| {
                root.right_panel.devices.starting.remove(&id);
                if let Err(error) = result {
                    root.last_error = Some(error);
                }
                root.notify_right_panel(cx);
            });
        })
        .detach();
    }

    fn send_to_device(&mut self, input: Input, cx: &mut Context<Self>) {
        let state = &self.right_panel.devices;
        let (Some(device), Some(size)) = (state.selected_device().cloned(), state.frame.as_ref().map(|f| f.size)) else {
            return;
        };
        cx.spawn(async move |root, cx| {
            let result = cx.background_executor().spawn(async move { devices::send(&device, &input, size) }).await;
            if let Err(error) = result {
                let _ = root.update(cx, |root, cx| {
                    root.last_error = Some(error);
                    root.notify_right_panel(cx);
                });
            }
        })
        .detach();
    }

    /// 送る文字を取り出す。送れない文字なら入力欄に残してエラーを出す。
    fn take_device_text(&mut self) -> Option<String> {
        let state = &self.right_panel.devices;
        if state.text.is_empty() {
            return None;
        }
        if state.selected_device().is_some_and(|device| device.platform == Platform::Android) {
            if let Err(error) = devices::android_text_arg(&state.text) {
                self.last_error = Some(error);
                return None;
            }
        }
        Some(std::mem::take(&mut self.right_panel.devices.text))
    }

    fn attach_device_screen(&mut self, cx: &mut Context<Self>) {
        let Some(png) = self.right_panel.devices.frame.as_ref().map(|frame| frame.png.as_ref().clone()) else {
            return;
        };
        self.attach_clipboard_image(gpui::Image::from_bytes(gpui::ImageFormat::Png, png), cx);
    }

    pub(crate) fn device_text_key(&mut self, stroke: &str) -> Option<Result<(), String>> {
        if self.focus != Focus::DeviceText
            || self.palette.open
            || self.settings.open
            || self.pending_confirm.is_some()
        {
            return None;
        }
        match stroke {
            "enter" => {
                if let Some(text) = self.take_device_text() {
                    self.right_panel.devices.queued.push(Input::Text(text));
                }
                Some(Ok(()))
            }
            "backspace" => {
                self.right_panel.devices.text.pop();
                Some(Ok(()))
            }
            "escape" => {
                self.focus_composer();
                Some(Ok(()))
            }
            _ => None,
        }
    }

    pub(super) fn render_devices_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let empty = |message: &str| ui::empty_message(Some(message.to_owned().into()), theme).into_any_element();
        let state = &self.right_panel.devices;
        let list = match (&state.list.data, &state.list.error) {
            (None, None) => return empty("読み込み中…"),
            (None, Some(error)) => return empty(error),
            (Some(list), None) if list.is_empty() => return ui::empty_message(None, theme).into_any_element(),
            (Some(list), _) => list,
        };
        let mut body = panel_scroll("device-list").gap(theme::SP_1)
            .children(state.list.error.as_ref().map(|error| {
                ui::error_banner_shell(theme).id("device-list-error").tooltip(theme::tooltip(error.clone()))
                    .child(div().flex_1().min_w_0().child("エミュレーターを確認できませんでした"))
            }))
            .child(panel_heading("エミュレーター", theme));
        for (index, device) in list.iter().enumerate() {
            let selected = state.selected.as_deref() == Some(device.id.as_str());
            let starting = state.starting.contains(&device.id);
            let id = device.id.clone();
            let boot = device.clone();
            let mut row = div()
                .id(("device-row", index))
                .debug_selector(|| "device-row".into())
                .w_full()
                .h(theme::CONTROL_H)
                .flex()
                .items_center()
                .gap(theme::SP_1)
                .flex_shrink_0()
                .when(device.booted, |row| {
                    row.cursor_pointer().on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.right_panel.devices.select(Some(id.clone()));
                        root.notify_right_panel(cx);
                    }))
                })
                .child(
                    single_line(device.name.clone())
                        .flex_1()
                        .text_color(rgb(if selected { theme.accent } else { theme.fg[0] })),
                )
                .child(ui::kbd_badge(device.platform.label(), theme));
            row = if device.booted {
                row.child(ui::compact_button(
                    ("device-show", index),
                    "表示",
                    ButtonVariant::Secondary,
                    selected,
                    true,
                    theme,
                ))
            } else {
                row.child(
                    ui::compact_button(
                        ("device-boot", index),
                        if starting { "起動中" } else { "起動" },
                        ButtonVariant::Secondary,
                        false,
                        !starting,
                        theme,
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.boot_device(boot.clone(), cx);
                        root.notify_right_panel(cx);
                    })),
                )
            };
            body = body.child(row);
        }
        if let Some(device) = state.selected_device().filter(|device| device.booted) {
            body = body.child(self.render_device_screen(device, theme, cx));
        }
        body.into_any_element()
    }

    fn render_device_screen(&self, device: &Device, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.right_panel.devices;
        let screen = Rc::clone(&state.screen);
        let width = screen.get().map_or(300., |bounds| f32::from(bounds.size.width));
        let height = state.frame.as_ref().map_or(width, |frame| {
            width * frame.size.height as f32 / frame.size.width as f32
        });
        let focused = self.focus == Focus::DeviceText;
        let tap_area = screen.clone();
        let canvas_area = screen;
        let mut controls = div().flex().items_center().gap(theme::SP_1).flex_shrink_0();
        controls = controls.child(
            ui::compact_button("device-home", "ホーム", ButtonVariant::Secondary, false, true, theme).on_click(
                cx.listener(|root, _: &ClickEvent, _, cx| root.send_to_device(Input::Home, cx)),
            ),
        );
        if device.platform == Platform::Android {
            controls = controls.child(
                ui::compact_button("device-back", "戻る", ButtonVariant::Secondary, false, true, theme).on_click(
                    cx.listener(|root, _: &ClickEvent, _, cx| root.send_to_device(Input::Back, cx)),
                ),
            );
        }
        controls = controls.child(
            ui::compact_button("device-attach", "画面を添付", ButtonVariant::Secondary, false, state.frame.is_some(), theme)
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.attach_device_screen(cx);
                    root.notify_composer(cx);
                    root.notify_right_panel(cx);
                })),
        );
        div()
            .flex()
            .flex_col()
            .gap(theme::SP_2)
            .pt(theme::SP_2)
            .flex_shrink_0()
            .children(state.frame_error.as_ref().map(|error| {
                ui::error_banner_shell(theme).id("device-screen-error").tooltip(theme::tooltip(error.clone()))
                    .child(div().flex_1().min_w_0().child("画面を読み込めませんでした"))
            }))
            .child(
                div()
                    .id("device-screen")
                    .debug_selector(|| "device-screen".into())
                    .relative()
                    .w_full()
                    .h(px(height))
                    .rounded(theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .overflow_hidden()
                    .when_some(state.frame.as_ref().map(|frame| Arc::clone(&frame.image)), |screen, image| {
                        screen.child(img(image).size_full().object_fit(ObjectFit::Fill))
                    })
                    .child(
                        canvas(move |bounds, _, _| canvas_area.set(Some(bounds)), |_, (), _, _| {})
                            .absolute()
                            .size_full(),
                    )
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |root, event: &MouseDownEvent, _, cx| {
                            let Some(bounds) = tap_area.get() else { return };
                            let x = f64::from(f32::from(event.position.x - bounds.origin.x))
                                / f64::from(f32::from(bounds.size.width));
                            let y = f64::from(f32::from(event.position.y - bounds.origin.y))
                                / f64::from(f32::from(bounds.size.height));
                            if (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y) {
                                root.send_to_device(Input::Tap { x, y }, cx);
                            }
                        }),
                    ),
            )
            .child(controls)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_2)
                    .child(
                        ui::input_shell("device-text", focused, false, theme)
                            .min_w_0()
                            .flex_1()
                            .h(theme::CONTROL_H)
                            .px(theme::SP_2)
                            .flex()
                            .items_center()
                            .child(input_field(
                                &self.text_input,
                                InputField::DeviceText,
                                state.text(),
                                "文字",
                                cx,
                            ))
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.focus = Focus::DeviceText;
                                root.ensure_focus_for_window(window, cx).focus(window);
                                root.notify_right_panel(cx);
                            })),
                    )
                    .child(
                        ui::compact_button("device-send-text", "送る", ButtonVariant::Secondary, false, true, theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                if let Some(text) = root.take_device_text() {
                                    root.send_to_device(Input::Text(text), cx);
                                }
                                root.notify_right_panel(cx);
                            })),
                    ),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(id: &str) -> Device {
        Device { platform: Platform::Ios, id: id.into(), name: id.into(), serial: None, booted: true }
    }

    fn shot(level: u8) -> Result<Decoded, String> {
        let mut png = Vec::new();
        image::RgbaImage::from_pixel(2, 2, image::Rgba([level, level, level, 255]))
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        decode(png)
    }

    #[test]
    fn a_failed_read_keeps_the_selected_device_and_its_screen() {
        let mut panel = DevicePanel::default();
        assert!(panel.accept_list(Ok(vec![device("a"), device("b")])));
        panel.select(Some("a".into()));
        assert!(panel.accept_shot(shot(1)));
        assert!(!panel.accept_shot(shot(1)), "同じ画面では描き直さない");
        assert!(panel.accept_shot(shot(2)));

        assert!(panel.accept_list(Err("失敗".into())));
        assert!(!panel.accept_list(Err("失敗".into())));
        assert!(panel.accept_shot(Err("失敗".into())));
        assert!(!panel.accept_shot(Err("失敗".into())));
        assert_eq!(panel.selected_device(), Some(&device("a")));
        assert!(panel.frame.is_some());

        assert!(panel.accept_list(Ok(vec![device("b")])));
        assert!(panel.selected.is_none() && panel.frame.is_none());
    }
}
