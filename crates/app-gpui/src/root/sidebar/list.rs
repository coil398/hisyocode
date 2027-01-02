use super::*;

fn list_loading_dot(theme: Theme) -> gpui::Div {
    div().size(px(4.)).rounded_full().bg(rgb(theme.fg[2]))
}

fn list_loading_indicator(theme: Theme) -> impl IntoElement {
    div()
        .id("list-loading")
        .debug_selector(|| "list-loading".into())
        .flex().items_center().flex_shrink_0().gap_1().whitespace_nowrap()
        .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[2]))
        .child(list_loading_dot(theme))
        .child("読み込み中…")
}

impl RootView {
    pub(crate) fn drag_sidebar(&mut self, event: &gpui::MouseMoveEvent) -> bool {
        let Some((start, width)) = self.sidebar_drag else { return false };
        if !event.dragging() {
            self.finish_sidebar_drag();
            return false;
        }
        let next = (width as f32 + f32::from(event.position.x - start)).round() as u32;
        self.fill.sidebar.width = hisyocode_core::settings::sidebar_layout::clamp_width(next);
        true
    }

    pub(crate) fn finish_sidebar_drag(&mut self) {
        if let Some((_, original)) = self.sidebar_drag.take() {
            if original != self.fill.sidebar.width {
                self.last_error = self.save_sidebar_width().err();
            }
        }
    }

    pub(crate) fn save_sidebar_width(&mut self) -> Result<(), String> {
        let _span = ui_diagnostics::span("preferences.sidebar");
        self.fill.sidebar.collapsed = self.sidebar.collapsed;
        self.save_sidebar_layout()
    }

    pub(in crate::root) fn sidebar_width(&self, available: f32) -> f32 {
        if self.sidebar.collapsed {
            48.
        } else if self.panel_tab().is_some() {
            (self.fill.sidebar.width as f32).min(available - project_files::MIN_WIDTH - 220.)
        } else {
            self.fill.sidebar.width as f32
        }
    }

    pub(in crate::root) fn render_list(
        &self,
        width: f32,
        row_heights: [gpui::Pixels; 2],
        animate: bool,
        index: &SidebarIndex,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        if self.sidebar.collapsed {
            return self.render_rail(index, cx).into_any_element();
        }
        let (section_list, parents, children) = index.view();
        let unread = index.unread(&self.unread);
        let statuses = &index.statuses;
        let sidebar = div()
            .id("sidebar")
            .flex()
            .flex_col()
            .w(px(width))
            .h_full()
            .flex_shrink_0()
            .bg(rgb(theme.bg[0]))
            .border_r_1()
            .border_color(rgb(theme.line))
            .text_color(rgb(theme.fg[0]))
            .can_drop(|value, _, _| value.downcast_ref::<ExternalPaths>().is_some())
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                let _ = this.open_dropped_paths(paths.paths());
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .h(crate::theme::TOPBAR_H)
                    .flex_shrink_0()
                    .px(crate::theme::SP_3)
                    .border_b_1()
                    .border_color(rgb(theme.line))
                    .child(div().flex().items_center().flex_shrink_0().gap(crate::theme::SP_1)
                        .child(gpui::img(crate::theme::logo()).size(crate::theme::SP_4))
                        .when(width >= 240., |logo| logo.child(div().text_size(crate::theme::TEXT_XS)
                            .font_weight(gpui::FontWeight::MEDIUM).child(hisyocode_core::app_name()))))
                    .child(
                        dispatch_icon_button(cx, "new-thread", Icon::Plus, self.label("新規スレッド"), "thread.new", theme)
                            .size(crate::theme::CONTROL_H),
                    )
                    .child(dispatch_icon_button(cx, "sidebar-import-terminal", Icon::Terminal,
                        terminal_history_ui::LABEL, terminal_history_ui::COMMAND, theme)
                        .size(crate::theme::CONTROL_H))
                    .child(
                        crate::ui::button_shell("search", ButtonVariant::Ghost, false, true, theme)
                            .debug_selector(|| "sidebar-search".into())
                            .flex_1().justify_between()
                            .gap(crate::theme::SP_1)
                            .h(crate::theme::CONTROL_H)
                            .px(crate::theme::SP_2)
                            .tooltip(crate::theme::tooltip(self.label("スレッドとコマンドを検索")))
                            .min_w_0().overflow_hidden().whitespace_nowrap()
                            .child(div().flex().flex_1().items_center().gap_1().min_w_0().overflow_hidden()
                                .child(crate::ui::icon(crate::ui::Icon::Search, px(13.), theme.fg[1]).flex_shrink_0())
                                // 狭いときは文字を出さず、虫眼鏡だけにする（文字を縦に折り返さない）。
                                .when(width >= 200., |label| label.child(crate::theme::single_line(self.label("検索")).text_size(crate::theme::TEXT_XS)
                                    .debug_selector(|| "sidebar-search-label".into()))))
                            .when(width >= 240., |button| {
                                button.child(crate::ui::kbd_badge(
                                    if cfg!(target_os = "macos") { "⌘K" } else { "Ctrl+K" },
                                    theme,
                                ))
                            })
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                let _ = this.dispatch("palette.open");
                                cx.notify();
                            })),
                    )
            );
        let mut list = div()
            .id("sidebar-list")
            .tab_index(1)
            .tab_stop(false)
            .tab_group()
            .flex()
            .flex_col()
            .gap(crate::theme::SP_HALF)
            .px(crate::theme::SP_2)
            .pb(crate::theme::SP_3)
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll);
        let blocks = self.sidebar_blocks();
        let workspace_at = blocks.iter().position(|block| *block == SidebarBlock::Workspaces).unwrap();
        let (before, after) = (&blocks[..workspace_at], &blocks[workspace_at + 1..]);
        for (i, &block) in before.iter().enumerate() {
            list = list.child(
                div()
                    .flex_shrink_0()
                    .when(i + 1 == before.len(), |block| block
                        .pb_1().mb_1().border_b_1().border_color(rgb(theme.line)))
                    .child(self.render_sidebar_plugin_block(block, theme, cx)),
            );
        }
        let mut group_summaries = BTreeMap::<&str, session_groups_ui::GroupSummary>::new();
        for (name, _, keys) in section_list {
            if let Some(group) = workspaces::sidebar_group(name) {
                let summary = group_summaries.entry(group).or_default();
                let is_custom = session_groups_ui::is_group(group);
                summary.count += if is_custom {
                    keys.iter().filter(|key| !parents.contains_key(*key)).count()
                } else {
                    keys.len()
                };
                if !self.sidebar_group_open(group) {
                    if is_custom {
                        summary.running |= keys.iter().any(|key| !parents.contains_key(key) && statuses.get(key) == RowStatus::Running);
                        summary.attention |= keys.iter().any(|key| {
                            !parents.contains_key(key)
                                && (statuses.pending(key) || matches!(statuses.get(key), RowStatus::Attention(_)))
                        });
                    } else {
                        summary.attention |= Self::section_has_pending(keys, parents, statuses);
                    }
                }
                summary.unread = unread.groups.get(group).copied().unwrap_or(0);
            }
        }
        let session_groups_summary = group_summaries.iter()
            .filter(|(name, _)| session_groups_ui::is_group(name))
            .fold(session_groups_ui::GroupSummary::default(), |mut acc, (_, next)| {
                acc.count += next.count;
                acc.running |= next.running;
                acc.attention |= next.attention;
                acc.unread += next.unread;
                acc
            });
        let workspace_summary = self.workspace_grouped().then(|| {
            group_summaries.iter().filter(|(name, _)| name.starts_with("workspace:"))
                .fold((0, false), |(count, attention), (_, next)| {
                    (count + next.count, attention || (self.workspaces.all_collapsed && next.attention))
                })
        }).filter(|_| !self.workspaces.workspaces.is_empty());
        let (project_count, project_attention) = group_summaries.iter()
            .filter(|(name, _)| projects::is_group(name))
            .fold((0, false), |(count, attention), (_, next)|
                (count + next.count, attention || next.attention));
        let project_unread = unread.groups.iter().filter(|(name, _)| projects::is_group(name))
            .map(|(_, count)| count).sum();
        list = list.child(self.groups_sidebar_heading(session_groups_summary, theme, cx));
        let mut projects_heading_pending = true;
        let mut workspace_heading_pending = true;
        let reveal = self.reveal_sidebar_selection.replace(false);
        let reveal_archive = self.reveal_sidebar_archive.replace(false);
        let mut item_index = 1 + before.len();
        let mut bottom_spacer_inserted = false;
        let mut list_loading = self.initial_list_loading_indicator();
        let now = cx.background_executor().now();
        let mut folds = self.sidebar_folds.borrow_mut();
        if folds.len() > section_list.len() {
            let sections: BTreeSet<_> = section_list.iter().map(|(name, _, _)| name.as_str()).collect();
            folds.retain(|name, _| sections.contains(name.as_str()));
        }
        let mut previous_rows = self.sidebar_rows_seen.borrow_mut();
        let mut current_rows = BTreeMap::new();
        if !section_list.is_empty() || list_loading {
            let selected_key = self.displayed_key();
            let selected_workspace = self.current_workspace().map(|workspace| workspace.id);
            for (name, label, keys) in section_list {
                if projects_heading_pending && !session_groups_ui::is_group(name) {
                    list = list.child(self.projects_sidebar_heading(project_count, project_attention, project_unread, theme, cx));
                    item_index += 1;
                    projects_heading_pending = false;
                }
                if workspace_heading_pending && !session_groups_ui::is_group(name) && !projects::is_group(name) {
                    list = list.child(self.workspace_sidebar_heading(workspace_summary, unread.workspaces, theme, cx));
                    item_index += 1;
                    workspace_heading_pending = false;
                }
                let archived = name == ARCHIVE_SECTION;
                let bottom_section = name == DONE_SECTION || archived;
                if name == DONE_SECTION && keys.is_empty() {
                    continue;
                }
                if archived && keys.is_empty() {
                    continue;
                }
                if archived {
                    if std::mem::take(&mut list_loading) {
                        list = list.child(div().px(crate::theme::SP_2).pt(crate::theme::SP_3)
                            .child(list_loading_indicator(theme)));
                        item_index += 1;
                    }
                }
                if bottom_section && !bottom_spacer_inserted {
                    list = list.child(div().flex_1().flex_shrink_0());
                    item_index += 1;
                    bottom_spacer_inserted = true;
                    if archived && reveal_archive {
                        self.sidebar_scroll.scroll_to_top_of_item(item_index);
                    }
                }
                let group = workspaces::sidebar_group(name);
                let visible = self.sidebar_section_visible(name);
                let open_section = visible && self.section_open(name);
                let fold = folds.entry(name.clone()).or_insert(SidebarFold {
                    open: open_section, started: now, from: if open_section { 1. } else { 0. },
                });
                if fold.open != open_section {
                    *fold = SidebarFold { open: open_section, started: now, from: fold.progress(now).0 };
                }
                if !animate || reveal || reveal_archive {
                    fold.from = if fold.open { 1. } else { 0. };
                }
                let (portion, moving) = fold.progress(now);
                let moving = animate && moving && fold.from != if fold.open { 1. } else { 0. };
                if !visible && !moving {
                    continue;
                }
                if group == Some(name.as_str()) {
                    let summary = group_summaries[name.as_str()];
                    item_index += 1;
                    if session_groups_ui::is_group(name) {
                        list = list.child(self.session_group_header(name.clone(), label.clone(), summary, theme, cx));
                    } else {
                        list = list.child(self.sidebar_group_header(name.clone(), label.clone(), (summary.count, summary.attention, summary.unread), selected_workspace, index.project_pins.contains(name), theme, cx));
                    }
                    continue;
                }
                let remote = self.remotes.iter().find(|remote| &remote.section() == name);
                let is_remote = remote.is_some();
                let count = keys.iter().filter(|key| !parents.contains_key(*key)).count();
                if count == 0 && !is_remote && !archived {
                    continue;
                }
                let toggle_section = name.clone();
                let menu_section = name.clone();
                if visible && self.sidebar_section_heading(name, open_section) {
                    item_index += 1;
                    list = list.child(
                        workspaces::disclosure_header(
                            SharedString::from(format!("section-{name}")), theme, self.keyboard_navigation, cx,
                            move |this| this.toggle_sidebar_section(&toggle_section),
                        )
                            .debug_selector(|| format!("section-{name}"))
                            .flex().justify_between().gap_1()
                            .px(crate::theme::SP_2)
                            .when(group.is_some(), |header| header.ml(crate::theme::SP_3))
                            .when(group.is_none(), |header| header.mt_1())
                            .text_size(crate::theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .items_center()
                            .child(disclosure_icon(open_section, theme))
                            .child(crate::theme::single_line(remote.map_or_else(|| {
                                let caption = Sidebar::section_label(name);
                                if label != caption {
                                    label.clone()
                                } else {
                                    self.label(caption).to_owned()
                                }
                            }, |remote| remote.remote.name.clone())).flex_1())
                            .when(std::mem::take(&mut list_loading), |header| {
                                header.child(list_loading_indicator(theme))
                            })
                            .when_some(remote, |header, remote| header.child(div().flex_shrink_0().whitespace_nowrap()
                                .child(remote.connection_label())))
                            .when(!open_section && Self::section_has_pending(keys, parents, statuses), |header| {
                                header.child(workspaces::attention_dot(name, theme))
                            })
                            .when(!open_section, |header| header.children(
                                crate::ui::unread_badge(unread.sections.get(name).copied().unwrap_or(0), theme)
                            ))
                            .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                                cx.stop_propagation();
                                root.open_section_read_menu(Some(&menu_section), event.position);
                                cx.notify();
                            }))
                            .when(count > 0, |header| header.child(
                                workspaces::sidebar_count(count, theme)
                                    .debug_selector(|| format!("section-count-{name}-{count}"))
                            )),
                    );
                }
                let rows = self.expanded_section_rows(keys, parents, children, statuses, open_section || moving);
                for (_, key, depth, kid_count, open) in &rows {
                    let selected = selected_key.as_ref() == Some(key);
                    if selected && reveal && !reveal_archive {
                        self.sidebar_scroll.scroll_to_item(item_index);
                    }
                    item_index += 1;
                    let status = self.sidebar_filter.switch_status(key).unwrap_or_else(|| statuses.get(key));
                    let active_key = self.active_switch_key(key);
                    let has_subtitle = self.sidebar_thread_has_subtitle(active_key, self.sidebar_session(active_key), status);
                    let row_height = row_heights[usize::from(has_subtitle)];
                    let spec = SidebarThreadRow {
                        key: key.clone(), depth: *depth, kid_count: *kid_count, open: *open,
                        unread_children: unread.children.get(key).copied().unwrap_or(0),
                        selected, archived, status,
                    };
                    let indent = crate::theme::SP_3 * (1 + (*depth).min(3)) as f32;
                    let started = previous_rows.as_ref().map_or(now - crate::theme::MOTION_BASE, |rows| {
                        rows.get(key).copied().unwrap_or(now)
                    });
                    if open_section {
                        current_rows.insert(key.clone(), started);
                    }
                    let row_entrance = animate && !reveal && open_section && !moving
                        && now.saturating_duration_since(started) < crate::theme::MOTION_BASE;
                    let portion = if row_entrance {
                        SidebarFold { open: true, started, from: 0. }.progress(now).0
                    } else { portion };
                    list = list.child(Self::visible_sidebar_row(
                        cx, row_height, portion, moving || row_entrance, move |root, cx| {
                            if root.refresh.initial_provider_unchecked.contains(&spec.key) {
                                root.refresh.initial_provider_pending.insert(spec.key.clone());
                            }
                            root.render_sidebar_thread(&spec, has_subtitle, theme, row_height, portion, cx)
                        },
                    ).ml(indent));

                }
            }
        }
        if projects_heading_pending {
            list = list.child(self.projects_sidebar_heading(project_count, project_attention, project_unread, theme, cx));
        }
        if workspace_heading_pending {
            list = list.child(self.workspace_sidebar_heading(workspace_summary, unread.workspaces, theme, cx));
        }
        if !self.initial_list_pending() || !current_rows.is_empty() {
            *previous_rows = Some(current_rows);
        }
        if list_loading {
            list = list.child(div().px(crate::theme::SP_2).pt(crate::theme::SP_3)
                .child(list_loading_indicator(theme)));
        }
        sidebar
            .relative()
            .child(self.render_sidebar_toolbar(theme, cx))
            .child(list)
            .when(!after.is_empty(), |sidebar| {
                sidebar.child(
                    div()
                        .id("plugins-bottom-dock")
                        .flex_shrink_0()
                        .flex().flex_col().gap(crate::theme::SP_HALF)
                        .max_h(px(300.))
                        .overflow_y_scroll()
                        .track_scroll(&self.plugins.bottom_scroll)
                        .px(crate::theme::SP_2)
                        .py_1()
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .children(after.iter().map(|&block| self.render_sidebar_plugin_block(block, theme, cx))),
                )
            })
            .child(self.sidebar_footer(false, width, theme, cx))
            .child(div().id("sidebar-resize").debug_selector(|| "sidebar-resize".into())
                .absolute().top_0().bottom_0().right_0().w(px(5.))
                .cursor(gpui::CursorStyle::ResizeLeftRight)
                .hover(|edge| edge.bg(rgb(theme.line_strong)))
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                    if event.click_count == 2 {
                        root.sidebar_drag = None;
                        root.fill.sidebar.width = hisyocode_core::settings::sidebar_layout::DEFAULT_WIDTH;
                        root.last_error = root.save_sidebar_width().err();
                    } else {
                        root.sidebar_drag = Some((event.position.x, width.round() as u32));
                    }
                    cx.notify();
                })))
            .into_any_element()
    }

    fn visible_sidebar_row(
        cx: &Context<Self>,
        height: gpui::Pixels,
        portion: f32,
        moving: bool,
        render: impl FnOnce(&mut Self, &mut Context<Self>) -> gpui::AnyElement + 'static,
    ) -> impl IntoElement + Styled {
        let root = cx.weak_entity();
        gpui::canvas(move |bounds, window, cx| {
            let natural = Bounds::new(bounds.origin, size(bounds.size.width, height));
            if !window.content_mask().bounds.intersects(&natural) {
                return None;
            }
            if moving {
                window.request_animation_frame();
            }
            if portion == 0. {
                return None;
            }
            let mask = (portion < 1.).then_some(gpui::ContentMask { bounds });
            let mut row = root.update(cx, |root, cx| render(root, cx)).ok()?;
            window.with_content_mask(mask.clone(), |window| row.prepaint_as_root(bounds.origin, size(
                gpui::AvailableSpace::Definite(bounds.size.width), gpui::AvailableSpace::MinContent,
            ), window, cx));
            Some((row, mask))
        }, |_, row, window, cx| {
            if let Some((mut row, mask)) = row {
                window.with_content_mask(mask, |window| row.paint(window, cx));
            }
        }).h(height * portion).flex_shrink_0()
    }

    pub(in crate::root) fn sidebar_section_visible(&self, name: &str) -> bool {
        !(name.starts_with("workspace:") && self.workspaces.all_collapsed
            || projects::is_group(name) && self.workspaces.collapsed_sections.contains(projects::PROJECTS_SECTION)
            || session_groups_ui::is_group(name) && self.session_groups.all_collapsed)
            && workspaces::sidebar_group(name).is_none_or(|group| group == name || self.sidebar_group_open(group))
    }

    pub(in crate::root) fn sidebar_section_heading(&self, name: &str, open: bool) -> bool {
        if session_groups_ui::is_members_section(name) {
            return false;
        }
        let status = name.rsplit_once('/').map_or(name, |(_, status)| status);
        status != "coordinator" && (name.starts_with("workspace:") || projects::is_group(name)
            || status != "working" || self.fill.prefs.show_working || !open)
    }

    pub(in crate::root) fn sidebar_thread_has_subtitle(
        &self, key: &ThreadKey, session: Option<&Session>, status: RowStatus,
    ) -> bool {
        if self.sidebar.store.threads.get(key).is_some_and(|meta| !meta.labels.is_empty()) {
            return true;
        }
        self.sidebar_thread_status_line(key, session, status, false).0
    }

    pub(in crate::root) fn sidebar_thread_subtitle(
        &self, key: &ThreadKey, session: Option<&Session>, status: RowStatus,
    ) -> String {
        let (_, base) = self.sidebar_thread_status_line(key, session, status, true);
        let labels = self.sidebar.store.threads.get(key).map_or_else(String::new, |meta| {
            meta.labels.iter().map(|label| format!("#{label}")).collect::<Vec<_>>().join(" ")
        });
        match (base.is_empty(), labels.is_empty()) {
            (_, true) => base,
            (true, false) => labels,
            (false, false) => format!("{base}  {labels}"),
        }
    }

    fn sidebar_thread_status_line(
        &self, key: &ThreadKey, session: Option<&Session>, status: RowStatus, format: bool,
    ) -> (bool, String) {
        if matches!(status, RowStatus::Attention(_)) {
            return if format {
                let reason = status.reason().unwrap_or_default();
                (!reason.is_empty(), reason)
            } else {
                (true, String::new())
            };
        }
        let Some(session) = session else { return (false, String::new()) };
        if status == RowStatus::Running {
            if let Some(text) = session.turns.last().and_then(hisyocode_core::session::tool_view::turn_activity_status) {
                return (true, if format { text.to_owned() } else { String::new() });
            }
            if let Some(activity) = session_list::session_activity(session) {
                return (true, if format { activity.text } else { String::new() });
            }
        }
        let Some(id) = session.model.model.as_deref().filter(|id| !id.trim().is_empty()) else {
            return (false, String::new());
        };
        let provider = session_list::runtime_name(&session.agent);
        let remote = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':'))
            .and_then(|(remote, _)| self.remotes.iter().find(|panel| panel.remote.id == remote));
        let (catalog, location, configured) = if let Some(remote) = remote {
            (&remote.models, session.location.clone().unwrap_or_default(), None)
        } else {
            (&self.models, self.live.session_location(session), self.frame_data().defaults.provider(provider, &self.models).model)
        };
        let models = catalog.get(provider, &location).map(|list| list.models.as_slice()).unwrap_or_default();
        let current = models.iter().find(|model| model.matches_id(id));
        let differs = if let Some(default) = configured.as_deref().filter(|id| !id.trim().is_empty()) {
            id != default && !current.is_some_and(|model| model.matches_id(default))
        } else {
            models.iter().find(|model| model.is_default).is_some_and(|model| !model.matches_id(id))
        };
        if differs {
            (true, if format { catalog.display_name(provider, &location, id).to_owned() } else { String::new() })
        } else {
            (false, String::new())
        }
    }

    fn render_sidebar_thread(&self, spec: &SidebarThreadRow, has_subtitle: bool, theme: Theme, height: gpui::Pixels, opacity: f32, cx: &mut Context<Self>) -> gpui::AnyElement {
        let SidebarThreadRow { key, depth, kid_count, unread_children, open, selected, archived,
            status } = spec;
        let (selected, archived, status) = (*selected, *archived, self.sidebar_filter.switch_status(key).unwrap_or(*status));
        let session = self.sidebar_session(key);
        let active = session.map(|session| self.active_switch_session(session));
        let subtitle = if has_subtitle {
            let active_key = self.active_switch_key(key);
            self.sidebar_thread_subtitle(active_key, self.sidebar_session(active_key), status)
        } else {
            String::new()
        };
        let unread = self.thread_unread(key);
        let pinned = self.remote_sidebar_state(key).map_or_else(
            || self.sidebar.store.threads.get(key).is_some_and(|meta| meta.pin.is_some()), |state| state.pin.is_some(),
        );
        let title = session.map(|session| self.presented_title(session)).unwrap_or_else(|| {
            key.0.rsplit(':').next().unwrap_or(&key.0)
        }).to_owned();
        let drag_label = title.clone();
        let row_key = key.clone();
        let menu_key = key.clone();
        let marked = self.marked.contains(key);
        let rename_input = self.sidebar_rename_row(key, cx);
        let row_id = SharedString::from(format!("thread-{}", key.0));
        let row = div()
            .id(row_id.clone())
            .group(row_id.clone())
            .debug_selector(|| format!("thread-{}", key.0))
            .flex()
            .items_center()
            .gap_2()
            .h(height)
            .relative()
            .px(crate::theme::SP_2)
            .py(if subtitle.is_empty() { crate::theme::SP_HALF } else { crate::theme::SP_1 })
            .rounded(crate::theme::R_SM)
            .cursor_pointer()
            .border_1()
            .border_color(gpui::transparent_black())
            .transition_colors(crate::theme::MOTION_FAST, crate::theme::ease_out,
                |cx| !crate::theme::reduce_motion(cx))
            .when(selected || marked, |row| row.bg(rgb(theme.bg[2])))
            .when(marked && !selected, |row| row.border_color(rgb(theme.line_strong)))
            .when(selected && self.focus == Focus::List && self.keyboard_navigation && !self.list_stop_focused,
                |row| row.border_color(rgb(theme.ring)))
            .when(!selected, |row| row.hover(|style| style.bg(rgb(theme.bg[2]))))
            .when(*depth > 0, |row| row.child(
                div().absolute().top_0().bottom_0().left(-crate::theme::SP_2)
                    .w(px(1.)).bg(rgb(theme.line))
                    .debug_selector(|| format!("thread-guide-{}", key.0)),
            ))
            .text_color(rgb(theme.fg[0]))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                this.click_thread_row(&row_key, event, window, cx);
                cx.notify();
            }))
            .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                this.show_thread_context(menu_key.clone(), event.position);
                cx.notify();
            }));
        let trailing = match status {
            RowStatus::Running => {
                let shimmer = opacity == 1. && self.can_paint_over_main_view() && !crate::theme::reduce_motion(cx);
                let sleeping = active.and_then(session_list::sleeping_since).map(|since| crate::theme::single_line(
                    hisyocode_core::session::tool_view::sleeping_text(since, self.sidebar.now_ms),
                ).text_color(rgb(theme.fg[2])));
                let elapsed = active.and_then(session_list::active_turn_start).map(|at| {
                    live_duration::label(
                        self.visible_live_durations().filter(|_| opacity == 1.), at, live_duration::Format::Clock,
                    )
                });
                let label = sleeping.or(elapsed).unwrap_or_else(|| {
                    self.turn_spinner.as_ref().filter(|_| shimmer).map_or_else(
                        || crate::theme::single_line(status.label()),
                        |spinner| spinner.sidebar_shimmer(key.0.clone(), status.label(), theme.fg[1], theme.fg[0]),
                    )
                });
                Some(div().id("status-badge").tooltip(crate::theme::tooltip(status.label()))
                    .child(label).into_any_element())
            }
            RowStatus::Attention(_) => Some(session_list::sidebar_attention(status, theme).into_any_element()),
            RowStatus::Completed => active.and_then(session_list::sidebar_completed_at).map(|at|
                crate::theme::single_line(hisyocode_core::session::relative_time(at, self.sidebar.now_ms))
                    .text_color(rgb(theme.fg[2]))
                    .debug_selector(|| format!("thread-completed-{}", key.0))
                    .into_any_element()),
        };
        let children_toggle = (*kid_count > 0).then(|| {
            let toggle_key = key.clone();
            let next = !*open;
            div()
                .id(SharedString::from(format!("children-{}", key.0)))
                .debug_selector(|| format!("children-{}", key.0))
                .tooltip(crate::theme::tooltip(if *open { "子スレッドを閉じる" } else { "子スレッドを開く" }))
                .flex().items_center().justify_center().flex_shrink_0()
                .size(crate::theme::SP_4).rounded(crate::theme::R_XS)
                .cursor_pointer().text_color(rgb(theme.fg[1]))
                .hover(|style| style.bg(Theme::mix(theme.fg[0], theme.bg[2], 10)).text_color(rgb(theme.fg[0])))
                .child(disclosure_icon(*open, theme))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    cx.stop_propagation();
                    this.open_children.insert(toggle_key.clone(), next);
                    cx.notify();
                }))
        });
        let children_count = (*kid_count > 0).then(|| {
            div()
                .flex().items_center().flex_shrink_0().gap_1()
                .when(!*open, |badges| badges.children(crate::ui::unread_badge(*unread_children, theme)))
                .child(div().px_1().rounded_full().bg(rgb(theme.bg[2]))
                    .text_size(crate::theme::TEXT_MICRO)
                    .text_color(rgb(theme.fg[1]))
                    .debug_selector(|| format!("children-count-{}", key.0))
                    .child(kid_count.to_string()))
        });
        let subtitle_ml = px(14.)
            + if *kid_count > 0 {
                crate::theme::SP_4 + crate::theme::SP_1 * 2.
                    + if unread { crate::theme::SP_1_5 + crate::theme::SP_1 } else { px(0.) }
            } else {
                crate::theme::SP_1_5 + crate::theme::SP_1 * 2.
            };
        let mut row = row.child(
            div()
                .flex()
                .flex_col()
                .flex_1()
                .min_w(px(0.))
                .child(div().flex().items_center().gap(crate::theme::SP_1).min_w_0()
                    .children(children_toggle)
                    .when(*kid_count == 0 || unread, |line| {
                        line.child(div().size(crate::theme::SP_1_5).flex_shrink_0()
                            .when(unread, |slot| slot.child(crate::theme::dot(theme.accent)
                                .debug_selector(|| format!("thread-unread-{}", key.0)))))
                    })
                    .child(div().size(px(14.)).flex_shrink_0()
                        .debug_selector(|| format!("thread-provider-logo-{}", key.0))
                        .children(self.sidebar_filter.switch_provider(key)
                            .or_else(|| session.map(|session| session.agent.runtime_name()))
                            .and_then(|provider| crate::ui::provider_logo(provider, px(14.)))))
                    .child(match rename_input {
                        Some(input) => input,
                        None => crate::theme::single_line(title.clone()).flex_1()
                            .id(SharedString::from(format!("thread-title-{}", key.0)))
                            .tooltip(crate::theme::tooltip(title))
                            .debug_selector(|| format!("thread-title-{}", key.0))
                            .text_size(crate::theme::TEXT_SM)
                            .font_weight(if unread { gpui::FontWeight::SEMIBOLD }
                                else if selected { gpui::FontWeight::MEDIUM }
                                else { gpui::FontWeight::NORMAL })
                            .into_any_element(),
                    })
                    .when(self.coordinated_project(key).is_some(), |line| line.child(
                        div().id("thread-coordinator").debug_selector(|| format!("thread-coordinator-{}", key.0))
                            .flex_shrink_0().text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[1]))
                            .child(self.label("調整役"))))
                    .when(pinned, |line| line.child(div().id("thread-pinned").flex_shrink_0()
                        .debug_selector(|| format!("thread-pinned-{}", key.0))
                        .tooltip(crate::theme::tooltip("ピン留め"))
                        .child(crate::ui::favorite_icon(true, px(12.), theme.warn))))
                    .children(children_count)
                    .when_some(trailing, |line, trailing| line.child(div().flex_shrink_0().whitespace_nowrap()
                        .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[1])).child(trailing))))
                .when(!subtitle.is_empty(), |column| column.child(crate::theme::single_line(subtitle.clone())
                    .ml(subtitle_ml)
                    .debug_selector(|| format!("thread-subtitle-{}", key.0))
                    .text_size(crate::theme::TEXT_MICRO)
                    .text_color(rgb(theme.fg[1])))),
        );
        if archived {
            row = row.child(
                div().flex().items_center().gap_1().flex_shrink_0()
                    .children([
                        ("thread.unarchive", Icon::ArrowUp, "アーカイブ解除"),
                        ("thread.delete", Icon::EyeOff, "一覧から外す"),
                    ].into_iter().map(|(command, glyph, label)| {
                        let key = key.clone();
                        crate::ui::reveal_on_hover(
                            icon_button(command, glyph, label, ButtonVariant::Ghost, false, true, theme),
                            row_id.clone(), theme,
                        )
                            .size(px(22.))
                            .debug_selector(|| format!("{command}-{}", key.0))
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                cx.stop_propagation();
                                this.last_error = this.run_thread_menu_action(&key, command).err();
                                cx.notify();
                            }))
                    })),
            );
        }
        if *depth == 0 && !archived {
            let item = sidebar_reorder::SidebarItem::Thread(key.clone());
            row = sidebar_reorder::reorder_target(
                sidebar_reorder::drag_handle(row, item.clone(), drag_label, theme).cursor_pointer(),
                item, theme, cx,
            );
        }
        row.w_full().opacity(opacity).into_any_element()
    }

    /// 畳んだサイドバー。文字を詰め込まず、頭文字の小さな札と状態の帯だけを並べる。
    fn render_rail(
        &self,
        index: &SidebarIndex,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let selected_key = self.displayed_key();
        let mut top_rail_plugins = Vec::new();
        let mut bottom_rail_plugins = Vec::new();
        let mut plugins = &mut top_rail_plugins;
        for block in self.sidebar_blocks() {
            if block == SidebarBlock::Workspaces {
                plugins = &mut bottom_rail_plugins;
            } else {
                plugins.extend(self.render_plugins_rail_items(block, cx));
            }
        }
        let top_rail_count = top_rail_plugins.len();
        let mut rail = div()
            .id("sidebar-rail-list")
            .flex()
            .flex_col()
            .items_center()
            .gap_1()
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&self.sidebar_scroll)
            .py(crate::theme::SP_2)
            .child(div().flex().flex_col().items_center()
                .child(dispatch_icon_button(cx, "sidebar.toggle", Icon::ChevronRight, self.label("サイドバーを開く"), "sidebar.toggle", theme))
                .children(crate::ui::unread_badge(index.unread(&self.unread).total
                    + self.unread.hermes_total + self.unread.web_total, theme)))
            .child(
                dispatch_icon_button(cx, "new-thread", Icon::Plus, self.label("新規スレッド"), "thread.new", theme)
                    .size(crate::theme::CONTROL_H)
                    .mb(crate::theme::SP_2),
            )
            .child(dispatch_icon_button(cx, "rail-import-terminal", Icon::Terminal,
                terminal_history_ui::LABEL, terminal_history_ui::COMMAND, theme)
                .size(crate::theme::CONTROL_H));
        rail = rail.children(top_rail_plugins).when(self.initial_list_loading_indicator(), |rail| {
            rail.child(div().id("rail-loading").p_1().child(list_loading_dot(theme))
                .tooltip(crate::theme::tooltip("読み込み中…")))
        });
        let reveal = self.reveal_sidebar_selection.replace(false);
        let mut item_index = 2 + usize::from(self.initial_list_loading_indicator()) + top_rail_count;
        let (sections, parents, children) = index.view();
        for (name, _, keys) in sections {
            for (_, key, _, _, _) in self.section_rows(name, keys, parents, children, &index.statuses) {
                let key = &key;
                let selected = selected_key.as_ref() == Some(key);
                if selected && reveal {
                    self.sidebar_scroll.scroll_to_item(item_index);
                }
                item_index += 1;
                let tone = index.statuses.get(key).tone();
                let key = key.clone();
                rail = rail.child(Self::visible_sidebar_row(cx, crate::theme::SP_8, 1., false, move |root, cx| {
                    if root.refresh.initial_provider_unchecked.contains(&key) {
                        root.refresh.initial_provider_pending.insert(key.clone());
                    }
                    let initial = root.sidebar_session(&key).map(|session| root.presented_title(session)).unwrap_or_else(|| {
                        key.0.rsplit(':').next().unwrap_or(&key.0)
                    }).chars().take(1).collect::<String>();
                    let row_key = key.clone();
                    let menu_key = key.clone();
                    let selector = format!("rail-{}", key.0);
                    let mut tile = div()
                        .id(SharedString::from(selector.clone()))
                        .debug_selector(move || selector.clone().into())
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(crate::theme::SP_8)
                        .h(crate::theme::SP_8)
                        .rounded(crate::theme::R_MD)
                        .bg(rgb(if selected { theme.bg[2] } else { theme.card }))
                        .text_size(crate::theme::TEXT_XS)
                        .child(SharedString::from(initial))
                        .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |this, event: &gpui::MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.show_thread_context(menu_key.clone(), event.position);
                            cx.notify();
                        }))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.select_sidebar_conversation(&row_key);
                            cx.notify();
                        }));
                    tile = tile.relative()
                        .child(crate::theme::dot(theme.status_bar(tone)).absolute().top(px(3.)).right(px(3.)))
                        .when(root.unread.thread(&key), |tile| tile
                            .font_weight(gpui::FontWeight::BOLD)
                            .child(crate::theme::dot(theme.accent).absolute().top(px(3.)).left(px(3.))));
                    tile.into_any_element()
                }).w(crate::theme::SP_8));

            }
        }
        div().id("sidebar").flex().flex_col().flex_shrink_0()
            .w(crate::theme::SP_12).h_full().bg(rgb(theme.bg[0]))
            .border_r_1().border_color(rgb(theme.line)).text_color(rgb(theme.fg[0]))
            .child(rail)
            .when(!bottom_rail_plugins.is_empty(), |box_| {
                box_.child(
                    div()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_1()
                        .py(crate::theme::SP_2)
                        .border_t_1()
                        .border_color(rgb(theme.line))
                        .children(bottom_rail_plugins),
                )
            })
            .child(self.sidebar_footer(true, 0., theme, cx))
    }
}
