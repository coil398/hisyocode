use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use gpui::{div, prelude::*, px, rgb, AnyElement, ClickEvent, Context, Div, IntoElement, ParentElement, Pixels, Stateful, Styled, Window};
use hisyocode_core::{
    desktop::app_control::{self, Controller, Target},
    i18n::ui_label,
    sys,
};

use super::{Focus, RootView};
use crate::{
    theme::{font_sans, Theme, CONTROL_SM_H, SP_1, SP_2, SP_3, TEXT_XS},
    ui::{self, ButtonVariant},
};

pub(crate) const MANAGE: &str = "appControl.manage";
pub(super) const TAKE: &str = "appControl.takeOver";
pub(super) const RESUME: &str = "appControl.resume";

pub(crate) const OPEN_LABEL: &str = "アプリ操作を管理";
pub(super) const TAKE_LABEL: &str = "操作を引き取る";
pub(super) const RESUME_LABEL: &str = "AI 操作を再開";

#[derive(Default)]
pub(crate) struct AppControlUi {
    pub(crate) controller: Option<Arc<Controller>>,
    pub(super) open: bool,
    windows: Vec<Target>,
    refresh: bool,
    loading: bool,
    error: Option<&'static str>,
    preview: Option<PathBuf>,
    seen: (bool, bool, u64),
}

impl RootView {
    pub(crate) fn app_control_command(&mut self, command: &str) -> Result<(), String> {
        let controller = self
            .app_control
            .controller
            .as_ref()
            .ok_or(app_control::NOT_READY)?;
        match command {
            MANAGE => {
                self.palette.close();
                self.app_control.open = true;
                self.app_control.refresh = true;
                self.app_control.error = None;
                self.focus = if self.settings.open {
                    Focus::Settings
                } else {
                    Focus::Composer
                };
            }
            TAKE | RESUME => {
                self.app_control.error = controller.set_paused(command == TAKE).err();
                if let Some(error) = self.app_control.error {
                    return Err(error.into());
                }
            }
            _ => unreachable!(),
        }
        Ok(())
    }

    pub(super) fn close_app_control(&mut self) {
        self.app_control.open = false;
        self.app_control.preview = None;
    }

    pub(super) fn refresh_app_control_ui(&mut self, cx: &mut Context<Self>) {
        let Some(controller) = self.app_control.controller.clone() else {
            return;
        };
        let state = (controller.preferences().paused, controller.busy(), controller.history_revision());
        if self.app_control.seen != state {
            let pause_changed = self.app_control.seen.0 != state.0;
            self.app_control.seen = state;
            if self.app_control.open || pause_changed || !controller.preferences().allowed.is_empty() {
                cx.notify();
            }
        }
        if !self.app_control.open
            || self.app_control.loading
            || !std::mem::take(&mut self.app_control.refresh)
        {
            return;
        }
        self.app_control.loading = true;
        cx.spawn(async move |this, cx| {
            let windows = cx
                .background_executor()
                .spawn(async move { controller.available() })
                .await;
            this.update(cx, |root, cx| {
                root.app_control.loading = false;
                match windows {
                    Ok(windows) => root.app_control.windows = windows,
                    Err(error) => {
                        root.app_control.windows.clear();
                        root.app_control.error = Some(error);
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn take_app_control_key(&mut self, stroke: &str) -> bool {
        if self.app_control.controller.is_none() || self.lookup_key(stroke).as_deref() != Some(TAKE)
        {
            return false;
        }
        self.last_error = self.app_control_command(TAKE).err();
        true
    }

    fn app_control_bar_visible(&self) -> bool {
        self.app_control
            .controller
            .as_ref()
            .is_some_and(|controller| {
                let prefs = controller.preferences();
                prefs.paused || !prefs.allowed.is_empty()
            })
    }

    pub(super) fn app_control_bar_height(&self, window: &Window) -> Pixels {
        if self.app_control_bar_visible() {
            CONTROL_SM_H.to_pixels(window.rem_size()) + SP_1 * 2.
        } else {
            px(0.)
        }
    }

    pub(super) fn app_control_toggle(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        if !self.app_control_bar_visible() {
            return None;
        }
        let paused = self.app_control.controller.as_ref()?.preferences().paused;
        let (command, title) = if paused {
            (RESUME, RESUME_LABEL)
        } else {
            (TAKE, TAKE_LABEL)
        };
        Some(
            ui::compact_button(
                "app-control-takeover",
                ui_label(self.fill.prefs.language, title),
                ButtonVariant::Primary,
                false,
                true,
                theme,
            )
            .debug_selector(|| "app-control-takeover".into())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.app_control_command(command).err();
                cx.notify();
            })),
        )
    }

    // Shared with full-screen terminal and Settings so takeover stays visible.
    pub(super) fn wrap_app_control(
        &self,
        body: AnyElement,
        theme: Theme,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let height = self.app_control_bar_height(window);
        let Some(controller) = self
            .app_control
            .controller
            .as_ref()
            .filter(|_| height > px(0.))
        else {
            return body;
        };
        let prefs = controller.preferences();
        let lang = self.fill.prefs.language;
        let status = if prefs.paused {
            app_control::PAUSED
        } else if controller.busy() {
            "AI がアプリを操作しています"
        } else {
            "アプリ操作を許可しています"
        };
        let surface = || {
            div()
                .bg(rgb(theme.bg[1]))
                .text_color(rgb(theme.fg[0]))
                .when_some(font_sans(), |surface, font| surface.font_family(font))
        };
        surface()
            .size_full()
            .flex()
            .flex_col()
            .child(
                surface()
                    .id("app-control-bar")
                    .debug_selector(|| "app-control-bar".into())
                    .h(height)
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .justify_end()
                    .gap(SP_2)
                    .px(SP_3)
                    .py(SP_1)
                    .child(div().text_size(TEXT_XS).child(ui_label(lang, status)))
                    .child(
                        ui::compact_button(
                            "app-control-manage-bar",
                            ui_label(lang, OPEN_LABEL),
                            ButtonVariant::Secondary,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.app_control_command(MANAGE).err();
                                cx.notify();
                            },
                        )),
                    )
                    .children(self.app_control_toggle(theme, cx)),
            )
            .child(div().flex_1().min_h_0().relative().child(body))
            .into_any_element()
    }

    pub(super) fn render_app_control(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let controller = self.app_control.controller.as_ref()?;
        if !self.app_control.open {
            return None;
        }
        let prefs = controller.preferences();
        let history = controller.history();
        let lang = self.fill.prefs.language;
        let label = |ja| ui_label(lang, ja);
        let mut apps = BTreeMap::new();
        for target in &self.app_control.windows {
            apps.entry(target.app_id.clone())
                .or_insert(Some(target.clone()));
        }
        for id in prefs.allowed.keys() {
            apps.entry(id.clone()).or_insert(None);
        }
        let apps_empty = apps.is_empty();
        let mut list = div()
            .id("app-control-list")
            .flex()
            .flex_col()
            .min_h_0()
            .overflow_y_scroll()
            .gap(SP_2)
            .child(ui::section_heading(label("アプリの操作許可"), theme))
            .when(apps_empty, |list| {
                list.child(ui::empty_message(
                    Some(label("操作を許可できるアプリはありません").into()),
                    theme,
                ))
            });
        for (index, (id, target)) in apps.into_iter().enumerate() {
            let allowed = prefs.allowed.contains_key(&id);
            let name = target
                .as_ref()
                .map(|target| target.window().app.clone())
                .or_else(|| prefs.allowed.get(&id).cloned())
                .unwrap_or_default();
            list = list.child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(SP_2)
                    .child(crate::theme::single_line(name))
                    .child(
                        ui::compact_button(
                            ("app-control-allow", index),
                            label(if allowed {
                                "許可を取り消す"
                            } else {
                                "操作を許可"
                            }),
                            ButtonVariant::Secondary,
                            allowed,
                            true,
                            theme,
                        )
                        .debug_selector(move || format!("app-control-allow-{index}"))
                        .on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                if let Some(control) = &root.app_control.controller {
                                    root.app_control.error = if allowed {
                                        control.revoke(&id).err()
                                    } else {
                                        target
                                            .as_ref()
                                            .and_then(|target| control.allow(target).err())
                                    };
                                }
                                cx.notify();
                            },
                        )),
                    ),
            );
        }

        let history_empty = history.is_empty();
        list = list
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(SP_2)
                    .child(ui::section_heading(label("操作履歴"), theme))
                    .when(!history_empty, |row| {
                        row.child(
                            ui::compact_button(
                                "app-control-clear",
                                label("操作履歴を消す"),
                                ButtonVariant::Secondary,
                                false,
                                true,
                                theme,
                            )
                            .debug_selector(|| "app-control-clear".into())
                            .on_click(cx.listener(
                                |root, _: &ClickEvent, _, cx| {
                                    if let Some(controller) = &root.app_control.controller {
                                        controller.clear_history();
                                    }
                                    root.app_control.preview = None;
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            )
            .when(history_empty, |list| {
                list.child(ui::empty_message(
                    Some(label("操作履歴はありません").into()),
                    theme,
                ))
            });
        for (index, row) in history.into_iter().enumerate() {
            let at = format!(
                "{} {}",
                sys::local_date(row.at_ms),
                sys::local_clock(row.at_ms)
            );
            let subject = [row.app.as_str(), row.title.as_str()]
                .into_iter()
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" · ");
            let result = row
                .error
                .map(label)
                .unwrap_or_else(|| label("操作が完了しました"));
            let has_preview = row
                .image
                .as_ref()
                .is_some_and(|path| self.app_control.preview.as_ref() == Some(path));
            list = list.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(SP_1)
                    .child(div().text_size(TEXT_XS).child(at))
                    .child(crate::theme::single_line(subject))
                    .child(div().text_size(TEXT_XS).child(format!(
                        "{} {} · {}",
                        label(row.operation),
                        row.detail,
                        result
                    )))
                    .when_some(row.observation_error, |item, error| {
                        item.child(div().text_size(TEXT_XS).child(label(error)))
                    })
                    .when_some(row.image, |item, path| {
                        item.child(
                            ui::compact_button(
                                ("app-control-image", index),
                                label(if has_preview {
                                    "画像を閉じる"
                                } else {
                                    "操作画像を見る"
                                }),
                                ButtonVariant::Secondary,
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener({
                                let path = path.clone();
                                move |root, _: &ClickEvent, _, cx| {
                                    root.app_control.preview = (!has_preview).then(|| path.clone());
                                    cx.notify();
                                }
                            })),
                        )
                        .when(has_preview, |item| {
                            item.child(
                                gpui::img(path)
                                    .w_full()
                                    .h(gpui::rems(16.))
                                    .object_fit(gpui::ObjectFit::Contain),
                            )
                        })
                    }),
            );
        }
        Some(
            div()
                .id("app-control-dialog")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ui::modal_surface(theme)
                        .w(gpui::rems(36.))
                        .max_w_full()
                        .max_h(gpui::relative(0.90))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(SP_2)
                                .child(ui::section_heading(label("アプリ操作"), theme))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(SP_2)
                                        .child(
                                            ui::compact_button(
                                                "app-control-refresh",
                                                label("アプリ一覧を更新"),
                                                ButtonVariant::Secondary,
                                                false,
                                                !self.app_control.loading,
                                                theme,
                                            )
                                            .on_click(
                                                cx.listener(|root, _: &ClickEvent, _, cx| {
                                                    root.app_control.error = None;
                                                    root.app_control.refresh = true;
                                                    cx.notify();
                                                }),
                                            ),
                                        )
                                        .child(
                                            ui::icon_close_button(
                                                "app-control-close",
                                                label("閉じる"),
                                                theme,
                                            )
                                            .on_click(
                                                cx.listener(|root, _: &ClickEvent, _, cx| {
                                                    root.close_app_control();
                                                    cx.notify();
                                                }),
                                            ),
                                        ),
                                ),
                        )
                        .when_some(self.app_control.error, |dialog, error| {
                            dialog.child(ui::error_banner_shell(theme).child(label(error)))
                        })
                        .child(list),
                )
                .into_any_element(),
        )
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use gpui::{px, size, Modifiers, TestAppContext};
    use hisyocode_core::{
        desktop::app_control::{Action, Bounds, Driver, Observation},
        ui_prefs::UiLanguage,
    };

    struct FakeDesktop(Target);
    impl Driver for FakeDesktop {
        fn windows(
            &self,
            check: &dyn Fn() -> Result<(), &'static str>,
        ) -> Result<Vec<Target>, &'static str> {
            check()?;
            Ok(vec![self.0.clone()])
        }

        fn observe(
            &self,
            _: &Target,
            _: &dyn Fn() -> Result<(), &'static str>,
        ) -> Result<Observation, &'static str> {
            unreachable!()
        }

        fn act(
            &self,
            _: &Target,
            _: &Action,
            check: &dyn Fn() -> Result<(), &'static str>,
        ) -> Result<(), &'static str> {
            check()
        }
    }

    pub(in crate::root) fn app_control_fixture(
        home: &std::path::Path,
    ) -> (Arc<Controller>, Target) {
        let target = Target::new(
            serde_json::from_str(
                r#"{"id":42,"pid":123,"app":"Editor","title":"Document","front":true}"#,
            )
            .unwrap(),
            "editor",
            Bounds {
                x: 0,
                y: 0,
                width: 100,
                height: 100,
            },
        );
        let control = app_control::register_driver(home, FakeDesktop(target.clone()));
        (control, target)
    }

    #[gpui::test]
    fn sidebar_thread_menu_uses_window_coordinates_with_app_control_bar(cx: &mut TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (control, target) = app_control_fixture(home.path());
        control.allow(&target).unwrap();
        let anchor = gpui::point(px(140.), px(180.));
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.app_control.controller = Some(control);
            root.show_sidebar_context(
                super::super::SidebarContext::Thread(super::super::ThreadKey("@test".into())),
                anchor,
            );
            root
        });
        cx.simulate_resize(size(px(1080.), px(780.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("app-control-bar").unwrap().size.height > px(0.));
        assert_eq!(
            cx.debug_bounds("sidebar-thread-menu").unwrap().origin,
            anchor
        );
    }

    #[gpui::test]
    fn settings_palette_takeover_history_and_english_use_the_same_controller(
        cx: &mut TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let (control, target) = app_control_fixture(home.path());
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::new();
            root.app_control.controller = Some(control.clone());
            root.app_control.windows = vec![target];
            root.dispatch("settings.open").unwrap();
            root
        });
        cx.simulate_resize(size(px(1080.), px(780.)));
        let draw =
            |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            draw(cx);
            let bounds = cx
                .debug_bounds(selector)
                .unwrap_or_else(|| panic!("Missing {selector}"));
            cx.simulate_click(bounds.center(), Modifiers::default());
        };
        click(cx, "settings-nav-app-control");
        assert!(view.read_with(cx, |root, _| root.app_control.open));
        click(cx, "app-control-allow-0");
        assert!(control.preferences().allowed.contains_key("editor"));
        click(cx, "app-control-takeover");
        assert!(control.preferences().paused);
        click(cx, "app-control-takeover");
        assert!(!control.preferences().paused);

        let action = Action::Key {
            key: "Enter".into(),
        };
        control
            .run(42, 123, Some(&action), false, &|| true)
            .unwrap();
        click(cx, "app-control-clear");
        assert!(control.history().is_empty());
        click(cx, "app-control-allow-0");
        assert!(control.preferences().allowed.is_empty());

        view.update(cx, |root, cx| {
            root.close_app_control();
            root.fill.prefs.language = UiLanguage::En;
            for (command, query, label) in [
                (TAKE, "take over app control", "Take over app control"),
                (RESUME, "resume ai app control", "Resume AI app control"),
                (MANAGE, "manage app control", "Manage app control"),
            ] {
                root.dispatch("palette.open").unwrap();
                root.palette.edit_query(query.into());
                root.palette
                    .refresh_pane_commands(UiLanguage::En, |id| id == command);
                assert_eq!(root.palette.selected_item().unwrap().label, label);
                root.submit_palette().unwrap();
                assert_eq!(control.preferences().paused, command == TAKE);
            }
            cx.notify();
        });
        assert!(view.read_with(cx, |root, _| root.app_control.open));
        click(cx, "app-control-allow-0");
        assert!(control.preferences().allowed.contains_key("editor"));
        assert_eq!(ui_label(UiLanguage::En, "操作履歴"), "Activity history");
        assert_eq!(
            ui_label(UiLanguage::En, app_control::PAUSED),
            "You have control"
        );
    }
}
