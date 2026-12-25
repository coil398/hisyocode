use super::*;

impl RootView {
    pub(in crate::root) fn render_web_plugin_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = self.plugins.selected.clone() else {
            return div().into_any_element();
        };
        let Some(desc) = self.plugins.descriptor(&id) else {
            return div().into_any_element();
        };
        let saved_url = self.plugin_url(&id).unwrap_or_default();
        let dirty = self.plugins.page_url_draft.trim() != saved_url.trim();
        let logo = desc
            .icon
            .as_deref()
            .and_then(|name| provider_logo(name, px(16.)))
            .unwrap_or_else(|| {
                div()
                    .size(px(16.))
                    .flex_shrink_0()
                    .child(icon(Icon::Globe, px(16.), theme.fg[1]))
            });
        let open_id = id.clone();
        let save_id = id.clone();
        let recording = self.plugins.recording.as_ref().map(|recording| recording.elapsed_secs());
        let home_tip = format!("{} のホームへ戻る", desc.name);
        let editing_url = self.plugins.page_editing == Some(InputField::PluginPageUrl);
        let status_chip = self
            .last_error
            .as_deref()
            .map(|err| (err.to_string(), true))
            .or_else(|| self.fill.status.as_deref().map(|note| (note.to_string(), false)));

        div()
            .id("plugin-page-header")
            .debug_selector(|| "plugin-page-header".into())
            .h(crate::theme::TOPBAR_H)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap_1()
            .px(crate::theme::SP_3)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .id("plugin-nav-home")
                    .debug_selector(|| "plugin-nav-home".into())
                    .size(crate::theme::CONTROL_SM_H)
                    .rounded(crate::theme::R_SM)
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(theme.bg[2])))
                    .tooltip(crate::theme::tooltip(home_tip))
                    .child(logo)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.dispatch("plugin.home").err();
                        cx.notify();
                    })),
            )
            .child(
                icon_button(
                    "plugin-nav-back",
                    Icon::ArrowLeft,
                    "戻る",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-nav-back".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugin.back").err();
                    cx.notify();
                })),
            )
            .child(
                icon_button(
                    "plugin-nav-forward",
                    Icon::ArrowRight,
                    "進む",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-nav-forward".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugin.forward").err();
                    cx.notify();
                })),
            )
            .child(
                icon_button(
                    "plugin-nav-reload",
                    Icon::RefreshCw,
                    "再読み込み",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-nav-reload".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugin.reload").err();
                    cx.notify();
                })),
            )
            .child(
                div()
                    .id("plugin-page-url")
                    .debug_selector(|| "plugin-page-url".into())
                    .flex_1()
                    .min_w_0()
                    .h(crate::theme::CONTROL_SM_H)
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded(crate::theme::R_SM)
                    .border_1()
                    .bg(rgb(theme.card))
                    .cursor_text()
                    .border_color(rgb(if editing_url {
                        theme.ring
                    } else {
                        theme.line_strong
                    }))
                    .child(div().flex_1().min_w_0().child(input_field(
                        &self.text_input,
                        InputField::PluginPageUrl,
                        &self.plugins.page_url_draft,
                        "https://...",
                        cx,
                    )))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|root, _, window, cx| {
                            root.plugins.bookmarks_open = false;
                            root.plugins.page_editing = Some(InputField::PluginPageUrl);
                            root.focus_composer();
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        }),
                    ),
            )
            .when(dirty, |bar| {
                bar.child(
                    control_button("plugin-page-url-save", "保存", false, theme)
                        .debug_selector(|| "plugin-page-url-save".into())
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            let draft = root.plugins.page_url_draft.clone();
                            root.last_error = root.save_plugin_url(&save_id, &draft).err();
                            cx.notify();
                        })),
                )
            })
            .when_some(status_chip, |bar, (message, is_error)| {
                bar.child(
                    div()
                        .id("plugin-page-status")
                        .debug_selector(|| "plugin-page-status".into())
                        .max_w(px(260.))
                        .h(crate::theme::CONTROL_SM_H)
                        .px_2()
                        .flex()
                        .items_center()
                        .rounded(crate::theme::R_SM)
                        .border_1()
                        .border_color(rgb(if is_error { theme.danger } else { theme.line }))
                        .bg(rgb(theme.bg[2]))
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(if is_error { theme.danger } else { theme.fg[1] }))
                        .cursor_pointer()
                        .tooltip(crate::theme::tooltip(message.clone()))
                        .child(single_line(message))
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = None;
                            root.fill.status = None;
                            cx.notify();
                        })),
                )
            })
            .when_some(recording.as_ref(), |bar, elapsed| {
                bar.child(
                    div()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(rgb(theme.danger))
                        .flex_shrink_0()
                        .child(format!("{elapsed}秒")),
                )
            })
            .when(cfg!(any(target_os = "macos", windows)), |bar| bar.child(
                icon_button(
                    "plugin-record",
                    Icon::Video,
                    if recording.is_some() { "録画を止めて添付" } else { "操作を録画" },
                    if recording.is_some() { ButtonVariant::Danger } else { ButtonVariant::Ghost },
                    recording.is_some(),
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-record".into())
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.toggle_plugin_recording(window, cx);
                    cx.notify();
                })),
            ))
            .child(
                icon_button(
                    "plugin-bookmarks-toggle",
                    Icon::Bookmark,
                    "ブックマーク",
                    ButtonVariant::Ghost,
                    self.plugins.bookmarks_open,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-bookmarks-toggle".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugin.toggleBookmarks").err();
                    cx.notify();
                })),
            )
            .child(
                icon_button(
                    "plugin-page-open",
                    Icon::ExternalLink,
                    "外部ブラウザで開く",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-page-open".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root.open_plugin_current_url(&open_id).err();
                    cx.notify();
                })),
            )
            .child(self.render_right_panel_toggle(cx))
            .child(
                icon_button(
                    "plugin-page-settings",
                    Icon::Settings,
                    "プラグイン設定",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugin-page-settings".into())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.dispatch("plugins.openSettings").err();
                    cx.notify();
                })),
            )
            .into_any_element()
    }

    pub(in crate::root) fn render_web_plugin_body(&self, menu_right: Option<gpui::Pixels>, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = self.plugins.selected.clone() else {
            return div().into_any_element();
        };
        let Some(desc) = self.plugins.descriptor(&id) else {
            return div().into_any_element();
        };
        let target_url = sidebar_plugins::validate_web_url(&self.plugins.page_url_draft)
            .ok()
            .or_else(|| self.plugin_url(&id))
            .unwrap_or_default();
        let webview_error = self.plugins.webview.borrow().error(&id);
        let obstructed = self.web_plugin_obstructed();

        let embedded = crate::webview::WebViewHost::supports_embedded();
        let fallback = if let Some(err) = webview_error.filter(|_| embedded) {
            let err_open_id = id.clone();
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .p_4()
                .rounded(crate::theme::R_MD)
                .border_1()
                .border_color(rgb(theme.line))
                .bg(rgb(theme.card))
                .child(div().text_color(rgb(theme.danger)).child(err))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            control_button("plugin-webview-retry", "再読み込み", false, theme)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.dispatch("plugin.reload").err();
                                    cx.notify();
                                })),
                        )
                        .child(
                            control_button(
                                "plugin-webview-open-fallback",
                                "ブラウザで開く",
                                true,
                                theme,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.open_plugin_current_url(&err_open_id).err();
                                cx.notify();
                            })),
                        ),
                )
                .into_any_element()
        } else if !embedded {
            let linux_browser_id = id.clone();
            let actions = div().flex().items_center().gap_2();
            #[cfg(all(target_os = "linux", not(test)))]
            let actions = {
                let linux_app_id = id.clone();
                actions.child(
                    control_button("plugin-linux-open-app", "専用ウィンドウで開く", true, theme)
                        .debug_selector(|| "plugin-linux-open-app".into())
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_web_app(&linux_app_id).err();
                            cx.notify();
                        })),
                )
            };
            div()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .p_5()
                .max_w(px(420.))
                .rounded(crate::theme::R_MD)
                .border_1()
                .border_color(rgb(theme.line))
                .bg(rgb(theme.card))
                .child(
                    div()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(desc.name.clone()),
                )
                .when_some(webview_error, |card, error| card.child(hint(error, theme)))
                .child(actions.child(
                    control_button("plugin-linux-open-browser", "ブラウザで開く", false, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_current_url(&linux_browser_id).err();
                            cx.notify();
                        })),
                ))
                .into_any_element()
        } else {
            hint("読み込み中…", theme).into_any_element()
        };

        let drop_id = id.clone();
        let mut inner = div()
            .flex_1()
            .w_full()
            .h_full()
            .min_h_0()
            .relative()
            .when(menu_right.is_none() || obstructed || webview_error.is_some(), |inner| inner.child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .p_4()
                    .child(fallback),
            ));

        if (embedded || cfg!(test))
            && !obstructed
            && webview_error.is_none()
            && !target_url.is_empty()
        {
            let webview = Rc::clone(&self.plugins.webview);
            let root = cx.weak_entity();
            let canvas_id = id.clone();
            let canvas_url = target_url;
            let bg = theme.bg[1];
            inner = inner.child(
                div()
                    .id("plugin-webview-canvas")
                    .debug_selector(|| "plugin-webview-canvas".into())
                    .absolute()
                    .inset_0()
                    .child(
                        gpui::canvas(
                            move |bounds, window, cx| {
                                // Native webviews sit above GPUI menus. Leave the menu area
                                // uncovered while keeping the same page visible next to it.
                                let mut bounds = bounds;
                                if let Some(right) = menu_right {
                                    let inset = (right - bounds.left()).clamp(px(0.), bounds.size.width);
                                    bounds.origin.x += inset;
                                    bounds.size.width -= inset;
                                }
                                webview
                                    .borrow_mut()
                                    .place(&canvas_id, &canvas_url, bounds, window.viewport_size(), bg);
                                crate::webview::WebViewHost::schedule(&webview, root, window, cx);
                            },
                            |_, (), _, _| {},
                        )
                        .size_full(),
                    ),
            );
        }

        let mut body = div()
            .id("plugin-page-body")
            .debug_selector(|| "plugin-page-body".into())
            .flex()
            .flex_col()
            .flex_1()
            .w_full()
            .h_full()
            .min_h_0()
            .relative()
            .border_2()
            .border_color(rgb(theme.bg[1]))
            .bg(rgb(theme.bg[1]))
            .drag_over::<crate::root::DragLink>(move |style, _, _, _| {
                style.border_color(rgb(theme.accent))
            })
            .can_drop(|value, _, _| value.downcast_ref::<crate::root::DragLink>().is_some())
            .on_drop(cx.listener(move |root, link: &crate::root::DragLink, window, cx| {
                root.insert_link_to_web_plugin(&drop_id, &link.text, Some(window.mouse_position()), cx);
            }))
            .child(inner);

        if self.plugins.bookmarks_open {
            body = body.child(self.render_plugin_bookmarks_popover(&id, theme, cx));
        }

        body.into_any_element()
    }

    fn render_plugin_bookmarks_popover(
        &self,
        id: &str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let bookmarks = self
            .plugins
            .config
            .state(id)
            .map_or(&[][..], |state| state.bookmarks.as_slice());
        let plugin_id = id.to_owned();
        let list = if bookmarks.is_empty() {
            div().into_any_element()
        } else {
            div()
                .id("plugin-popover-list")
                .flex()
                .flex_col()
                .gap_1()
                .max_h(px(220.))
                .overflow_y_scroll()
                .children(bookmarks.iter().enumerate().map(|(index, item)| {
                    let open_id = plugin_id.clone();
                    let open_url = item.url.clone();
                    let del_id = plugin_id.clone();
                    div()
                        .id(("plugin-popover-bookmark", index))
                        .flex()
                        .items_center()
                        .gap_2()
                        .px_2()
                        .py_1()
                        .rounded(crate::theme::R_SM)
                        .bg(rgb(theme.bg[1]))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(theme.bg[2])))
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .child(crate::theme::single_line(item.title.clone()))
                                .child(
                                    div()
                                        .text_size(crate::theme::TEXT_MICRO)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(crate::theme::single_line(item.url.clone())),
                                ),
                        )
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root
                                .select_plugin_with_url(&open_id, Some(&open_url))
                                .err();
                            cx.notify();
                        }))
                        .child(
                            icon_close_button(("plugin-bm-del", index), "削除", theme)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    root.last_error =
                                        root.remove_plugin_bookmark(&del_id, index).err();
                                    cx.notify();
                                })),
                        )
                }))
                .into_any_element()
        };

        div()
            .id("plugin-bookmarks-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.plugins.bookmarks_open = false;
                root.plugins.page_editing = None;
                cx.notify();
            }))
            .child(
                div()
                    .id("plugin-bookmarks-popover")
                    .debug_selector(|| "plugin-bookmarks-popover".into())
                    .absolute()
                    .top_2()
                    .right_3()
                    .w(px(380.))
                    .max_w_full()
                    .p_3()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .rounded(crate::theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line_strong))
                    .bg(rgb(theme.card))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(|_, _, _, cx| cx.stop_propagation()),
                    )
                    .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.stop_propagation()))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("ブックマーク"),
                            )
                            .child(
                                icon_close_button("plugin-bookmarks-close", "閉じる", theme).on_click(
                                    cx.listener(|root, _: &ClickEvent, _, cx| {
                                        root.plugins.bookmarks_open = false;
                                        root.plugins.page_editing = None;
                                        cx.notify();
                                    }),
                                ),
                            ),
                    )
                    .child(list)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .pt_1()
                            .border_t_1()
                            .border_color(rgb(theme.line))
                            .child(
                                div()
                                    .id("plugin-bookmark-title")
                                    .w(px(110.))
                                    .h(crate::theme::CONTROL_SM_H)
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .rounded(crate::theme::R_SM)
                                    .border_1()
                                    .bg(rgb(theme.bg[1]))
                                    .cursor_text()
                                    .border_color(rgb(
                                        if self.plugins.page_editing
                                            == Some(InputField::PluginBookmarkTitle)
                                        {
                                            theme.ring
                                        } else {
                                            theme.line_strong
                                        },
                                    ))
                                    .child(input_field(
                                        &self.text_input,
                                        InputField::PluginBookmarkTitle,
                                        &self.plugins.bookmark_title,
                                        "名前",
                                        cx,
                                    ))
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(|root, _, window, cx| {
                                            cx.stop_propagation();
                                            root.plugins.page_editing =
                                                Some(InputField::PluginBookmarkTitle);
                                            root.focus_composer();
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("plugin-bookmark-url")
                                    .flex_1()
                                    .min_w_0()
                                    .h(crate::theme::CONTROL_SM_H)
                                    .px_2()
                                    .flex()
                                    .items_center()
                                    .rounded(crate::theme::R_SM)
                                    .border_1()
                                    .bg(rgb(theme.bg[1]))
                                    .cursor_text()
                                    .border_color(rgb(
                                        if self.plugins.page_editing
                                            == Some(InputField::PluginBookmarkUrl)
                                        {
                                            theme.ring
                                        } else {
                                            theme.line_strong
                                        },
                                    ))
                                    .child(input_field(
                                        &self.text_input,
                                        InputField::PluginBookmarkUrl,
                                        &self.plugins.bookmark_url,
                                        "https://...",
                                        cx,
                                    ))
                                    .on_mouse_down(
                                        gpui::MouseButton::Left,
                                        cx.listener(|root, _, window, cx| {
                                            cx.stop_propagation();
                                            root.plugins.page_editing =
                                                Some(InputField::PluginBookmarkUrl);
                                            root.focus_composer();
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        }),
                                    ),
                            )
                            .child(button(
                                cx,
                                "plugin-bookmark-add",
                                "追加",
                                theme.accent,
                                theme.on_accent,
                                "plugin.addBookmark",
                            )),
                    ),
            )
            .into_any_element()
    }
}
