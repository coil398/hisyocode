use super::*;
use crate::ui::{self, ButtonVariant, Icon};
use hisyocode_core::desktop::window_capture::{self, Capture, Mode, Window as DesktopWindow};

pub(super) const COMMAND: &str = "composer.attachWindow";
pub(super) const LABEL: &str = "ウィンドウを添える";
const IMAGE_UNSUPPORTED: &str = "このプロバイダーにはテキストだけ添えられます";
const MODES: [(Mode, &str); 3] = [
    (Mode::Image, "画像"),
    (Mode::Text, "テキスト"),
    (Mode::Both, "両方"),
];

#[derive(PartialEq, Eq)]
struct Target {
    attachment: composer_controls::AttachmentTarget,
    selection: u64,
}

#[derive(PartialEq, Eq)]
enum Stage {
    Pending,
    Listing,
    Ready,
    Capturing,
}

pub(super) struct WindowPicker {
    target: Target,
    id: Rc<()>,
    stage: Stage,
    windows: Vec<DesktopWindow>,
    selected: usize,
    keyboard: bool,
    mode: Mode,
    scroll: gpui::ScrollHandle,
    error: Option<&'static str>,
    captured: Option<(Mode, Result<Capture, &'static str>)>,
}

impl RootView {
    fn window_capture_target(&self) -> Target {
        Target {
            attachment: self.attachment_target(),
            selection: self.selection_revision,
        }
    }

    pub(super) fn open_window_picker(&mut self) -> Result<(), String> {
        if self.composer_secret() || self.showing_external_thread() || self.displaying_web_plugin() {
            return Err(self
                .label("この入力欄にはウィンドウを添えられません")
                .into());
        }
        if self.usage_page.open {
            self.close_usage();
        }
        self.show_conversation();
        self.palette.close();
        self.focus_composer();
        self.window_picker = Some(WindowPicker {
            target: self.window_capture_target(),
            id: Rc::new(()),
            stage: Stage::Pending,
            windows: Vec::new(),
            selected: 0,
            keyboard: true,
            mode: if self.composer_supports_images() {
                Mode::Both
            } else {
                Mode::Text
            },
            scroll: gpui::ScrollHandle::new(),
            error: None,
            captured: None,
        });
        Ok(())
    }

    fn window_picker_matches(&self, id: &Rc<()>) -> bool {
        !self.composer_secret()
            && !self.showing_external_thread()
            && !self.displaying_web_plugin()
            && self.window_picker.as_ref().is_some_and(|picker| {
                Rc::ptr_eq(&picker.id, id) && picker.target == self.window_capture_target()
            })
    }

    pub(super) fn drive_window_picker(&mut self, cx: &mut Context<Self>) {
        let Some(picker) = &self.window_picker else {
            return;
        };
        if !self.window_picker_matches(&picker.id) {
            self.window_picker = None;
            return;
        }
        let composing = self.is_composing();
        let picker = self.window_picker.as_mut().unwrap();
        if let Some((mode, result)) = picker.captured.take_if(|_| !composing) {
            let id = picker.id.clone();
            self.finish_window_capture(&id, mode, result);
            return;
        }
        let picker = self.window_picker.as_mut().unwrap();
        if picker.stage != Stage::Pending {
            return;
        }
        picker.stage = Stage::Listing;
        let id = picker.id.clone();
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async { window_capture::list() })
                .await;
            let _ = this.update(cx, |root, cx| {
                if root.window_picker_matches(&id) {
                    let picker = root.window_picker.as_mut().unwrap();
                    picker.stage = Stage::Ready;
                    match result {
                        Ok(windows) => picker.windows = windows,
                        Err(error) => picker.error = Some(error),
                    }
                    root.notify_composer(cx);
                    cx.notify();
                }
            });
        })
        .detach();
    }

    fn begin_window_capture(&mut self, mode: Mode, cx: &mut Context<Self>) {
        let Some(picker) = &self.window_picker else {
            return;
        };
        if !self.window_picker_matches(&picker.id) || picker.stage != Stage::Ready {
            return;
        }
        let Some(window) = picker.windows.get(picker.selected).cloned() else {
            return;
        };
        let allowed = can_capture_mode(mode, self.composer_supports_images());
        let picker = self.window_picker.as_mut().unwrap();
        if let Err(error) = allowed {
            picker.error = Some(error);
            return;
        }
        let id = picker.id.clone();
        picker.stage = Stage::Capturing;
        picker.error = None;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    window_capture::capture(&hisyocode_core::sys::home_dir(), &window, mode)
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                root.finish_window_capture(&id, mode, result);
                root.notify_composer(cx);
                cx.notify();
            });
        })
        .detach();
    }

    fn finish_window_capture(
        &mut self,
        id: &Rc<()>,
        mode: Mode,
        result: Result<Capture, &'static str>,
    ) {
        if !self.window_picker_matches(id) {
            return;
        }
        // An explicit send awaiting other attachments must never pick up this capture.
        if self.attachment_jobs.has_deferred_send() {
            self.window_picker = None;
            return;
        }
        if self.is_composing() {
            self.window_picker.as_mut().unwrap().captured = Some((mode, result));
            return;
        }
        let result = can_capture_mode(mode, self.composer_supports_images()).and(result);
        let result = result.and_then(|capture| {
            let image = capture
                .image
                .map(|image| {
                    image.keep().map(|(path, bytes)| Attachment {
                        path,
                        bytes,
                        is_dir: false,
                    })
                })
                .transpose()?;
            Ok((image, capture.text))
        });
        match result {
            Ok((image, text)) => {
                self.window_picker = None;
                self.append_window_capture(image, text);
            }
            Err(error) => {
                let picker = self.window_picker.as_mut().unwrap();
                picker.stage = if error == window_capture::WINDOW_CHANGED {
                    picker.windows.clear();
                    picker.selected = 0;
                    picker.scroll.scroll_to_item(0);
                    Stage::Pending
                } else {
                    Stage::Ready
                };
                picker.error = Some(error);
            }
        }
    }

    #[cfg(test)]
    pub(super) fn hold_test_window_capture(
        &self,
        text: &'static str,
    ) -> impl FnOnce(&mut Self) + use<> {
        let id = self.window_picker.as_ref().unwrap().id.clone();
        move |root| {
            root.finish_window_capture(
                &id,
                Mode::Text,
                Ok(Capture {
                    image: None,
                    text: Some(text.into()),
                }),
            )
        }
    }

    fn append_window_capture(&mut self, image: Option<Attachment>, text: Option<String>) {
        if let Some(text) = text.filter(|text| !text.is_empty()) {
            let mut draft = self.composer.draft.clone();
            if !draft.is_empty() && !draft.ends_with("\n\n") {
                if !draft.ends_with('\n') {
                    draft.push('\n');
                }
                draft.push('\n');
            }
            draft.push_str(&text);
            let end = draft.len();
            self.commit_input(InputField::Composer, draft, end);
        }
        if let Some(image) = image {
            self.composer.apply_attachment(image);
        }
    }

    pub(super) fn window_capture_button(&self, cx: &mut Context<Self>) -> impl IntoElement {
        ui::command_icon_button(
            "composer-attach-window",
            Icon::Image,
            self.label(LABEL),
            COMMAND,
            ButtonVariant::Ghost,
            self.window_picker.is_some(),
            true,
            Theme::current(),
        )
        .debug_selector(|| "composer-attach-window".into())
        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
            let _ = root.dispatch(COMMAND);
            root.ensure_focus(cx).focus(window);
            root.notify_composer(cx);
            cx.notify();
        }))
    }

    pub(super) fn yield_window_picker_keys(&mut self) {
        if let Some(picker) = &mut self.window_picker {
            picker.keyboard = false;
        }
    }

    pub(super) fn window_picker_key(&mut self, key: &str, cx: &mut Context<Self>) -> bool {
        let Some(picker) = &self.window_picker else {
            return false;
        };
        if !picker.keyboard
            || self.palette.open
            || self.composer_menu.is_some()
            || self.pending_confirm.is_some()
            || self.provider_switch.dialog.is_some()
            || self.focus != Focus::Composer
            || !self.window_picker_matches(&picker.id)
            || !matches!(key, "up" | "down" | "enter" | "escape" | "left" | "right")
            || (self.companion.is_none() && !self.completion_items().is_empty())
        {
            return false;
        }
        let ready = picker.stage == Stage::Ready && !picker.windows.is_empty();
        let images = self.composer_supports_images();
        let picker = self.window_picker.as_mut().unwrap();
        match key {
            "escape" => self.window_picker = None,
            "enter" if ready => {
                let mode = if images { picker.mode } else { Mode::Text };
                self.begin_window_capture(mode, cx);
            }
            "enter" => {}
            "up" | "down" if ready => {
                picker.selected = if key == "up" {
                    picker.selected.saturating_sub(1)
                } else {
                    (picker.selected + 1).min(picker.windows.len() - 1)
                };
                picker.scroll.scroll_to_item(picker.selected);
            }
            "left" | "right" if ready && images => {
                let index = MODES
                    .iter()
                    .position(|(mode, _)| *mode == picker.mode)
                    .unwrap_or(1);
                picker.mode = MODES[if key == "left" {
                    (index + 2) % 3
                } else {
                    (index + 1) % 3
                }]
                .0;
            }
            _ => return false,
        }
        self.notify_composer(cx);
        cx.notify();
        true
    }

    pub(super) fn render_window_picker(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<gpui::Stateful<gpui::Div>> {
        use crate::theme::{self, SP_1, SP_2, SP_3, TEXT_XS};
        let picker = self.window_picker.as_ref()?;
        if !self.window_picker_matches(&picker.id) {
            return None;
        }
        let theme = Theme::current();
        let images = self.composer_supports_images();
        let mode = if images { picker.mode } else { Mode::Text };
        let ready = picker.stage == Stage::Ready && !picker.windows.is_empty();
        let status = match picker.stage {
            Stage::Pending | Stage::Listing => Some("ウィンドウ一覧を取得しています"),
            Stage::Capturing => Some("ウィンドウを取得しています"),
            Stage::Ready if picker.windows.is_empty() && picker.error.is_none() => {
                Some("選べるウィンドウはありません")
            }
            Stage::Ready => None,
        };
        Some(
            ui::preview_card_surface(theme)
                .id("window-picker")
                .debug_selector(|| "window-picker".into())
                .mx(SP_3)
                .mt(SP_3)
                .min_w_0()
                .p(SP_2)
                .flex()
                .flex_col()
                .gap(SP_1)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(theme::single_line(self.label(LABEL)))
                        .child(
                            ui::icon_close_button(
                                "window-picker-close",
                                self.label("閉じる"),
                                theme,
                            )
                            .on_click(cx.listener(
                                |root, _: &ClickEvent, _, cx| {
                                    root.window_picker = None;
                                    root.notify_composer(cx);
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .when_some(picker.error, |body, error| {
                    body.child(ui::error_banner_shell(theme).child(self.label(error)))
                })
                .when_some(status, |body, status| {
                    body.child(div().text_size(TEXT_XS).child(self.label(status)))
                })
                .when(!picker.windows.is_empty(), |body| {
                    body.child(
                        div()
                            .id("window-picker-list")
                            .max_h(theme::CONTROL_H * 4.)
                            .overflow_y_scroll()
                            .track_scroll(&picker.scroll)
                            .children(picker.windows.iter().enumerate().map(|(index, window)| {
                                let title = if window.title.is_empty() {
                                    self.label("タイトルなし")
                                } else {
                                    &window.title
                                };
                                let name = if window.app.is_empty() {
                                    title.to_owned()
                                } else {
                                    format!("{} · {title}", window.app)
                                };
                                let id = picker.id.clone();
                                ui::button_shell(
                                    ("window-picker-row", index),
                                    ButtonVariant::Ghost,
                                    picker.selected == index,
                                    ready,
                                    theme,
                                )
                                .justify_start()
                                .w_full()
                                .min_w_0()
                                .when(window.front, |row| {
                                    row.child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(TEXT_XS)
                                            .child(self.label("前面")),
                                    )
                                })
                                .child(theme::single_line(name.clone()).min_w_0())
                                .tooltip(theme::tooltip(name))
                                .on_click(cx.listener(
                                    move |root, _: &ClickEvent, _, cx| {
                                        if ready && root.window_picker_matches(&id) {
                                            let picker = root.window_picker.as_mut().unwrap();
                                            picker.selected = index;
                                            picker.keyboard = true;
                                            root.notify_composer(cx);
                                            cx.notify();
                                        }
                                    },
                                ))
                            })),
                    )
                    .when(!images, |body| {
                        body.child(
                            div()
                                .text_size(TEXT_XS)
                                .child(self.label(IMAGE_UNSUPPORTED)),
                        )
                    })
                    .child(div().flex().flex_wrap().gap(SP_1).children(MODES.map(
                        |(choice, label)| {
                            let enabled = ready && can_capture_mode(choice, images).is_ok();
                            ui::compact_button(
                                ("window-picker-mode", choice as usize),
                                self.label(label),
                                ButtonVariant::Secondary,
                                mode == choice,
                                enabled,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    if enabled {
                                        root.begin_window_capture(choice, cx);
                                        root.notify_composer(cx);
                                        cx.notify();
                                    }
                                },
                            ))
                        },
                    )))
                }),
        )
    }
}

fn can_capture_mode(mode: Mode, images_supported: bool) -> Result<(), &'static str> {
    if mode.has_image() && !images_supported {
        return Err(IMAGE_UNSUPPORTED);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_window() -> DesktopWindow {
        serde_json::from_str(r#"{"id":1,"pid":2,"app":"Editor","title":"Notes","front":true}"#)
            .unwrap()
    }

    #[test]
    fn changed_window_reloads_the_picker_and_empty_text_keeps_it_open() {
        let mut root = RootView::new();
        root.open_window_picker().unwrap();
        root.composer.set_draft("質問");
        let picker = root.window_picker.as_mut().unwrap();
        let id = picker.id.clone();
        picker.stage = Stage::Capturing;
        picker.windows = vec![test_window(), test_window()];
        picker.selected = 1;
        root.finish_window_capture(&id, Mode::Text, Err(window_capture::WINDOW_CHANGED));
        let picker = root.window_picker.as_mut().unwrap();
        assert!(picker.stage == Stage::Pending);
        assert_eq!(picker.error, Some(window_capture::WINDOW_CHANGED));
        assert!(picker.windows.is_empty());
        assert_eq!(picker.selected, 0);

        picker.stage = Stage::Capturing;
        picker.windows.push(test_window());
        root.finish_window_capture(&id, Mode::Text, Err(window_capture::TEXT_FAILED));
        let picker = root.window_picker.as_ref().unwrap();
        assert!(picker.stage == Stage::Ready);
        assert_eq!(picker.error, Some(window_capture::TEXT_FAILED));
        assert_eq!(picker.windows.len(), 1);
        assert_eq!(root.composer.draft, "質問");
    }

    #[test]
    fn picker_stays_closed_on_web_plugins_and_closes_the_usage_page() {
        let home = tempfile::tempdir().unwrap();
        let mut root = RootView::new();
        root.term_base = Some(home.path().to_path_buf());
        root.start_plugins(home.path());
        root.toggle_plugin_enabled("muse").unwrap();
        root.select_plugin("muse").unwrap();
        assert!(root.displaying_web_plugin());
        assert!(root.dispatch(COMMAND).is_err());
        assert!(root.window_picker.is_none());
        assert!(root.displaying_web_plugin());

        root.leave_plugin();
        root.dispatch("usage.open").unwrap();
        assert!(root.usage_page.open);
        root.dispatch(COMMAND).unwrap();
        assert!(!root.usage_page.open);
        assert!(root.window_picker.is_some());
        assert_eq!(root.focus, Focus::Composer);
    }

    #[gpui::test]
    fn picker_yields_keys_to_the_model_menu_and_completion(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let session = super::super::tests::session("picker", "Picker", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![session]);
            root.list.select(0);
            root.open_window_picker().unwrap();
            let picker = root.window_picker.as_mut().unwrap();
            picker.stage = Stage::Ready;
            picker.windows = vec![test_window(), test_window()];
            root
        });
        view.update(cx, |root, cx| {
            root.toggle_composer_menu(composer_controls::ComposerMenu::Model);
            for key in ["up", "down", "enter", "escape"] {
                assert!(!root.window_picker_key(key, cx), "{key}");
            }
            assert!(root.composer_menu.is_some());
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_keystrokes("escape");
        view.update(cx, |root, cx| {
            assert!(root.composer_menu.is_none());
            root.composer.set_draft("/");
            assert!(root.completion_items().len() > 1);
            for key in ["up", "down", "enter", "escape"] {
                assert!(!root.window_picker_key(key, cx), "{key}");
            }
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_keystrokes("down enter");
        view.read_with(cx, |root, _| {
            assert_ne!(root.composer.draft, "/");
            assert!(root.composer.draft.ends_with(' '));
            assert_eq!(root.window_picker.as_ref().unwrap().selected, 0);
        });
    }

    #[gpui::test]
    fn picker_yields_enter_and_escape_to_confirmation_dialogs(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let view = cx.new(|_| {
            let session = super::super::tests::session("picker", "Picker", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![session]);
            root.term_base = Some(home.path().to_owned());
            root.list.select(0);
            root.open_window_picker().unwrap();
            root
        });
        view.update(cx, |root, cx| {
            assert!(root.window_picker_key("enter", cx));
            root.pending_confirm = Some(PendingConfirm {
                command: "folder.remove".into(),
                title: "Confirm removal".into(),
                detail: String::new(),
                thread_keys: Vec::new(),
            });
            for key in ["enter", "escape"] {
                assert!(!root.window_picker_key(key, cx), "pending confirmation: {key}");
            }
            assert!(root.window_picker.is_some());
            root.pending_confirm = None;

            root.open_provider_switch_dialog(ProviderId("claude".into()), "sonnet".into(), None)
                .unwrap();
            for key in ["enter", "escape"] {
                assert!(!root.window_picker_key(key, cx), "provider switch: {key}");
            }
            assert!(root.window_picker.is_some());
            root.close_provider_switch_dialog();
            assert!(root.window_picker_key("escape", cx));
            assert!(root.window_picker.is_none());
        });
    }

    #[test]
    fn capture_adds_editable_text_and_regular_image_attachment() {
        let mut root = RootView::new();
        root.composer.set_draft("質問");
        let image = Attachment {
            path: "window-test.png".into(),
            bytes: 42,
            is_dir: false,
        };
        root.append_window_capture(Some(image.clone()), Some("Editor\nNotes".into()));
        assert_eq!(root.composer.draft, "質問\n\nEditor\nNotes");
        assert_eq!(root.composer.image_paths(), [image.path.clone()]);
        root.composer.detach(&image.path);
        assert!(root.composer.image_paths().is_empty());
        root.commit_input(InputField::Composer, "質問".into(), "質問".len());
        assert_eq!(root.composer.draft, "質問");
    }

    #[test]
    fn switched_draft_generation_and_closed_picker_discard_in_flight_results() {
        let mut root = RootView::new();
        root.open_window_picker().unwrap();
        let old = root.window_picker.as_ref().unwrap().id.clone();
        root.selection_revision += 1;
        root.composer.set_draft("切替先");
        root.finish_window_capture(
            &old,
            Mode::Text,
            Ok(Capture {
                image: None,
                text: Some("old".into()),
            }),
        );
        assert_eq!(root.composer.draft, "切替先");
        root.open_window_picker().unwrap();
        let current = root.window_picker.as_ref().unwrap().id.clone();
        root.finish_window_capture(
            &old,
            Mode::Text,
            Ok(Capture {
                image: None,
                text: Some("closed".into()),
            }),
        );
        root.finish_window_capture(
            &current,
            Mode::Text,
            Ok(Capture {
                image: None,
                text: Some("current".into()),
            }),
        );
        assert_eq!(root.composer.draft, "切替先\n\ncurrent");
        assert!(root.window_picker.is_none());
    }

    #[test]
    fn providers_without_images_can_only_capture_text() {
        assert_eq!(can_capture_mode(Mode::Text, false), Ok(()));
        assert_eq!(can_capture_mode(Mode::Image, false), Err(IMAGE_UNSUPPORTED));
        assert_eq!(can_capture_mode(Mode::Both, false), Err(IMAGE_UNSUPPORTED));
        assert_eq!(can_capture_mode(Mode::Both, true), Ok(()));
    }
}
