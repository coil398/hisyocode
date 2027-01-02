use std::collections::{BTreeMap, BTreeSet};
#[cfg(test)]
use std::path::Path;

use gpui::{div, prelude::*, px, rgb, ClickEvent, Context, Div, IntoElement, SharedString, Window};
use hisyocode_core::{
    agent::{location::Location, ThreadId},
    settings::sidebar_plugins::SidebarBlock,
    threads::ThreadKey,
    project::workspaces::{RecentFolders, Workspace, Workspaces},
};

use super::{projects, session_groups_ui, disclosure_icon, ComposerMenu, Focus, PendingConfirm, RootView, RowStatus, SidebarContext};
use super::sidebar_reorder::{drag_handle, reorder_handle, reorder_target, SidebarItem};
use crate::{
    root::text_input::{input_field, InputField},
    root::toolbar_button,
    settings::control_button,
    theme::Theme,
    ui::{icon_button, menu_row, popover_surface, ButtonVariant, Icon},
};

pub(in crate::root) type Sections = Vec<(String, String, Vec<ThreadKey>)>;

pub(in crate::root) fn sidebar_group(section: &str) -> Option<&str> {
    (section.starts_with("workspace:")
        || section.starts_with("folder:")
        || projects::is_group(section)
        || session_groups_ui::is_group(section))
        .then(|| section.split('/').next().unwrap_or(section))
}

pub(in crate::root) fn workspace_section_id(section: &str) -> Option<u64> {
    let group = section.split('/').next()?;
    group.strip_prefix("workspace:")?.parse().ok()
}

pub(in crate::root) fn folder_key_part(value: &str) -> String {
    value.replace('%', "%25").replace('/', "%2F").replace(':', "%3A")
}

#[derive(Default)]
pub(in crate::root) struct WorkspaceEditor {
    pub(in crate::root) draft: Workspace,
    pub(in crate::root) picking_extra: bool,
    error: Option<String>,
}

fn workspace_button(
    id: impl Into<gpui::ElementId>,
    icon: Icon,
    tooltip: &'static str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    icon_button(id, icon, tooltip, ButtonVariant::Ghost, false, true, theme).size(px(22.))
}

pub(in crate::root) fn disclosure_header(
    id: impl Into<gpui::ElementId>,
    theme: Theme,
    keyboard_navigation: bool,
    cx: &mut Context<RootView>,
    toggle: impl Fn(&mut RootView) -> Result<(), String> + Clone + 'static,
) -> gpui::Stateful<gpui::Div> {
    let toggle_by_click = toggle.clone();
    div().id(id)
        .tab_index(0)
        .cursor_pointer()
        .rounded(crate::theme::R_SM)
        .border_1()
        .border_color(gpui::transparent_black())
        .hover(move |style| style.bg(rgb(theme.bg[2])))
        .when(keyboard_navigation, |header| header.focus(move |style| style.border_color(rgb(theme.ring))))
        .min_h(crate::theme::CONTROL_SM_H)
        .transition_colors(crate::theme::MOTION_FAST, crate::theme::ease_out,
            |cx| !crate::theme::reduce_motion(cx))
        .on_mouse_down(gpui::MouseButton::Left, cx.listener(|root, _, _, _| {
            root.focus = Focus::List;
        }))
        .on_click(cx.listener(move |root, event: &ClickEvent, _, cx| {
            if matches!(event, ClickEvent::Mouse(_)) {
                root.last_error = toggle_by_click(root).err();
                cx.notify();
            }
        }))
        .on_key_down(cx.listener(move |root, event: &gpui::KeyDownEvent, _, cx| {
            let stroke = &event.keystroke;
            if root.focus == Focus::List && !root.palette.open && root.pending_confirm.is_none()
                && !stroke.modifiers.modified() && matches!(stroke.key.as_str(), "enter" | "space")
            {
                if !event.is_held {
                    root.last_error = toggle(root).err();
                    cx.notify();
                }
                cx.stop_propagation();
            }
        }))
}

fn reveal_workspace_action(
    button: gpui::Stateful<gpui::Div>,
    always: bool,
    group: &SharedString,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    if always {
        button
    } else {
        crate::ui::reveal_on_hover(button, group.clone(), theme)
    }
}

pub(in crate::root) fn sidebar_count(count: usize, theme: Theme) -> Div {
    div().flex_shrink_0().pr(crate::theme::SP_2)
        .font_family(crate::theme::font_mono())
        .text_size(crate::theme::TEXT_MICRO).text_color(rgb(theme.fg[2]))
        .child(count.to_string())
}

pub(in crate::root) fn attention_dot(section: &str, theme: Theme) -> gpui::Div {
    let selector = format!("section-attention-{section}");
    crate::theme::dot(theme.status_bar(crate::theme::StatusTone::Watching))
        .debug_selector(|| selector)
}

impl RootView {
    #[cfg(test)]
    pub(in crate::root) fn load_workspaces(&mut self, home: &Path) {
        self.apply_workspaces(Workspaces::load(home), RecentFolders::load(home));
    }

    pub(in crate::root) fn apply_workspaces(&mut self, workspaces: Result<Workspaces, String>, folders: Result<RecentFolders, String>) {
        match workspaces {
            Ok(workspaces) => self.workspaces = workspaces,
            Err(error) => self.workspace_error = Some(error),
        }
        match folders {
            Ok(folders) => self.recent_folders = folders,
            Err(error) => hisyocode_core::dlog::err("recent_folders_load", &error),
        }
    }

    pub(in crate::root) fn record_recent_folder(&mut self, location: &Location, remote: Option<&str>, path: &str) {
        self.recent_folders.record(location, remote, path);
        if let Some(home) = self.term_base.clone() {
            let folders = self.recent_folders.clone();
            if let Err(error) = self.save_state_file("preferences.recent-folders.save", move || folders.save(&home)) {
                hisyocode_core::dlog::err("recent_folders_save", &error);
            }
        }
    }

    pub(crate) fn workspace_grouped(&self) -> bool {
        self.workspaces.grouped()
    }

    pub(in crate::root) fn toggle_workspace_grouping(&mut self) -> Result<(), String> {
        let grouped = !self.workspace_grouped();
        self.change_workspaces(|prefs| prefs.grouped = Some(grouped))
    }

    pub(in crate::root) fn change_workspaces(&mut self, change: impl FnOnce(&mut Workspaces)) -> Result<(), String> {
        if let Some(error) = &self.workspace_error {
            return Err(error.clone());
        }
        let mut next = self.workspaces.clone();
        change(&mut next);
        if let Some(home) = self.term_base.clone() {
            let snapshot = next.clone();
            self.save_state_file("preferences.workspaces.save", move || snapshot.save(&home))?;
        }
        self.workspaces = next;
        Ok(())
    }

    pub(in crate::root) fn record_workspace(
        &mut self,
        id: Option<u64>,
        key: ThreadKey,
    ) -> Result<(), String> {
        if let Some(id) = id.filter(|id| self.workspaces.get(*id).is_some()) {
            self.change_workspaces(|workspaces| {
                workspaces.threads.insert(key, id);
            })?;
        }
        Ok(())
    }

    pub(in crate::root) fn workspace_for_key(&self, key: &ThreadKey) -> Option<&Workspace> {
        if let Some(workspace) = self.fresh_launches.get(key).and_then(|launch| launch.workspace)
            .and_then(|id| self.workspaces.get(id))
        {
            return Some(workspace);
        }
        if let Some((remote, id)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
            let panel = self.remotes.iter().find(|item| item.remote.id == remote)?;
            let session = panel.session(&ThreadId(id.to_owned()))?;
            return self.workspaces.membership(
                key,
                session.cwd.as_deref(),
                &panel.panel.session_location(session),
                Some(remote),
            );
        }
        let session = self.sidebar_session(key)?;
        self.workspaces.membership(
            key,
            session.cwd.as_deref(),
            &self.live.session_location(session),
            None,
        )
    }

    pub(in crate::root) fn current_workspace(&self) -> Option<&Workspace> {
        if self.new_thread.open {
            return self.workspaces.get(self.new_thread.workspace?);
        }
        self.workspace_for_key(&self.displayed_key()?)
    }

    pub(in crate::root) fn grouped_sidebar_sections(
        workspaces: &Workspaces,
        projects: &projects::Projects,
        session_groups: &hisyocode_core::project::session_groups::SessionGroups,
        sections: Sections,
        membership: &BTreeMap<ThreadKey, (String, String)>,
        parents: &mut BTreeMap<ThreadKey, ThreadKey>,
        children: &mut BTreeMap<ThreadKey, Vec<ThreadKey>>,
        own: &BTreeMap<ThreadKey, RowStatus>,
        coordinators: &BTreeSet<ThreadKey>,
        group_order: impl Fn(&str) -> (bool, usize),
    ) -> (Sections, super::sidebar_index::SidebarStatuses) {
        parents.retain(|child, parent| !coordinators.contains(child) && membership[child].0 == membership[parent].0);
        children.retain(|parent, keys| {
            keys.retain(|child| parents.get(child) == Some(parent));
            !keys.is_empty()
        });
        let statuses = super::sidebar_index::SidebarStatuses::build(children, own);
        type StatusBuckets = BTreeMap<&'static str, Vec<ThreadKey>>;
        let mut groups: Vec<(String, String, StatusBuckets)> = Vec::new();
        let mut indices = BTreeMap::new();
        for group in &session_groups.groups {
            let section = session_groups_ui::group_section(&group.id);
            indices.insert(section.clone(), groups.len());
            groups.push((section, group.name.clone(), Default::default()));
        }
        for project in &projects.entries {
            let (group, name) = projects::Projects::group(project);
            indices.insert(group.clone(), groups.len());
            groups.push((group, name, Default::default()));
        }
        if workspaces.grouped() {
            for workspace in &workspaces.workspaces {
                let group = format!("workspace:{}", workspace.id);
                indices.insert(group.clone(), groups.len());
                groups.push((group, workspace.name.clone(), Default::default()));
            }
        }
        let found = groups.len();
        let mut empty_remotes = Vec::new();
        for (section, label, keys) in sections {
            if keys.is_empty() && section.starts_with('@') {
                empty_remotes.push((section, label, keys));
                continue;
            }
            for key in keys {
                let (group, name) = &membership[&key];
                let index = *indices.entry(group.clone()).or_insert_with(|| {
                    groups.push((group.clone(), name.clone(), Default::default()));
                    groups.len() - 1
                });
                let status = if session_groups_ui::is_group(group) {
                    "members"
                } else {
                    match (group.starts_with("workspace:") || projects::is_group(group), section.as_str()) {
                        (_, "pinned") => "pinned",
                        (true, _) if coordinators.contains(&key) => "coordinator",
                        (_, "settled") => "settled",
                        (false, "snoozed") => "snoozed",
                        _ => match statuses.get(&key) {
                            RowStatus::Attention(_) => "active",
                            RowStatus::Running => "working",
                            RowStatus::Completed => "settled",
                        },
                    }
                };
                groups[index].2.entry(status).or_default().push(key);
            }
        }
        let mut result = Vec::new();
        // 順番を決めていないフォルダは名前順に置き、会話の状態で動かさない。
        groups[found..].sort_by(|(a, a_name, _), (b, b_name, _)| (a_name, a).cmp(&(b_name, b)));
        let tier = |group: &str| {
            if session_groups_ui::is_group(group) {
                0u8
            } else if projects::is_group(group) {
                1u8
            } else {
                2u8
            }
        };
        let session_group_pos = |group: &str| {
            session_groups_ui::group_id(group)
                .and_then(|id| session_groups.groups.iter().position(|g| g.id == id))
                .unwrap_or(usize::MAX)
        };
        groups.sort_by_key(|(group, _, _)| (tier(group), session_group_pos(group), group_order(group)));
        for (group, label, mut buckets) in groups {
            result.push((group.clone(), label, Vec::new()));
            if session_groups_ui::is_group(&group) {
                if let Some(mut keys) = buckets.remove("members") {
                    if let Some(order) = session_groups_ui::group_id(&group)
                        .and_then(|id| session_groups.get(id))
                        .map(|g| g.threads.as_slice())
                    {
                        keys.sort_by_key(|key| order.iter().position(|t| t == key).unwrap_or(usize::MAX));
                    }
                    result.push((format!("{group}/members"), String::new(), keys));
                }
                continue;
            }
            let order: &[&str] = if group.starts_with("workspace:") || projects::is_group(&group) {
                &["coordinator", "pinned", "working", "active", "settled"]
            } else {
                &["pinned", "active", "working", "settled", "snoozed"]
            };
            for &status in order {
                let Some(mut keys) = buckets.remove(status) else { continue };
                if status == "snoozed" {
                    keys.sort_by_key(|key| statuses.get(key).priority());
                }
                let label = if status == "settled" { "返答あり" } else { crate::sidebar::Sidebar::section_label(status) };
                result.push((format!("{group}/{status}"), label.into(), keys));
            }
        }
        result.extend(empty_remotes);
        (result, statuses)
    }

    pub(in crate::root) fn sidebar_group_open(&self, group: &str) -> bool {
        if let Some(id) = workspace_section_id(group) {
            !self.workspaces.all_collapsed && !self.workspaces.collapsed.contains(&id)
        } else if let Some(id) = session_groups_ui::group_id(group) {
            !self.session_groups.all_collapsed && !self.session_groups.is_collapsed(id)
        } else {
            !self.workspaces.collapsed_sections.contains(group)
                && (!projects::is_group(group) || !self.workspaces.collapsed_sections.contains(projects::PROJECTS_SECTION))
        }
    }

    pub(in crate::root) fn toggle_sidebar_section(&mut self, section: &str) -> Result<(), String> {
        self.change_workspaces(|workspaces| {
            if section == crate::sidebar::ARCHIVE_SECTION {
                workspaces.archive_expanded = !workspaces.archive_expanded;
            } else if !workspaces.collapsed_sections.remove(section) {
                workspaces.collapsed_sections.insert(section.to_owned());
            }
        })
    }

    pub(in crate::root) fn reveal_sidebar_section(&mut self, section: &str) -> Result<(), String> {
        if self.section_open(section) {
            return Ok(());
        }
        if let Some(id) = session_groups_ui::group_id(section) {
            let id = id.to_owned();
            return self.change_session_groups(|groups| {
                groups.all_collapsed = false;
                groups.collapsed.remove(&id);
            });
        }
        self.change_workspaces(|workspaces| {
            if section == crate::sidebar::ARCHIVE_SECTION {
                workspaces.archive_expanded = true;
                return;
            }
            if let Some(id) = workspace_section_id(section) {
                workspaces.all_collapsed = false;
                workspaces.collapsed.remove(&id);
            }
            if let Some(group) = sidebar_group(section) {
                workspaces.collapsed_sections.remove(group);
                if projects::is_group(group) { workspaces.collapsed_sections.remove(projects::PROJECTS_SECTION); }
            }
            workspaces.collapsed_sections.remove(section);
        })
    }

    fn toggle_all_workspaces(&mut self) -> Result<(), String> {
        self.change_workspaces(|workspaces| workspaces.all_collapsed = !workspaces.all_collapsed)
    }

    fn toggle_workspace(&mut self, id: u64) -> Result<(), String> {
        self.change_workspaces(|workspaces| {
            if !workspaces.collapsed.remove(&id) {
                workspaces.collapsed.insert(id);
            }
        })
    }

    pub(in crate::root) fn workspace_sidebar_heading(
        &self,
        summary: Option<(usize, bool)>,
        unread: u64,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let heading = if let Some((count, attention)) = summary {
            disclosure_header("workspace-heading", theme, self.keyboard_navigation, cx, Self::toggle_all_workspaces)
                .debug_selector(|| "workspace-heading".into())
                .flex().flex_1().items_center().gap_1()
                .child(disclosure_icon(!self.workspaces.all_collapsed, theme))
                .child(div().flex_1().child(self.label("ワークスペース")))
                .when(attention, |heading| heading.child(attention_dot("workspaces", theme)))
                .when(count > 0, |heading| heading.child(sidebar_count(count, theme)))
        } else {
            div().id("workspace-heading")
                .debug_selector(|| "workspace-heading".into())
                .flex_1().child(self.label("ワークスペース"))
        };
        let item = SidebarItem::Block(SidebarBlock::Workspaces);
        let heading = drag_handle(heading, item.clone(), self.label("ワークスペース"), theme);
        let header = div().id("workspace-read-menu")
            .debug_selector(|| "workspace-read-menu".into())
            .flex()
            .justify_between()
            .items_center()
            .gap_1()
            .px_2()
            .py(crate::theme::SP_HALF)
            .flex_shrink_0()
            .text_size(crate::theme::TEXT_XS)
            .text_color(rgb(theme.fg[1]))
            .child(heading)
            .when(self.workspaces.all_collapsed, |row| row.children(crate::ui::unread_badge(unread, theme)))
            .on_mouse_down(gpui::MouseButton::Right, cx.listener(|root, event: &gpui::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                root.open_section_read_menu(None, event.position);
                cx.notify();
            }))
            .when(self.workspace_grouped() && !self.workspaces.workspaces.is_empty(), |row| {
                let (icon, label) = if self.workspaces.all_collapsed {
                    (Icon::ChevronRight, "すべて開く")
                } else {
                    (Icon::ChevronDown, "すべて折りたたむ")
                };
                row.child(workspace_button("workspace-collapse-all", icon, self.label(label), theme)
                    .debug_selector(|| "workspace-collapse-all".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.last_error = root.toggle_all_workspaces().err();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })))
            })
            .child(
                workspace_button("workspace-create", Icon::Plus, self.label("ワークスペースを追加"), theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.edit_workspace(None);
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
            );
        reorder_target(header, item, theme, cx)
    }

    pub(in crate::root) fn projects_sidebar_heading(
        &self, count: usize, attention: bool, unread: u64, theme: Theme, cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let open = !self.workspaces.collapsed_sections.contains(projects::PROJECTS_SECTION);
        let heading = if self.agent_projects.entries.is_empty() {
            div().id("projects-heading").flex_1().child(self.label("プロジェクト"))
        } else {
            disclosure_header("projects-heading", theme, self.keyboard_navigation, cx,
                |root| root.toggle_sidebar_section(projects::PROJECTS_SECTION))
                .flex().flex_1().items_center().gap_1()
                .child(disclosure_icon(open, theme))
                .child(div().flex_1().child(self.label("プロジェクト")))
                .when(!open && attention, |row| row.child(attention_dot(projects::PROJECTS_SECTION, theme)))
                .when(count > 0, |row| row.child(sidebar_count(count, theme)))
        };
        div().id("projects-read-menu").flex().justify_between().items_center().gap_1().px_2()
            .py(crate::theme::SP_HALF).flex_shrink_0().text_size(crate::theme::TEXT_XS)
            .text_color(rgb(theme.fg[1]))
            .child(heading.debug_selector(|| "projects-heading".into()))
            .when(!open, |row| row.children(crate::ui::unread_badge(unread, theme)))
            .on_mouse_down(gpui::MouseButton::Right, cx.listener(|root, event: &gpui::MouseDownEvent, _, cx| {
                cx.stop_propagation();
                root.open_section_read_menu(Some(projects::PROJECTS_SECTION), event.position);
                cx.notify();
            }))
            .child(workspace_button("project-create", Icon::Plus, self.label("プロジェクトを追加"), theme)
                .debug_selector(|| "project-create".into())
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.edit_agent_project(None);
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
    }

    pub(in crate::root) fn sidebar_group_header(
        &self,
        group: String,
        name: String,
        (count, attention, unread): (usize, bool, u64),
        selected_workspace: Option<u64>,
        pinned: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = workspace_section_id(&group);
        let project = projects::group_project_id(&group);
        let project_group = project.is_some();
        let open = self.section_open(&group);
        let hover_group = SharedString::from(group.clone());
        let selector = format!("section-{group}");
        let toggle_group = group.clone();
        let menu_group = group.clone();
        let heading = disclosure_header("sidebar-group-name", theme, self.keyboard_navigation, cx, move |root| match id {
                    Some(id) => root.toggle_workspace(id),
                    None => root.toggle_sidebar_section(&toggle_group),
                })
                    .debug_selector(|| selector)
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .py(crate::theme::SP_HALF)
                    .child(disclosure_icon(open, theme))
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(crate::theme::single_line(name.clone()).flex_1())
                    .when(attention, |heading| heading.child(attention_dot(&group, theme)))
                    .when(!open, |heading| heading.children(crate::ui::unread_badge(unread, theme)))
                    .on_mouse_down(gpui::MouseButton::Right, cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                        cx.stop_propagation();
                        if id.is_some() || project_group {
                            root.open_section_read_menu(Some(&menu_group), event.position);
                        } else {
                            root.show_sidebar_context(SidebarContext::Folder(menu_group.clone()), event.position);
                        }
                        cx.notify();
                    }));
        let heading = if project_group { heading.into_any_element() } else {
            reorder_handle(heading, SidebarItem::Project { id: group.clone(), pinned }, name, theme, cx).into_any_element()
        };
        div()
            .id(hover_group.clone())
            .group(hover_group.clone())
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .px_1()
            .child(heading)
            .when(id.is_some() || project_group, |row| {
                let selected = id.is_some() && id == selected_workspace
                    || project.as_ref().is_some_and(|id| self.new_thread.open && self.new_thread.project.as_ref() == Some(id));
                let new_selector = id.map_or_else(|| format!("project-new-{}", project.as_ref().unwrap()), |id| format!("workspace-new-{id}"));
                let edit_selector = id.map_or_else(|| format!("project-edit-{}", project.as_ref().unwrap()), |id| format!("workspace-edit-{id}"));
                let edit_label = self.label(if project_group { "プロジェクトを編集" } else { "ワークスペースを編集" });
                let can_start = project.as_ref().is_none_or(|id| self.needs_coordinator(id));
                let new_project = project.clone();
                let board_project = project.clone();
                row.child(div().id("workspace-actions").flex().flex_shrink_0().gap_1()
                    .child(reveal_workspace_action(workspace_button(
                        SharedString::from(edit_selector.clone()), Icon::Ellipsis, edit_label, theme,
                    ), selected, &hover_group, theme)
                        .debug_selector(move || edit_selector)
                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                            if let Some(id) = &project { root.edit_agent_project(Some(id.clone())); }
                            else { root.edit_workspace(id); }
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })))
                    .when_some(board_project, |actions, project| {
                        let grid_selector = format!("project-grid-{project}");
                        let grid_project = project.to_string();
                        let selector = format!("project-board-{project}");
                        actions
                            .child(reveal_workspace_action(
                                workspace_button(SharedString::from(grid_selector.clone()), Icon::Columns2, self.label("まとめて表示"), theme),
                                selected, &hover_group, theme,
                            ).debug_selector(move || grid_selector).on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.open_project_grid(&grid_project, window, cx);
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })))
                            .child(reveal_workspace_action(
                                workspace_button(SharedString::from(selector.clone()), Icon::Activity, self.label("状況"), theme),
                                selected, &hover_group, theme,
                            ).debug_selector(move || selector).on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                root.open_project_board(project.clone());
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })))
                    })
                    .when(can_start, |actions| actions.child(reveal_workspace_action(workspace_button(
                        SharedString::from(new_selector.clone()), Icon::Plus,
                        self.label(if project_group { "調整役を開始" } else { "ここで新規スレッド" }), theme,
                    ), selected || project_group, &hover_group, theme)
                        .debug_selector(move || new_selector)
                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.last_error = if let Some(id) = &new_project {
                                root.open_project_thread(id.clone()).err()
                            } else { root.open_workspace_thread(id.unwrap()).err() };
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })))))
            })
            .when(id.is_none() && !project_group, |row| row.child(
                reveal_workspace_action(
                    workspace_button("folder-actions", Icon::Ellipsis, "フォルダの操作", theme),
                    false, &hover_group, theme,
                )
                    .debug_selector(|| format!("folder-actions-{group}"))
                    .on_click(cx.listener(move |root, event: &ClickEvent, window, cx| {
                        root.show_sidebar_context(SidebarContext::Folder(group.clone()), event.position());
                        root.focus = Focus::List;
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
            ))
            .when(count > 0, |row| row.child(sidebar_count(count, theme).px_2()))
    }

    pub(in crate::root) fn folder_menu(&self, group: String, theme: Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let keys = self.section_read_keys(Some(&group));
        popover_surface(theme).w(crate::theme::MENU_W_MIN).p_1().flex().flex_col()
            .child(self.mark_all_read_row(keys, Vec::new(), theme, cx))
            .child(self.group_mute_row(group.clone(), theme, cx))
            .child(menu_row("folder-remove", None, self.label("一覧から消す"), false, true, theme)
                .debug_selector(|| "folder-remove".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.sidebar_context = None;
                    root.last_error = root.request_folder_removal(Some(&group)).err();
                    cx.notify();
                })),
        )
    }

    pub(in crate::root) fn request_folder_removal(&mut self, group: Option<&str>) -> Result<(), String> {
        let sections = self.sidebar_sections();
        let group = group.or_else(|| {
            let key = self.displayed_key()?;
            sections.iter().find(|(_, _, keys)| keys.contains(&key))
                .and_then(|(section, _, _)| sidebar_group(section))
        }).filter(|group| group.starts_with("folder:"))
            .ok_or("フォルダのスレッドを選んでください")?;
        let (_, name, _) = sections.iter().find(|(section, _, _)| section == group)
            .ok_or("フォルダが見つかりません")?;
        let index = self.cached_sidebar_layout();
        let thread_keys: Vec<_> = sections.iter()
            .filter(|(section, _, _)| sidebar_group(section) == Some(group))
            .flat_map(|(_, _, keys)| keys.iter().filter(|key| !index.adopted.contains(*key)).cloned())
            .collect();
        drop(index);
        self.pending_confirm = Some(PendingConfirm {
            command: "folder.remove".into(),
            title: "一覧から消す".into(),
            detail: format!("「{name}」のスレッド {} 件", thread_keys.len()),
            thread_keys,
        });
        Ok(())
    }

    pub(in crate::root) fn edit_workspace(&mut self, id: Option<u64>) {
        self.close_overlays();
        let draft = id
            .and_then(|id| self.workspaces.get(id))
            .cloned()
            .unwrap_or_default();
        self.workspace_editor = Some(WorkspaceEditor {
            draft,
            error: self.workspace_error.clone(),
            ..Default::default()
        });
        self.focus = Focus::Composer;
    }

    fn save_workspace_editor(&mut self) -> Result<(), String> {
        let Some(editor) = &self.workspace_editor else {
            return Ok(());
        };
        let mut draft = editor.draft.clone();
        if draft.folder.is_empty() {
            return Err("フォルダを選んでください".into());
        }
        draft.name = draft.name.trim().to_owned();
        if draft.name.is_empty() {
            draft.name = folder_name(&draft.folder);
        }
        let id = draft.id;
        self.change_workspaces(|workspaces| {
            workspaces.put(draft.clone());
            workspaces.collapsed.remove(&id);
        })?;
        if id == 0 {
            self.record_recent_folder(&draft.location, draft.remote.as_deref(), &draft.folder);
        } else if self.new_thread.open && self.new_thread.workspace == Some(id) {
            let target_changed =
                self.new_thread.remote != draft.remote || self.new_thread.location != draft.location;
            let cwd_changed = self.new_thread.cwd != draft.folder;
            let previous_provider = self.composer_provider();
            self.new_thread.remote = draft.remote.clone();
            self.new_thread.location = draft.location.clone();
            self.new_thread.cwd = draft.folder.clone();
            if target_changed || cwd_changed {
                self.new_thread.worktree = None;
                self.new_thread.worktree_base = None;
                self.new_thread.worktree_branch = None;
            }
            if target_changed
                || self.composer_provider() != previous_provider
                || self
                    .composer
                    .model
                    .as_deref()
                    .is_some_and(|model_id| !self.current_model_exists(model_id))
            {
                self.composer.set_model(None);
                self.composer.effort = None;
            }
            if target_changed {
                if let Some(remote) = self
                    .remotes
                    .iter_mut()
                    .find(|item| Some(&item.remote.id) == self.new_thread.remote.as_ref())
                {
                    remote.refresh_models();
                } else {
                    crate::root::model_catalog::request_refresh(false);
                }
            }
        }
        self.workspace_editor = None;
        Ok(())
    }

    fn remove_workspace(&mut self, id: u64) -> Result<(), String> {
        self.change_workspaces(|workspaces| workspaces.remove(id))?;
        if self.new_thread.workspace == Some(id) {
            self.new_thread.workspace = None;
        }
        self.workspace_editor = None;
        Ok(())
    }

    pub(in crate::root) fn workspace_editor_key(&mut self, stroke: &str) -> bool {
        if self.workspace_editor.is_none() || self.composer_menu.is_some() {
            return false;
        }
        match stroke {
            "escape" => self.workspace_editor = None,
            "enter" => {
                if let Err(error) = self.save_workspace_editor() {
                    if let Some(editor) = &mut self.workspace_editor {
                        editor.error = Some(error);
                    }
                }
            }
            _ => return false,
        }
        true
    }

    fn pick_workspace_folder(&mut self, extra: bool) {
        let Some(editor) = self.workspace_editor.as_mut() else {
            return;
        };
        let switched = editor.picking_extra != extra;
        editor.picking_extra = extra;
        let folder = editor.draft.folder.clone();
        if switched && self.composer_menu == Some(ComposerMenu::Folder) {
            self.focus_composer();
        }
        self.start_folder_picker(folder);
    }

    pub(in crate::root) fn apply_workspace_folder(&mut self, path: String) {
        let Some(editor) = self.workspace_editor.as_mut() else {
            return;
        };
        let draft = &mut editor.draft;
        if editor.picking_extra {
            if path != draft.folder && !draft.additional_folders.contains(&path) {
                draft.additional_folders.push(path);
            }
        } else {
            if draft.name.is_empty() {
                draft.name = folder_name(&path);
            }
            draft.additional_folders.retain(|folder| *folder != path);
            draft.folder = path;
        }
        self.focus_composer();
    }

    pub(in crate::root) fn render_workspace_editor(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let Some(editor) = &self.workspace_editor else {
            return div().into_any_element();
        };
        let theme = Theme::current();
        let draft = &editor.draft;
        let id = draft.id;
        let location = draft
            .remote
            .as_ref()
            .and_then(|id| self.remotes.iter().find(|remote| remote.remote.id == *id))
            .map_or_else(
                || {
                    draft.remote.as_ref().map_or_else(
                        || crate::live::location_label(&draft.location),
                        |id| format!("{id} · 切断中"),
                    )
                },
                |remote| remote.location_label(&draft.location),
            );
        let browsing = self.composer_menu == Some(ComposerMenu::Folder);
        let picking_main = browsing && !editor.picking_extra;
        let viewport = window.viewport_size();
        let dialog_height = (viewport.height * 0.92).max(px(400.)).min(viewport.height * 0.96);
        div().id("workspace-editor").absolute().inset_0().occlude()
            .flex().justify_center().items_center()
            .child(crate::ui::scrim("workspace-scrim-motion", theme).absolute().inset_0())
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                if root.composer_menu.is_some() { root.focus_composer(); }
                else { root.workspace_editor = None; }
                cx.notify();
            }))
            .child(crate::ui::surface_motion("workspace-editor-motion", crate::ui::modal_surface(theme).id("workspace-editor-panel").debug_selector(|| "workspace-editor-panel".into()).occlude()
                .flex().flex_col().gap_3().w(crate::theme::SHEET_W).max_w(viewport.width * 0.94)
                .max_h(dialog_height).overflow_y_scroll().p_4()
                .when(browsing, |panel| panel.h(dialog_height).gap_1().py_2())
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(div().flex_shrink_0().font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(self.label(if id == 0 { "ワークスペースを追加" } else { "ワークスペースを編集" })))
                .child(
                    div()
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .rounded(crate::theme::R_SM)
                        .border_1()
                        .cursor_text()
                        .bg(rgb(theme.card))
                        .border_color(rgb(if self.input_target() == Some(InputField::WorkspaceName) {
                            theme.ring
                        } else {
                            theme.line_strong
                        }))
                        .child(input_field(&self.text_input, InputField::WorkspaceName, &draft.name, "名前", cx)),
                )
                .child(div().relative().flex_shrink_0()
                    .child(toolbar_button("workspace-location", &location, "場所を選ぶ", theme).child(crate::ui::icon(Icon::ChevronDown, px(14.), theme.fg[1]))
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.toggle_composer_menu(ComposerMenu::Location);
                            cx.notify();
                        })))
                    .when(self.composer_menu == Some(ComposerMenu::Location), |place| {
                        place.child(self.render_location_picker(gpui::Corner::TopLeft, cx))
                    }))
                .child(div().min_w_0()
                    .when(!picking_main, |field| field.flex_shrink_0())
                    .child(toolbar_button("workspace-folder", if draft.folder.is_empty() { "フォルダを選んでください" } else { &draft.folder },
                        "メインフォルダを選ぶ", theme).max_w_full()
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.pick_workspace_folder(false);
                            cx.notify();
                        })))
                    .when(picking_main, |field| field.flex().flex_col().flex_1().child(
                        self.render_folder_browser("workspace-main-browser", None, theme, cx),
                    )))
                .when(!draft.additional_folders.is_empty(), |panel| panel.child(
                    div().flex().flex_col().gap_1().flex_shrink_0().max_h(px(160.)).id("workspace-extra-folders").overflow_y_scroll()
                    .children(draft.additional_folders.iter().enumerate().map(|(index, path)| {
                        div().flex().items_center().gap_2()
                            .child(crate::theme::single_line(path.clone()).flex_1())
                            .child(crate::ui::icon_close_button(("workspace-extra-remove", index), "追加フォルダを外す", theme)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    if let Some(editor) = &mut root.workspace_editor {
                                        editor.draft.additional_folders.remove(index);
                                    }
                                    cx.notify();
                                })))
                    }))))
                .child(toolbar_button("workspace-extra-add", "追加フォルダを選ぶ", "追加フォルダを選ぶ", theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.pick_workspace_folder(true);
                        cx.notify();
                    })))
                .when(browsing && editor.picking_extra, |panel| panel.child(
                    self.render_folder_browser("workspace-extra-browser", None, theme, cx),
                ))
                .when(!draft.additional_folders.is_empty(), |panel| panel.child(div().text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1])).child("Grok は追加フォルダに未対応")))
                .when_some(editor.error.as_ref(), |panel, error| panel.child(div().text_color(rgb(theme.danger)).child(error.clone())))
                .child(div().flex().flex_shrink_0().items_center().gap_2().justify_end()
                    .when(id != 0, |row| row.child(control_button("workspace-remove", "削除", false, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            if let Err(error) = root.remove_workspace(id) {
                                if let Some(editor) = &mut root.workspace_editor { editor.error = Some(error); }
                            }
                            cx.notify();
                        }))))
                    .child(control_button("workspace-cancel", "キャンセル", false, theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.focus_composer();
                            root.workspace_editor = None;
                            cx.notify();
                        })))
                    .child(control_button("workspace-save", "保存", true, theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            if let Err(error) = root.save_workspace_editor() {
                                if let Some(editor) = &mut root.workspace_editor { editor.error = Some(error); }
                            }
                            cx.notify();
                        })))), crate::theme::MOTION_BASE, crate::theme::MOTION_SHIFT))
            .into_any_element()
    }
}

pub(in crate::root) fn folder_name(path: &str) -> String {
    if hisyocode_core::git::worktrees::is_scratch_path_str(path) {
        return "一時作業".into();
    }
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
        .to_owned()
}

#[cfg(test)]
mod recent_folder_tests {
    use super::*;

    #[gpui::test]
    fn folder_browser_stays_under_its_workspace_field_or_next_to_the_fresh_button(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| RootView::new());
        cx.simulate_resize(gpui::size(px(960.), px(720.)));
        view.update(cx, |root, cx| {
            root.edit_workspace(None);
            root.pick_workspace_folder(false);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let dialog = cx.debug_bounds("workspace-editor-panel").unwrap();
        let main = cx.debug_bounds("workspace-main-browser").unwrap();
        assert!(main.top() > dialog.top() && main.bottom() < dialog.bottom());
        assert!(cx.debug_bounds("folder-picker-popup").is_none());

        view.update(cx, |root, cx| {
            root.pick_workspace_folder(true);
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        assert!(view.read_with(cx, |root, _| root.workspace_editor.as_ref().unwrap().picking_extra));
        assert!(cx.debug_bounds("workspace-extra-browser").is_some());

        view.update(cx, |root, cx| {
            root.workspace_editor = None;
            root.open_new_thread().unwrap();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        view.update(cx, |root, cx| {
            root.open_folder_picker();
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        let button = cx.debug_bounds("fresh-folder").unwrap();
        let popup = cx.debug_bounds("folder-picker-popup").unwrap();
        assert_eq!(button.left(), popup.left());
        assert!(popup.size.width >= button.size.width);
        assert!(popup.bottom() <= button.top() || popup.top() >= button.bottom());
    }

    #[gpui::test]
    fn workspace_folder_pickers_show_twelve_rows_at_a_stable_height(cx: &mut gpui::TestAppContext) {
        let directory = super::super::tests::temp_home("workspace-folder-layout");
        let few = directory.join("few");
        let many = directory.join("many");
        for (path, count) in [(&few, 2), (&many, 299)] {
            for index in 0..count {
                std::fs::create_dir_all(path.join(format!("folder-{index:03}"))).unwrap();
            }
        }
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.draw(cx).clear());
        let measure = |cx: &mut gpui::VisualTestContext, selector: &'static str| {
            let dialog = cx.debug_bounds("workspace-editor-panel").unwrap();
            let browser = cx.debug_bounds(selector).unwrap();
            let list = cx.debug_bounds("folder-browser-list").unwrap();
            assert!(browser.top() > dialog.top() && browser.bottom() < dialog.bottom());
            assert!(list.top() > browser.top() && list.bottom() < browser.bottom());
            (dialog.size.height, browser.size.height, list.size.height)
        };

        for (extra, selector) in [(false, "workspace-main-browser"), (true, "workspace-extra-browser")] {
            let (view, cx) = cx.add_window_view(|_, _| {
                let mut root = RootView::new();
                root.fill.prefs.text_size = hisyocode_core::ui_prefs::TextSize::Standard;
                root.edit_workspace(None);
                root.workspace_editor.as_mut().unwrap().draft.folder = few.display().to_string();
                for index in 0..10 {
                    let path = many.join(format!("folder-{index:03}"));
                    root.recent_folders.record(&Location::Native, None, path.to_str().unwrap());
                }
                root.pick_workspace_folder(extra);
                root
            });
            cx.simulate_resize(gpui::size(px(1400.), px(900.)));
            draw(cx);
            cx.run_until_parked();
            draw(cx);
            assert!(cx.debug_bounds("folder-browser-row-2").is_some());
            assert!(cx.debug_bounds("folder-browser-row-3").is_none());
            let small = measure(cx, selector);

            view.update(cx, |root, cx| {
                root.focus_composer();
                root.workspace_editor.as_mut().unwrap().draft.folder = many.display().to_string();
                root.pick_workspace_folder(extra);
                cx.notify();
            });
            draw(cx);
            cx.run_until_parked();
            draw(cx);
            assert_eq!(measure(cx, selector), small);
            let list = cx.debug_bounds("folder-browser-list").unwrap();
            let twelfth = cx.debug_bounds("folder-browser-row-11")
                .unwrap_or_else(|| panic!("{selector}: twelfth row missing from {list:?}"));
            assert!(twelfth.bottom() <= list.bottom(), "{selector}: {twelfth:?} exceeds {list:?}");
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn folder_picker_and_workspace_creation_record_without_starting_a_thread() {
        let home = std::env::temp_dir().join("folder-picker-history");
        let main = home.join("main");
        let extra = home.join("extra");
        for path in [&main, &extra] {
            std::fs::create_dir_all(path).unwrap();
        }
        let main = main.display().to_string();
        let extra = extra.display().to_string();
        let mut root = RootView::new();
        root.term_base = Some(home.clone());
        root.open_folder_picker();
        root.select_browser_folder(main.clone());
        assert_eq!(root.recent_folders.folders(&Location::Native, None), [main.as_str()]);

        root.edit_workspace(None);
        root.pick_workspace_folder(false);
        root.select_browser_folder(main.clone());
        root.pick_workspace_folder(true);
        root.select_browser_folder(extra.clone());
        assert_eq!(root.recent_folders.folders(&Location::Native, None), [extra.as_str(), main.as_str()]);

        root.save_workspace_editor().unwrap();
        let saved = RecentFolders::load(&home).unwrap();
        assert_eq!(saved.folders(&Location::Native, None), [main.as_str(), extra.as_str()]);
        assert_eq!(root.workspaces.workspaces[0].additional_folders, [extra]);
        assert!(root.live.threads.is_empty());
    }
}
