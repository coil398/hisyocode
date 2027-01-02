use std::{path::Path, sync::mpsc};

use gpui::{div, prelude::*, rgb, Context, Div, SharedString, Stateful};
use hisyocode_core::{
    settings_catalog,
    settings::sidebar_layout::{self, move_relative},
    settings::sidebar_plugins::{self, SidebarBlock, SidebarPluginsConfig, SidebarPosition},
};

use super::{projects, workspaces, RootView, Theme};
use hisyocode_core::threads::ThreadKey;

#[derive(Clone, PartialEq, Eq)]
pub(in crate::root) enum SidebarItem {
    Block(SidebarBlock),
    Plugin(String),
    Project { id: String, pinned: bool },
    SessionGroup(String),
    Thread(ThreadKey),
}

impl SidebarItem {
    fn accepts(&self, source: &Self) -> bool {
        self != source
            && match (self, source) {
                (Self::Block(_), Self::Block(_)) | (Self::Plugin(_), Self::Plugin(_)) => true,
                (Self::Project { pinned: a, .. }, Self::Project { pinned: b, .. }) => a == b,
                (Self::Project { id, .. }, Self::Thread(_)) => {
                    id.starts_with("folder:") || id.starts_with("workspace:") || projects::is_group(id)
                }
                (Self::SessionGroup(_), Self::SessionGroup(_)) => true,
                (Self::SessionGroup(_), Self::Thread(_)) => true,
                (Self::Thread(_), Self::Thread(_)) => true,
                _ => false,
            }
    }
}

pub(in crate::root) fn reorder_handle(
    handle: Stateful<Div>,
    item: SidebarItem,
    label: impl Into<SharedString>,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    reorder_target(drag_handle(handle, item.clone(), label, theme), item, theme, cx)
}

pub(in crate::root) fn drag_handle(
    handle: Stateful<Div>, item: SidebarItem, label: impl Into<SharedString>, theme: Theme,
) -> Stateful<Div> {
    let label = label.into();
    handle
        .drag_threshold(crate::theme::SP_1)
        .on_drag(item, move |_, _, _, cx| {
            cx.new(|_| DragPreview { label: label.clone(), theme })
        })
        .cursor(gpui::CursorStyle::OpenHand)
}

pub(in crate::root) fn reorder_target(
    row: Stateful<Div>,
    item: SidebarItem,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> Stateful<Div> {
    let target = |after| {
        let accepts = item.clone();
        let target = item.clone();
        div()
            .absolute()
            .left(crate::theme::SP_2)
            .right(crate::theme::SP_2)
            .h(gpui::relative(0.5))
            .border_color(gpui::transparent_black())
            .when(after, |edge| edge.bottom_0().border_b_2())
            .when(!after, |edge| edge.top_0().border_t_2())
            .can_drop(move |source, _, _| {
                source
                    .downcast_ref::<SidebarItem>()
                    .is_some_and(|source| accepts.accepts(source))
            })
            .drag_over::<SidebarItem>(move |style, _, _, _| style.border_color(rgb(theme.ring)))
            .on_drop(cx.listener(move |root, source: &SidebarItem, _, cx| {
                if let Err(error) = root.reorder_sidebar(source, &target, after, cx) {
                    root.last_error = Some(error);
                }
                cx.notify();
            }))
    };
    row.relative().child(target(false)).child(target(true))
}

struct DragPreview {
    label: SharedString,
    theme: Theme,
}

impl Render for DragPreview {
    fn render(&mut self, _: &mut gpui::Window, _: &mut Context<Self>) -> impl IntoElement {
        crate::ui::surface_motion(
            "sidebar-drag-preview",
            div().h(crate::theme::CONTROL_H).px(crate::theme::SP_2)
                .flex().items_center().rounded(crate::theme::R_SM)
                .border_1().border_color(rgb(self.theme.line_strong))
                .bg(rgb(self.theme.card)).opacity(0.95)
                .text_size(crate::theme::TEXT_SM).text_color(rgb(self.theme.fg[0]))
                .child(crate::theme::single_line(self.label.clone())),
            crate::theme::MOTION_FAST, crate::theme::MOTION_SHIFT,
        )
    }
}

enum Order {
    Blocks(Vec<SidebarBlock>),
    Plugins(Vec<String>),
    Projects(Vec<String>),
}

impl Order {
    fn save(&self, home: &Path) -> Result<(), String> {
        if let Self::Projects(ids) = self {
            return sidebar_layout::save_project_order(home, ids.clone());
        }
        settings_catalog::update(|| {
            let mut config = sidebar_plugins::load_config(home);
            self.apply_to_plugins(&mut config);
            sidebar_plugins::save_config(home, &config)
        })
    }

    fn apply_to_plugins(&self, config: &mut SidebarPluginsConfig) {
        match self {
            Self::Blocks(blocks) => {
                config.block_order.clone_from(blocks);
                config.position = if blocks
                    .iter()
                    .position(|block| *block == SidebarBlock::Plugins)
                    < blocks
                        .iter()
                        .position(|block| *block == SidebarBlock::Workspaces)
                {
                    SidebarPosition::Top
                } else {
                    SidebarPosition::Bottom
                };
            }
            Self::Plugins(ids) => config.plugin_order.clone_from(ids),
            Self::Projects(_) => {}
        }
    }
}

impl RootView {
    /// ピン同士、またはピン以外の通常のスレッド同士で、ドロップ先の前後へ移す。
    pub(crate) fn reorder_threads(
        &mut self,
        source: &ThreadKey,
        target: &ThreadKey,
        after: bool,
    ) -> Result<(), String> {
        if source == target {
            return Ok(());
        }
        if let Some((peer, _)) = source.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
            if target.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')).is_some_and(|(host, _)| host == peer) {
                if let Some(target_state) = self.remote_sidebar_state(target) {
                    let change = hisyocode_core::threads::ThreadPin::Relative { target: target_state.key.clone(), after };
                    self.send_sidebar_change(source, crate::remote::SidebarChange::Pin(change));
                }
            }
            return Ok(());
        }
        let sessions = self.owned_sidebar_sessions().into_owned();
        let sections = self.sidebar.sections(&sessions);
        let (section, mut list) = if sections.pinned.contains(source) && sections.pinned.contains(target) {
            self.sidebar.move_pin_relative(source, target, after);
            return Ok(());
        } else if sections.active.contains(source) && sections.active.contains(target) {
            ("active", sections.active)
        } else {
            return Ok(());
        };
        list.retain(|key| key != source);
        let Some(position) = list.iter().position(|key| key == target) else {
            return Ok(());
        };
        self.sidebar.drop_keys(
            &sessions,
            std::slice::from_ref(source),
            crate::sidebar::DropTarget::Index {
                section: section.into(),
                index: position + usize::from(after),
            },
        )?;
        if section == "active" && self.fill.sidebar.sort != sidebar_layout::ThreadSort::Manual {
            self.set_thread_sort(sidebar_layout::ThreadSort::Manual)?;
        }
        Ok(())
    }

    fn reorder_sidebar(
        &mut self,
        source: &SidebarItem,
        target: &SidebarItem,
        after: bool,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        match (source, target) {
            (SidebarItem::SessionGroup(source), SidebarItem::SessionGroup(target)) => {
                return self.reorder_session_group(source, target, after);
            }
            (SidebarItem::Thread(source), SidebarItem::SessionGroup(group_id)) => {
                return self.add_thread_to_session_group(group_id, source);
            }
            (SidebarItem::Thread(source), SidebarItem::Project { id, .. })
                if id.starts_with("folder:")
                    || id.starts_with("workspace:")
                    || projects::is_group(id) =>
            {
                return self.remove_thread_from_session_group(source);
            }
            (SidebarItem::Thread(source), SidebarItem::Thread(target)) => {
                let source_anchor = self.thread_anchor(source);
                let target_anchor = self.thread_anchor(target);
                let source_group = self.session_groups.group_id_of(&source_anchor).map(str::to_owned);
                let target_group = self.session_groups.group_id_of(&target_anchor).map(str::to_owned);
                if let Some(group_id) = target_group {
                    return self.reorder_session_group_thread(&group_id, source, target, after);
                }
                if source_group.is_some() {
                    return self.remove_thread_from_session_group(source);
                }
                return self.reorder_threads(source, target, after);
            }
            _ => {}
        }
        if self.sidebar_order_saving || !target.accepts(source) {
            return Ok(());
        }
        let order = match (source, target) {
            (SidebarItem::Block(source), SidebarItem::Block(target)) => {
                let mut blocks = self.plugins.config.blocks();
                move_relative(&mut blocks, source, target, after).then_some(Order::Blocks(blocks))
            }
            (SidebarItem::Plugin(source), SidebarItem::Plugin(target)) => {
                let mut ids: Vec<_> = self
                    .plugins
                    .config
                    .ordered_plugins(&self.plugins.descriptors)
                    .into_iter()
                    .filter(|desc| desc.id != "hermes")
                    .map(|desc| desc.id.clone())
                    .collect();
                move_relative(&mut ids, source, target, after).then_some(Order::Plugins(ids))
            }
            (
                SidebarItem::Project { id: source, pinned },
                SidebarItem::Project { id: target, .. },
            ) => {
                let index = self.cached_sidebar_layout();
                if index.project_pins.contains(source) != *pinned
                    || index.project_pins.contains(target) != *pinned
                {
                    return Ok(());
                }
                let mut ids: Vec<_> = index
                    .layout
                    .0
                    .iter()
                    .filter(|(id, _, _)| workspaces::sidebar_group(id) == Some(id.as_str()))
                    .map(|(id, _, _)| id.clone())
                    .collect();
                for id in &self.fill.sidebar.project_order {
                    if !ids.contains(id) {
                        ids.push(id.clone());
                    }
                }
                move_relative(&mut ids, source, target, after).then_some(Order::Projects(ids))
            }
            _ => return Ok(()),
        };
        let Some(order) = order else { return Ok(()) };
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let (saved, result) = mpsc::channel();
        self.save_state_file("preferences.sidebar.order.save", move || {
            let message = order
                .save(&home)
                .map(|()| order)
                .map_err(|error| format!("並び順を保存できません: {error}"));
            let _ = saved.send(message);
            Ok(())
        })?;
        self.sidebar_order_saving = true;
        cx.spawn(async move |root, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    result
                        .recv()
                        .unwrap_or_else(|_| Err("並び順を保存できません".into()))
                })
                .await;
            let _ = root.update(cx, |root, cx| {
                root.sidebar_order_saving = false;
                match result {
                    Ok(Order::Projects(ids)) => root.fill.sidebar.project_order = ids,
                    Ok(order) => {
                        order.apply_to_plugins(&mut root.plugins.config);
                        order.apply_to_plugins(root.plugins.saved_config.get_mut());
                    }
                    Err(error) => root.last_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use gpui::{point, px, size, Modifiers, MouseButton, Pixels, Point, VisualTestContext};
    use hisyocode_core::{project::project_meta, project::workspaces::Workspace};

    use super::*;
    use crate::root::{ListMode, TurnStatus};

    fn draw(cx: &mut VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    fn drag_start(
        cx: &mut VisualTestContext,
        source: &'static str,
        target: &'static str,
        after: bool,
    ) -> Point<Pixels> {
        let start = cx.debug_bounds(source).unwrap().center();
        let bounds = cx.debug_bounds(target).unwrap();
        let end = point(
            bounds.center().x,
            if after {
                bounds.bottom() - px(3.)
            } else {
                bounds.top() + px(3.)
            },
        );
        start_drag(cx, start, end);
        end
    }

    fn start_drag(cx: &mut VisualTestContext, start: Point<Pixels>, end: Point<Pixels>) {
        let modifiers = Modifiers::default();
        cx.simulate_mouse_move(start, None, modifiers);
        cx.simulate_mouse_down(start, MouseButton::Left, modifiers);
        cx.simulate_mouse_move(
            point(start.x + px(8.), start.y),
            MouseButton::Left,
            modifiers,
        );
        draw(cx);
        cx.simulate_mouse_move(end, MouseButton::Left, modifiers);
        draw(cx);
    }

    fn release(cx: &mut VisualTestContext, end: Point<Pixels>) {
        cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        cx.run_until_parked();
        draw(cx);
    }

    #[gpui::test]
    fn connected_hermes_and_other_blocks_reorder_across_full_headers(cx: &mut gpui::TestAppContext) {
        use SidebarBlock::{Hermes, Plugins, Workspaces};

        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.term_base = Some(home.path().into());
            root.start_plugins(home.path());
            root.list_mode = ListMode::Project;
            root.workspaces.put(Workspace {
                name: "Workspace".into(),
                folder: home.path().display().to_string(),
                ..Workspace::default()
            });
            root.connect_collapsed_hermes_for_sidebar_test();
            for id in ["gemini", "grok-bot", "muse"] {
                root.plugins.config.state_mut(id).enabled = true;
            }
            root.save_plugins_config().unwrap();
            root
        });
        cx.simulate_resize(size(px(1100.), px(880.)));
        draw(cx);
        assert_above(cx, "plugins-group-header", "hermes-group-header");
        assert_above(cx, "hermes-group-header", "workspace-read-menu");
        assert!(cx.debug_bounds("unread-count-1").is_some());
        assert!(cx.debug_bounds("hermes-row-1").is_none());

        let heading = |block| match block {
            Plugins => ("plugins-group-toggle", "plugins-group-header"),
            Hermes => ("hermes-group-name", "hermes-group-header"),
            Workspaces => ("workspace-heading", "workspace-read-menu"),
        };
        for (source, target, after, expected) in [
            (Hermes, Plugins, false, [Hermes, Plugins, Workspaces]),
            (Workspaces, Hermes, false, [Workspaces, Hermes, Plugins]),
            (Plugins, Hermes, false, [Workspaces, Plugins, Hermes]),
            (Plugins, Hermes, true, [Workspaces, Hermes, Plugins]),
            (Plugins, Workspaces, false, [Plugins, Workspaces, Hermes]),
            (Plugins, Workspaces, true, [Workspaces, Plugins, Hermes]),
            (Hermes, Workspaces, false, [Hermes, Workspaces, Plugins]),
            (Hermes, Workspaces, true, [Workspaces, Hermes, Plugins]),
            (Hermes, Plugins, true, [Workspaces, Plugins, Hermes]),
            (Workspaces, Plugins, true, [Plugins, Workspaces, Hermes]),
            (Workspaces, Plugins, false, [Workspaces, Plugins, Hermes]),
            (Workspaces, Hermes, true, [Plugins, Hermes, Workspaces]),
        ] {
            let handle = cx.debug_bounds(heading(source).0).unwrap();
            let start = point(handle.left() + px(40.), handle.center().y);
            let bounds = cx.debug_bounds(heading(target).1).unwrap();
            let end = point(bounds.right() - px(10.), if after {
                bounds.bottom() - px(3.)
            } else {
                bounds.top() + px(3.)
            });
            start_drag(cx, start, end);
            assert!(cx.update(|_, app| app.has_active_drag()), "{source:?}");
            release(cx, end);
            assert_eq!(sidebar_plugins::load_config(home.path()).blocks(), expected,
                "{source:?} relative to {target:?}, after={after}");
            for pair in expected.windows(2) {
                assert_above(cx, heading(pair[0]).1, heading(pair[1]).1);
            }
        }

        let bounds = cx.debug_bounds("plugins-group-header").unwrap();
        let end = point(bounds.right() - px(10.), bounds.top() + px(3.));
        for selector in ["hermes-new", "hermes-open-panel", "hermes-count"] {
            let start = cx.debug_bounds(selector).unwrap().center();
            start_drag(cx, start, end);
            assert!(!cx.update(|_, app| app.has_active_drag()), "{selector}");
            release(cx, end);
        }
        assert_eq!(sidebar_plugins::load_config(home.path()).blocks(), [Plugins, Hermes, Workspaces]);
        assert!(cx.debug_bounds("hermes-row-1").is_none());

        let panel = cx.debug_bounds("hermes-open-panel").unwrap().center();
        cx.simulate_click(panel, Modifiers::default());
        view.read_with(cx, |root, _| assert_eq!(root.panel_tab(), Some(crate::root::PanelTab::Hermes)));
    }

    fn assert_above(cx: &mut VisualTestContext, top: &'static str, bottom: &'static str) {
        assert!(
            cx.debug_bounds(top).unwrap().top() < cx.debug_bounds(bottom).unwrap().top(),
            "{top} should be above {bottom}"
        );
    }

    #[gpui::test]
    fn sidebar_reorder_plugins_and_blocks_persist_and_cancel(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.term_base = Some(home.path().into());
            root.start_plugins(home.path());
            root.hermes.enable_for_sidebar_test();
            for id in ["gemini", "grok-bot", "muse"] {
                root.plugins.config.state_mut(id).enabled = true;
            }
            root.save_plugins_config().unwrap();
            root
        });
        cx.simulate_resize(size(px(1100.), px(880.)));
        draw(cx);
        assert_above(cx, "plugin-row-gemini", "plugin-row-muse");
        assert_above(cx, "plugins-group-toggle", "hermes-group-name");
        assert_above(cx, "hermes-group-name", "workspace-heading");

        let end = drag_start(cx, "plugin-row-gemini", "workspace-heading", false);
        release(cx, end);
        assert!(sidebar_plugins::load_config(home.path())
            .plugin_order
            .is_empty());
        let end = drag_start(cx, "plugin-row-gemini", "plugin-row-muse", true);
        assert!(cx.update(|_, app| app.has_active_drag()));
        cx.simulate_keystrokes("escape");
        assert!(!cx.update(|_, app| app.has_active_drag()));
        release(cx, end);
        assert!(sidebar_plugins::load_config(home.path())
            .plugin_order
            .is_empty());

        let end = drag_start(cx, "plugin-row-gemini", "plugin-row-muse", true);
        release(cx, end);
        assert_above(cx, "plugin-row-muse", "plugin-row-gemini");

        let end = drag_start(cx, "hermes-group-name", "plugins-group-toggle", false);
        release(cx, end);
        assert_above(cx, "hermes-group-name", "plugins-group-toggle");
        let end = drag_start(cx, "workspace-heading", "plugins-group-toggle", false);
        release(cx, end);
        assert_above(cx, "hermes-group-name", "workspace-heading");
        assert_above(cx, "workspace-heading", "plugins-group-toggle");
        assert_eq!(
            sidebar_plugins::load_config(home.path()).blocks(),
            [
                SidebarBlock::Hermes,
                SidebarBlock::Workspaces,
                SidebarBlock::Plugins
            ]
        );

        view.update(cx, |root, cx| {
            root.start_plugins(home.path());
            root.hermes.enable_for_sidebar_test();
            cx.notify();
        });
        draw(cx);
        assert_above(cx, "hermes-group-name", "workspace-heading");
        assert_above(cx, "workspace-heading", "plugins-group-toggle");
        assert_above(cx, "plugin-row-muse", "plugin-row-gemini");
    }

    #[gpui::test]
    fn sidebar_reorder_projects_stay_in_pin_group_and_restore(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut thread =
                crate::root::test_session("sidebar-project", "Thread", TurnStatus::Completed);
            thread.cwd = Some("/projects/a".into());
            let mut root = RootView::with_sessions(vec![thread]);
            root.term_base = Some(home.path().into());
            root.refresh.frame.default_permission =
                Some(hisyocode_core::session::PermissionMode::Supervised);
            root.list_mode = ListMode::Project;
            for (name, folder, pinned) in [
                ("A", "/projects/a", true),
                ("B", "/projects/b", true),
                ("C", "/projects/c", false),
                ("D", "/projects/d", false),
            ] {
                if pinned {
                    project_meta::set_pin(home.path(), Path::new(folder), true).unwrap();
                }
                root.workspaces.put(Workspace {
                    name: name.into(),
                    folder: folder.into(),
                    ..Workspace::default()
                });
            }
            root.refresh.frame.projects = project_meta::load(home.path());
            root
        });
        cx.simulate_resize(size(px(1100.), px(880.)));
        draw(cx);
        let [a, b, c, d] = [
            "section-workspace:1",
            "section-workspace:2",
            "section-workspace:3",
            "section-workspace:4",
        ];
        view.read_with(cx, |root, _| {
            let pins = root.compute_sidebar_index().project_pins;
            assert_eq!(
                pins.into_iter().collect::<Vec<_>>(),
                ["workspace:1", "workspace:2"]
            );
        });

        let end = drag_start(cx, b, c, true);
        release(cx, end);
        assert_eq!(
            sidebar_layout::load(home.path()).project_order,
            Vec::<String>::new()
        );

        let end = drag_start(cx, b, a, false);
        release(cx, end);
        let end = drag_start(cx, c, d, true);
        release(cx, end);
        assert_eq!(
            sidebar_layout::load(home.path()).project_order,
            ["workspace:2", "workspace:1", "workspace:4", "workspace:3"]
        );

        view.update(cx, |root, cx| {
            root.fill.sidebar = sidebar_layout::load(home.path());
            cx.notify();
        });
        draw(cx);
        assert_above(cx, b, a);
        assert_above(cx, a, d);
        assert_above(cx, d, c);

        let end = drag_start(cx, "thread-codex/sidebar-project", b, false);
        release(cx, end);
        assert_above(cx, b, a);
    }

    #[gpui::test]
    fn sidebar_reorder_write_failure_keeps_previous_rows(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.term_base = Some(home.path().into());
            root.start_plugins(home.path());
            for id in ["gemini", "muse"] {
                root.plugins.config.state_mut(id).enabled = true;
            }
            root.start_state_writer(home.path().into());
            root
        });
        std::fs::create_dir_all(sidebar_plugins::config_path(home.path())).unwrap();
        cx.simulate_resize(size(px(1100.), px(880.)));
        draw(cx);
        let end = drag_start(cx, "plugin-row-gemini", "plugin-row-muse", true);
        release(cx, end);
        assert_above(cx, "plugin-row-gemini", "plugin-row-muse");
        view.read_with(cx, |root, _| {
            assert!(root
                .last_error
                .as_deref()
                .is_some_and(|error| error.contains("並び順を保存できません")));
            assert!(root.plugins.config.plugin_order.is_empty());
        });
    }
}
