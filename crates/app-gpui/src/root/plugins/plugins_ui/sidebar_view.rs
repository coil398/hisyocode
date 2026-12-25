use super::*;

impl RootView {
    pub(in crate::root) fn render_plugins_sidebar_section(
        &self,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = Theme::current();
        let visible = self.visible_sidebar_plugins();
        let open = !self.plugins.config.collapsed;
        let (pos_icon, pos_tip) = match self.plugins.config.position {
            SidebarPosition::Top => (Icon::ArrowDown, "プラグインを下へ移動"),
            SidebarPosition::Bottom => (Icon::ArrowUp, "プラグインを上へ移動"),
        };
        let item = SidebarItem::Block(SidebarBlock::Plugins);
        let header = div()
            .id("plugins-group-header")
            .debug_selector(|| "plugins-group-header".into())
            .group("plugins-header")
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .px_1()
            .child(
                drag_handle(
                    workspaces::disclosure_header("plugins-group-toggle", theme, self.keyboard_navigation, cx, |root| {
                        root.toggle_plugins_collapsed()
                    }),
                    item.clone(), "プラグイン", theme,
                )
                .debug_selector(|| "plugins-group-toggle".into())
                .flex()
                .flex_1()
                .min_w_0()
                .items_center()
                .gap_1()
                .px_1()
                .py_1()
                .text_size(crate::theme::TEXT_MICRO)
                .text_color(rgb(theme.fg[1]))
                .child(disclosure_icon(open, theme))
                .child(div().flex_1().min_w_0().child("プラグイン"))
                .children(crate::ui::unread_badge(
                    if open {
                        self.unread.web_total - visible.iter()
                            .map(|desc| u64::from(self.unread.web_count(&desc.id))).sum::<u64>()
                    } else {
                        self.unread.web_total
                    }, theme,
                ))
                .on_mouse_down(gpui::MouseButton::Right, cx.listener(|root, event: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    let web = root.plugins.descriptors.iter()
                        .filter(|desc| desc.kind == PluginKind::WebPage && root.is_plugin_enabled(&desc.id))
                        .map(|desc| desc.id.clone()).collect();
                    root.open_mark_all_menu(Vec::new(), web, event.position);
                    cx.notify();
                }))
                .child(
                    workspaces::sidebar_count(visible.len(), theme),
                ),
            )
            .child(
                icon_button(
                    "plugins-position-toggle",
                    pos_icon,
                    pos_tip,
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugins-position-toggle".into())
                .size(px(22.))
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.toggle_plugins_position().err();
                    cx.notify();
                })),
            )
            .child(
                icon_button(
                    "plugins-hide",
                    Icon::EyeOff,
                    "サイドバーから隠す",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "plugins-hide".into())
                .size(px(22.))
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = root.toggle_plugins_visible().err();
                    cx.notify();
                })),
            );

        let mut root_box = div()
            .id("plugins-group")
            .debug_selector(|| "plugins-group".into())
            .flex()
            .flex_col()
            .w_full()
            .flex_shrink_0()
            .child(reorder_target(header, item, theme, cx));

        if open {
            let children = visible
                .into_iter()
                .map(|desc| match native_plugin(&desc.id) {
                    Some(plugin) => plugin.render_sidebar(self, theme, cx),
                    None => self.render_web_plugin_sidebar_row(desc, theme, cx),
                });
            root_box = root_box.child(div().flex().flex_col().gap_1().w_full().pl(crate::theme::SP_3).children(children));
        }

        root_box.into_any_element()
    }

    pub(super) fn dot_open_button(
        id: &'static str,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        control_button(id, "ChatGPTで開く", false, theme).on_click(
            cx.listener(|root, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                cx.open_url(sidebar_plugins::DOT_URL);
                root.last_error = None;
                cx.notify();
            }),
        )
    }

    fn render_web_plugin_sidebar_row(
        &self,
        desc: &PluginDescriptor,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = desc.id.clone();
        let selected =
            self.displaying_web_plugin() && self.plugins.selected.as_deref() == Some(id.as_str());
        let dot = id == sidebar_plugins::DOT_ID;
        let unread = self.unread.web_count(&id);
        let state = self.plugins.config.state(&id);
        let bookmarks = state.map_or(&[][..], |s| s.bookmarks.as_slice());
        let open_bookmarks = !state.is_some_and(|s| s.collapsed);
        let url = self.plugin_url(&id).unwrap_or_default();
        let host = sidebar_plugins::host_label(&url);
        let logo = desc
            .icon
            .as_deref()
            .and_then(|name| provider_logo(name, px(14.)))
            .unwrap_or_else(|| {
                div()
                    .size(px(14.))
                    .flex_shrink_0()
                    .child(icon(Icon::Globe, px(14.), theme.fg[1]))
            });

        let select_id = id.clone();
        let open_id = id.clone();
        let collapse_id = id.clone();
        let row_id = format!("plugin-row-{id}");
        let row_selector = row_id.clone();
        let open_btn_id = format!("plugin-open-{id}");
        let open_btn_selector = open_btn_id.clone();

        let row = div()
            .id(SharedString::from(row_id))
            .debug_selector(move || row_selector.clone())
            .flex()
            .items_center()
            .gap_1()
            .w_full()
            .min_w_0()
            .px_2()
            .py_1()
            .rounded(crate::theme::R_SM)
            .cursor_pointer()
            .when(selected, |row| row.bg(rgb(theme.bg[2])))
            .when(!selected, |row| {
                row.hover(|style| style.bg(Theme::mix(theme.bg[2], theme.bg[0], 60)))
            })
            .when(!bookmarks.is_empty(), |row| {
                let btn_id = format!("plugin-collapse-{collapse_id}");
                row.child(
                    div()
                        .id(SharedString::from(btn_id))
                        .p_0p5()
                        .rounded(crate::theme::R_XS)
                        .hover(|style| style.bg(rgb(theme.bg[2])))
                        .child(disclosure_icon(open_bookmarks, theme))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            root.last_error = root.toggle_plugin_row_collapsed(&collapse_id).err();
                            cx.notify();
                        })),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .child(logo)
                            .children(if self.unread.web_has_number(&id) {
                                crate::ui::unread_badge(u64::from(unread), theme)
                            } else {
                                (unread > 0).then(|| crate::theme::dot(theme.accent))
                            })
                            .child(
                                crate::theme::single_line(desc.name.clone()).font_weight(
                                    if unread > 0 {
                                        gpui::FontWeight::BOLD
                                    } else if selected {
                                        gpui::FontWeight::SEMIBOLD
                                    } else {
                                        gpui::FontWeight::MEDIUM
                                    },
                                ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .min_w_0()
                            .text_size(crate::theme::TEXT_MICRO)
                            .text_color(rgb(theme.fg[1]))
                            .child(crate::theme::dot(theme.success))
                            .child(crate::theme::single_line(host)),
                    ),
            )
            .when(!dot || url != sidebar_plugins::DOT_URL, |row| {
                row.child(
                    icon_button(
                        SharedString::from(open_btn_id),
                        Icon::ExternalLink,
                        "ブラウザで開く",
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(move || open_btn_selector.clone())
                    .size(px(22.))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        root.last_error = root.open_plugin_default_url(&open_id).err();
                        cx.notify();
                    })),
                )
            })
            .when(dot, |row| {
                row.child(Self::dot_open_button("plugin-open-dot-chatgpt", theme, cx))
            })
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.select_plugin(&select_id).err();
                cx.notify();
            }));

        let row = reorder_handle(row, SidebarItem::Plugin(id.clone()), desc.name.clone(), theme, cx);
        let mut container = div().flex().flex_col().w_full().min_w_0().child(row);
        if !bookmarks.is_empty() && open_bookmarks {
            let plugin_id = id;
            container = container.children(bookmarks.iter().enumerate().map(|(index, item)| {
                let target_url = item.url.clone();
                let open_plugin = plugin_id.clone();
                let item_id = format!("plugin-bookmark-row-{plugin_id}-{index}");
                div()
                    .id(SharedString::from(item_id))
                    .flex()
                    .items_center()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .pl_6()
                    .pr_2()
                    .py_1()
                    .rounded(crate::theme::R_SM)
                    .cursor_pointer()
                    .text_color(rgb(theme.fg[1]))
                    .hover(|style| style.bg(rgb(theme.bg[2])).text_color(rgb(theme.fg[0])))
                    .child(icon(Icon::Bookmark, px(12.), theme.fg[1]))
                    .child(crate::theme::single_line(item.title.clone()).flex_1().text_size(crate::theme::TEXT_XS))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.last_error = root
                            .select_plugin_with_url(&open_plugin, Some(&target_url))
                            .err();
                        cx.notify();
                    }))
            }));
        }
        container.into_any_element()
    }

    pub(in crate::root) fn render_plugins_rail_items(&self, block: SidebarBlock, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let theme = Theme::current();
        let visible = match block {
            SidebarBlock::Plugins => self.visible_sidebar_plugins(),
            SidebarBlock::Hermes => self.plugins.descriptor("hermes").into_iter().collect(),
            SidebarBlock::Workspaces => Vec::new(),
        };
        visible
            .into_iter()
            .map(|desc| {
                if desc.kind == PluginKind::Native {
                    let initial: String = desc.name.chars().take(1).collect();
                    return super::super::command_button_with_tooltip(
                        cx,
                        "sidebar.toggle",
                        &initial,
                        &format!("{} · サイドバーを開く", desc.name),
                        theme,
                    )
                    .id(SharedString::from(format!("{}-rail", desc.id)))
                    .into_any_element();
                }
                let id = desc.id.clone();
                let rail_id = format!("plugin-rail-{id}");
                let rail_selector = rail_id.clone();
                let selected = self.displaying_web_plugin()
                    && self.plugins.selected.as_deref() == Some(id.as_str());
                let initial: String = desc.name.chars().take(1).collect();
                let url = self.plugin_url(&id).unwrap_or_default();
                let mut tip = format!("{} · {}", desc.name, sidebar_plugins::host_label(&url));
                if id == sidebar_plugins::DOT_ID {
                    let key = if cfg!(target_os = "macos") { "⌘" } else { "Ctrl" };
                    tip.push_str(&format!(" · ChatGPTで開く（{key}+クリック）"));
                }
                div()
                    .id(SharedString::from(rail_id))
                    .debug_selector(move || rail_selector.clone())
                    .flex()
                    .items_center()
                    .justify_center()
                    .w(crate::theme::SP_8)
                    .h(crate::theme::SP_8)
                    .rounded(crate::theme::R_MD)
                    .cursor_pointer()
                    .bg(rgb(if selected { theme.bg[2] } else { theme.card }))
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[0]))
                    .hover(|style| style.bg(rgb(theme.bg[2])))
                    .tooltip(crate::theme::tooltip(tip))
                    .child(SharedString::from(initial))
                    .relative()
                    .when(self.unread.web_count(&id) > 0, |row| row
                        .font_weight(gpui::FontWeight::BOLD)
                        .child(crate::theme::dot(theme.accent).absolute().top(px(3.)).left(px(3.))))
                    .child(
                        crate::theme::dot(theme.success)
                            .absolute()
                            .top(px(3.))
                            .right(px(3.)),
                    )
                    .on_click(cx.listener(move |root, event: &ClickEvent, _, cx| {
                        root.last_error = if id == sidebar_plugins::DOT_ID && event.modifiers().secondary() {
                            cx.open_url(sidebar_plugins::DOT_URL);
                            None
                        } else {
                            root.select_plugin(&id).err()
                        };
                        cx.notify();
                    }))
                    .into_any_element()
            })
            .collect()
    }
}
