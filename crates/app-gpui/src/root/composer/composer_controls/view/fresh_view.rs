use super::*;

impl RootView {
    pub(in crate::root::composer::composer_controls) fn recent_folders(&self) -> Vec<String> {
        let location = self.folder_browser_location();
        let remote_id = self.folder_browser_remote();
        let remote = remote_id.and_then(|id| self.remotes.iter().find(|remote| remote.remote.id == id));
        let mut sessions: Vec<_> = if let Some(remote) = remote {
            remote
                .panel
                .threads
                .iter()
                .filter(|thread| thread.location == location)
                .filter_map(|thread| remote.session(&thread.thread_id))
                .collect()
        } else if remote_id.is_some() {
            Vec::new()
        } else {
            self.list
                .sessions
                .iter()
                .filter(|session| {
                    !threads::is_deleted(self.sidebar.store.threads.get(&ThreadKey::of(session)))
                        && self.live.session_location(session) == location
                })
                .collect()
        };
        sessions
            .sort_by_key(|session| std::cmp::Reverse(session.updated_at.or(session.started_at)));
        let mut recent: Vec<_> = self.recent_folders.folders(&location, remote_id).iter()
            .filter(|folder| !hisyocode_core::git::worktrees::is_scratch_path_str(folder))
            .cloned()
            .collect();
        for folder in sessions.iter().filter_map(|session| session.cwd.as_ref()) {
            if hisyocode_core::git::worktrees::is_scratch_path_str(&folder.display().to_string()) {
                continue;
            }
            if recent.len() == 10 {
                break;
            }
            let folder = folder.display().to_string();
            if !recent.iter().any(|item| hisyocode_core::project::workspaces::same_folder(item, &folder, &location)) {
                recent.push(folder);
            }
        }
        recent
    }

    fn render_folder_picker(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let workspace = (self.composer_menu == Some(ComposerMenu::WorkspaceFolders))
            .then(|| self.current_workspace()).flatten();
        let height = window.viewport_size().height;
        let (above, below) = self.folder_anchor.get().map_or((height * 0.48, px(0.)), |bounds| {
            ((bounds.top() - SP_2 - SP_1_5).max(px(0.)),
                (height - bounds.bottom() - SP_2 - SP_1_5).max(px(0.)))
        });
        let desired = workspace.map_or(px(640.), |workspace| {
            px(104. + workspace.additional_folders.len() as f32 * 44.)
        }).min(height * 0.75);
        let opens_below = below >= desired || below >= above;
        let max_height = (if opens_below { below } else { above }).min(desired);
        let pane = popup_surface("folder-picker-popup", theme)
            .debug_selector(|| "folder-picker-popup".into())
            .absolute().left_0()
            .w(if workspace.is_some() { px(360.) } else { FOLDER_PICKER_W }).min_w_full()
            .when(opens_below, |pane| pane.top(gpui::relative(1.)).mt(SP_1_5))
            .when(!opens_below, |pane| pane.bottom(gpui::relative(1.)).mb(SP_1_5))
            .max_h(max_height)
            .when_some(workspace, |pane, workspace| {
                pane.child(self.render_workspace_folder_picker(workspace, theme, cx))
            })
            .when(workspace.is_none(), |pane| {
                pane.overflow_y_scroll()
                    .child(self.render_folder_browser("fresh-folder-browser", Some(max_height), theme, cx))
            });
        deferred(crate::ui::surface_motion("folder-picker-motion", pane, crate::theme::MOTION_POP,
            if opens_below { -crate::theme::MOTION_SHIFT } else { crate::theme::MOTION_SHIFT }))
            .with_priority(crate::theme::Z_POPOVER)
    }

    fn render_workspace_folder_picker(
        &self, workspace: &Workspace, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div().id("workspace-folder-picker")
            .flex().flex_col().p_2().gap_1().min_h_0().overflow_y_scroll()
            .track_scroll(&self.picker.workspace_folder_scroll)
            .children(workspace.folders().enumerate().map(|(index, path)| {
                let selected = same_folder(path, &self.new_thread.cwd, &workspace.location);
                let choice = path.to_owned();
                menu_row(("workspace-folder-option", index), true, theme)
                    .debug_selector(move || format!("workspace-folder-option-{index}"))
                    .h_auto().py_1().cursor_pointer()
                    .when(self.picker.highlight == Some(index), |row| row.bg(rgb(theme.bg[2])))
                    .child(workspace_folder_details(path, index == 0, None, theme))
                    .when(selected, |row| row.child(div().flex_shrink_0()
                        .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[0])).child(crate::ui::icon(Icon::Check, px(14.), theme.fg[0]))))
                    .tooltip(crate::theme::tooltip(choice.clone()))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.select_browser_folder(choice.clone());
                        cx.notify();
                    }))
            }))
            .child(
                crate::ui::menu_row("workspace-folder-other", None, "ほかのフォルダを選ぶ…", false, true, theme)
                    .flex_shrink_0()
                    .debug_selector(|| "workspace-folder-other".into())
                    .cursor_pointer()
                    .when(self.picker.highlight == Some(workspace.additional_folders.len() + 1), |row| {
                        row.bg(rgb(theme.bg[2]))
                    })
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.open_generic_folder_picker();
                        cx.notify();
                    })),
            )
    }

    pub(in crate::root) fn render_folder_browser(
        &self, id: &'static str, max_height: Option<gpui::Pixels>, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let recent = self.recent_folders();
        let folder = &self.picker.folder;
        let current = folder.directory();
        let rows: Vec<_> = folder.rows(&self.picker.query).into_iter().cloned().collect();
        let has_rows = !folder.loading() && !rows.is_empty();
        let has_scratch_option = id == "fresh-folder-browser" && self.can_start_scratch_thread();
        let list_height = max_height.map(|height| {
            let recent_height = if recent.is_empty() { 0. } else { 24. + 32. * recent.len().min(4) as f32 };
            (height - px(160. + recent_height + if has_scratch_option { 32. } else { 0. })).clamp(px(32.), px(360.))
        });
        let message = if folder.loading() {
            Some("読み込み中…")
        } else {
            folder.error.as_deref()
        };
        let list = div().id("folder-browser-list").debug_selector(|| "folder-browser-list".into())
            .flex().flex_col()
            .when_some(list_height, |list, height| list.h(height).flex_shrink_0())
            .when(list_height.is_none(), |list| list.flex_1().min_h(crate::theme::CONTROL_H))
            .when(!has_rows, |list| list.child(
                div().id("folder-browser-empty")
                    .when_some(message, |empty, message| empty.child(subdued(message.to_owned(), theme))),
            ))
            .when(has_rows, |list| {
                list.child(uniform_list(
                    "folder-browser-rows",
                    rows.len(),
                    cx.processor(move |root, range: std::ops::Range<usize>, _, cx| {
                        range.filter_map(|index| rows.get(index).cloned().map(|row| {
                            crate::ui::menu_row(("folder-browser-row", index), None, row.name.clone(), false, true, theme)
                                .flex_shrink_0()
                                .debug_selector(move || format!("folder-browser-row-{index}"))
                                .cursor_pointer()
                                .when(root.picker.folder.highlight == Some(index), |row| row.bg(rgb(theme.bg[2])))
                                .when(row.git, |row| row.child(subdued("Git", theme)))
                                .on_click(cx.listener(move |root, event: &ClickEvent, _, cx| {
                                    root.click_folder_row(index, &row, event.click_count(), cx);
                                    cx.notify();
                                }))
                        })).collect()
                    }),
                ).with_sizing_behavior(ListSizingBehavior::Auto)
                    .track_scroll(folder.scroll.clone()).flex_1().min_h_0())
            });
        div().id(id).debug_selector(move || id.into())
            .w_full().min_w_0().flex().flex_col().p_2().gap_1()
            .when(list_height.is_some(), |menu| menu.flex_shrink_0())
            .when(list_height.is_none(), |menu| menu.flex_1().py_1())
            .child(self.render_picker_field(
                "folder-picker-path",
                "パスを入力して Enter",
                theme,
                cx,
            ))
            .when(has_scratch_option, |menu| menu.child(
                crate::ui::menu_row("fresh-folder-scratch", Some(Icon::MessageSquare), "フォルダなしで始める", self.new_thread.cwd.trim().is_empty(), true, theme)
                    .flex_shrink_0().debug_selector(|| "fresh-folder-scratch".into()).cursor_pointer()
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.set_fresh_folder(String::new());
                        root.focus_composer();
                        cx.notify();
                    })),
            ))
            .when(!recent.is_empty(), |menu| menu
                .child(div().flex_shrink_0().child(subdued("最近のフォルダ", theme)))
                .child(div().id("recent-folders").flex().flex_col().flex_shrink_0()
                    .when(list_height.is_some(), |list| list.max_h(px(128.)))
                    .when(list_height.is_none(), |list| list.max_h(crate::theme::text_units(64.)))
                    .overflow_y_scroll()
                    .children(recent.into_iter().enumerate().map(|(index, folder)| {
                        crate::ui::menu_row(("recent-folder", index), None, folder.clone(), false, true, theme)
                            .flex_shrink_0()
                            .debug_selector(move || format!("recent-folder-{index}"))
                            .cursor_pointer()
                            .tooltip(crate::theme::tooltip(folder.clone()))
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.select_browser_folder(folder.clone());
                                cx.notify();
                            }))
                    }))))
            .when(current.is_some(), |menu| {
                menu.child(
                    div().id("folder-breadcrumb")
                        .flex().flex_wrap().items_center().gap_1().flex_shrink_0()
                        .max_h(px(64.)).overflow_y_scroll()
                        .track_scroll(&folder.breadcrumb_scroll)
                        .children(folder.breadcrumbs().iter().cloned()
                            .enumerate().map(|(index, (name, path))| {
                                toolbar_button(("folder-crumb", index), &name, &path, theme)
                                    .max_w_full()
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.navigate_folder_browser(path.clone());
                                        cx.notify();
                                    }))
                            })),
                )
            })
            .when_some(message.filter(|_| has_rows), |menu, message| {
                menu.child(div().flex_shrink_0().child(subdued(message.to_owned(), theme)))
            })
            .child(list)
            .when_some(current.filter(|_| !folder.loading()), |menu, current| {
                let path = current.to_owned();
                menu.child(div().flex().justify_end().flex_shrink_0().child(
                    toolbar_button("folder-browser-use", "このフォルダを使う", &path, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.select_browser_folder(path.clone());
                            cx.notify();
                        })),
                ))
            })
    }

    pub(in crate::root) fn render_location_picker(&self, corner: Corner, cx: &mut Context<Self>) -> impl IntoElement {
        trigger_popover(corner, self.location_panel(cx), None)
    }

    pub(super) fn location_panel(&self, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let mut locations: Vec<_> = self.live.locations.iter().cloned().map(|location| {
            (None, crate::live::location_label(&location), true, location)
        }).collect();
        if locations.is_empty() { locations.push((None, "この PC".into(), true, Location::Native)); }
        for remote in self.remotes.iter().filter(|_| self.project_editor.is_none()) {
            if remote.panel.locations.is_empty() {
                locations.push((Some(remote.remote.id.clone()), remote.destination_label(&Location::Native, self.fill.prefs.language), false, Location::Native));
            } else {
                locations.extend(remote.panel.locations.iter().map(|location| (
                    Some(remote.remote.id.clone()), remote.destination_label(location, self.fill.prefs.language), remote.connected(), location.clone(),
                )));
            }
        }
        popup_surface("location-picker-popup", theme)
            .debug_selector(|| "location-picker-popup".into())
            .w(MENU_W_MAX)
            .overflow_y_scroll()
            .p(SP_1)
            .children(locations.into_iter().enumerate().map(
                |(row, (remote, label, connected, location))| {
                    let selected = if self.folder_editor_open() {
                        self.folder_browser_remote() == remote.as_deref() && self.folder_browser_location() == location
                    } else {
                        self.composer_remote().map(|pc| &pc.remote.id) == remote.as_ref()
                            && self.composer_location() == location
                    };
                    let remote_detail = remote.as_ref().map(|_| label.clone());
                    crate::ui::menu_row(("fresh-location", row), None, label, selected, connected, theme)
                        .flex_shrink_0()
                        .when_some(remote_detail, |row, detail| row.tooltip(crate::theme::tooltip(detail)))
                        .when(connected, |row| {
                            row.cursor_pointer().on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    root.select_folder_editor_location(remote.clone(), location.clone());
                                    cx.notify();
                                },
                            ))
                        })
                },
            ))
            .children(self.remotes.iter().filter(|_| self.project_editor.is_none()).filter_map(|remote| {
                let routes = self.destination_route_buttons(&remote.remote.id, cx)?;
                Some(div().flex().flex_col().p(crate::theme::SP_1)
                    .child(remote.remote.name.clone()).child(routes))
            }))
    }

    pub(crate) fn render_fresh_chat(
        &self,
        composer: impl IntoElement,
        composer_popups: Option<gpui::AnyElement>,
        thread_info: Option<gpui::AnyElement>,
        readonly_focus: &gpui::FocusHandle,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = Theme::current();
        let terminal_open = self.project_terminal_open();
        let file_open = self.file_view().is_some();
        let workspace = self.current_workspace();
        let title = self.label("新規スレッド");
        let heading = || div().id("fresh-heading").debug_selector(|| "fresh-heading".into())
            .font_weight(gpui::FontWeight::SEMIBOLD).mb_4()
            .text_size(TEXT_TITLE).child(workspace
                .map_or_else(|| title.into(), |workspace| format!("{title} · {}", workspace.name)));
        div()
            .id("fresh-chat").debug_selector(|| "fresh-chat".into())
            .flex()
            .flex_col()
            .items_center()
            .relative()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .w_full()
            .child(div().flex().items_center().justify_end().gap_2()
                .when(file_open, |header| header.w_full().px_4().py_2().flex_shrink_0())
                .when(!file_open, |header| header.absolute().top(px(14.)).right(crate::theme::SP_4))
                .child(self.render_terminal_toggle(cx))
                .child(self.render_right_panel_toggle(cx)))
            .when(file_open, |chat| chat.track_focus(readonly_focus).child(self.render_file_view(cx)))
            .when(!file_open, |chat| chat.child(
                div().id("fresh-hero").flex().flex_col().min_h_0().w_full().justify_center().items_center().flex_1()
                    .overflow_hidden().child(heading().text_center())
                    .when_some(workspace, |group, workspace| {
                        let location = self.composer_location_label();
                        group.child(div().id("fresh-workspace-folders")
                            .flex().flex_col().gap_2().w_full().max_w(px(480.))
                            .min_h_0().max_h(px(160.)).px_4().mb_4().overflow_y_scroll()
                            .children(workspace.folders().enumerate().map(|(index, path)| {
                                div().id(("fresh-workspace-folder", index))
                                    .debug_selector(move || format!("fresh-workspace-folder-{index}"))
                                    .flex().flex_shrink_0().min_w_0()
                                    .child(workspace_folder_details(path, index == 0, Some(&location), theme))
                                    .tooltip(crate::theme::tooltip(path.to_owned()))
                            })))
                    })
                    .when(!terminal_open && self.composer_remote().is_none(), |group| group.child(div().flex().justify_center().gap_2().pb_2()
                        .child(super::super::command_button(cx, "repo.clone", "リポジトリを複製", theme))
                        .child(super::super::command_button(cx, "repo.init", "リポジトリを新規作成", theme)))),
            ))
            .when_some(self.repo_message.as_ref(), |hero, message| {
                hero.child(
                    div()
                        .mb_2()
                        .text_color(rgb(theme.fg[1]))
                        .child(message.clone()),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .min_w_0()
                    .px(crate::theme::SP_4)
                    .pb(crate::theme::SP_6)
                    .flex_shrink_0()
                    .child(div().flex().flex_col().w_full().max_w(px(self.window_widths(window).content)).mx_auto()
                        .child(self.render_fresh_context(window, cx))
                        .children(self.render_workspace_folder_notice(theme))
                        .child(self.render_composer_notices(px(self.window_widths(window).content), cx))
                        // 折り返す下書きでも操作の行を入力欄の幅に合わせる。会話画面と同じく flex の列にする。
                        .child(div().relative().flex().flex_col().children(composer_popups).child(composer))),
            )
            // 会話画面と同じく、右上のボタンの下にスレッド情報のフロートを重ねる。
            .children(thread_info.filter(|_| !file_open).map(|card| {
                div().absolute().top(crate::theme::SP_12).right(crate::theme::SP_4)
                    .bottom(crate::theme::SP_3).left(crate::theme::SP_4)
                    .flex().justify_end().items_start().child(card)
            }))
    }

    pub(in crate::root) fn render_fresh_context(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let folder = self.new_thread.cwd.trim();
        let can_start_scratch = self.can_start_scratch_thread();
        let folder_display = if folder.is_empty() {
            if can_start_scratch { "フォルダなし".into() } else { "フォルダを選んでください".into() }
        } else {
            workspaces::folder_name(folder)
        };
        let folder_tooltip = if folder.is_empty() && can_start_scratch {
            "フォルダなし".to_owned()
        } else if folder.is_empty() {
            "フォルダを選んでください".to_owned()
        } else {
            folder.to_owned()
        };
        let folder_label = format!("fresh-folder-label-{folder_display}");
        let location = self.composer_location_label();
        let folder_anchor = self.folder_anchor.clone();
        let folder_open = !self.folder_editor_open()
            && matches!(self.composer_menu, Some(ComposerMenu::Folder | ComposerMenu::WorkspaceFolders));
        div()
            .flex()
            .items_center()
            .gap(SP_2)
            .pl(SP_2)
            .w_full()
            .min_w_0()
            .child(
                div()
                    .relative()
                    .min_w_0()
                    .flex_shrink()
                    .on_children_prepainted(move |bounds, window, _| {
                        let bounds = bounds.first().copied();
                        if folder_anchor.replace(bounds) != bounds && folder_open {
                            window.refresh();
                        }
                    })
                    .id("fresh-folder-anchor")
                    .debug_selector(move || folder_label.clone())
                    .child(
                        crate::ui::button_shell("fresh-folder", ButtonVariant::Ghost, false, true, theme)
                        .h(CONTROL_SM_H).px(SP_2).min_w_0()
                        .max_w(crate::theme::MENU_W_MIN)
                        .debug_selector(|| "fresh-folder".into())
                        .tooltip(crate::theme::tooltip(folder_tooltip))
                        .child(icon(Icon::Folder, SP_4, theme.fg[1]))
                        .child(chip_label(folder_display))
                        .child(icon(Icon::ChevronDown, SP_3, theme.fg[1]))
                        .on_click(
                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.open_folder_picker();
                                cx.notify();
                            }),
                        ),
                    )
                    .when(folder_open, |trigger| {
                        trigger.child(self.render_folder_picker(window, cx))
                    }),
            )
            .child(
                div()
                    .relative()
                    .min_w_0()
                    .flex_shrink()
                    .child(
                        crate::ui::button_shell("fresh-place", ButtonVariant::Ghost, false, true, theme)
                        .h(CONTROL_SM_H).px(SP_2).min_w_0()
                        .max_w(crate::theme::MENU_W_MIN)
                        .tooltip(crate::theme::tooltip("場所を選ぶ"))
                        .child(icon(Icon::Globe, SP_4, theme.fg[1]))
                        .child(chip_label(location))
                        .child(icon(Icon::ChevronDown, SP_3, theme.fg[1]))
                        .on_click(
                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.toggle_composer_menu(ComposerMenu::Location);
                                cx.notify();
                            }),
                        ),
                    )
                    .when(
                        !self.folder_editor_open() && self.composer_menu == Some(ComposerMenu::Location),
                        |trigger| {
                            trigger.child(self.composer_popover(Corner::BottomLeft, self.location_panel(cx)))
                        },
                    ),
            )
            .when(self.new_thread.remote.is_none() && !self.agent_projects.entries.is_empty(), |row| {
                let project = self.new_thread.project.as_ref().and_then(|id| self.agent_projects.get(id));
                let label = self.label("プロジェクト");
                let name = match project {
                    Some(project) if self.fresh_project_launch().is_some_and(|launch| launch.coordinator) =>
                        format!("{}・{}", project.name, self.label("調整役")),
                    Some(project) => project.name.clone(),
                    None => label.to_owned(),
                };
                row.child(div().relative().min_w_0().flex_shrink()
                    .child(crate::ui::button_shell("fresh-project", ButtonVariant::Ghost, false, true, theme)
                        .h(CONTROL_SM_H).px(SP_2).min_w_0().max_w(crate::theme::MENU_W_MIN)
                        .debug_selector(|| "fresh-project".into())
                        .tooltip(crate::theme::tooltip(label))
                        .child(chip_label(name))
                        .child(icon(Icon::ChevronDown, SP_3, theme.fg[1]))
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.toggle_composer_menu(ComposerMenu::Project);
                            cx.notify();
                        })))
                    .when(self.composer_menu == Some(ComposerMenu::Project), |trigger| {
                        let panel = popup_surface("fresh-project-popup", theme).w(MENU_W_MAX)
                            .overflow_y_scroll().p(SP_1)
                            .children(self.fresh_project_options().into_iter()
                                .enumerate().map(|(index, option)| {
                                    crate::ui::menu_row(("fresh-project-option", index), None, option.label, option.selected, true, theme)
                                        .debug_selector(move || format!("fresh-project-option-{index}"))
                                        .flex_shrink_0()
                                        .when(self.picker.highlight == Some(index), |row| row.bg(rgb(theme.bg[2])))
                                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                            root.select_fresh_project(option.project.clone(), option.coordinator);
                                            cx.notify();
                                        }))
                                }));
                        trigger.child(self.composer_popover(Corner::BottomLeft, panel))
                    }))
            })
            .child(self.render_fresh_git_controls(cx))
    }
}

/// フォルダ選択は長いパスを読めるよう、チップより広く開く。
const FOLDER_PICKER_W: gpui::Pixels = px(560.);
