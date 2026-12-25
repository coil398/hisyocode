use gpui::{AnyElement, ScrollStrategy, UniformListScrollHandle, uniform_list};
use hisyocode_core::{
    agent_projects::AgentProject,
    sys::{local_clock, local_date},
    project::work_split::UuidString,
};

use super::*;
use crate::{theme, ui};

struct Row {
    key: ThreadKey,
    title: String,
    agent: String,
    folder: String,
    updated_at: Option<u64>,
    in_project_folder: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Query,
    List,
    Cancel,
    Add,
}

pub(in crate::root) struct Dialog {
    pub(in crate::root) project: UuidString,
    pub(in crate::root) query: String,
    rows: Vec<Row>,
    visible: Vec<usize>,
    selected: BTreeSet<usize>,
    target: Target,
    cursor: usize,
    scroll: UniformListScrollHandle,
    error: Option<String>,
}

impl Dialog {
    pub(in crate::root) fn input_target(&self) -> Option<InputField> {
        (self.target == Target::Query).then_some(InputField::ProjectThreadQuery)
    }

    pub(in crate::root) fn focus_query(&mut self) {
        self.target = Target::Query;
    }

    pub(in crate::root) fn set_query(&mut self, query: String) {
        let needle = query.trim().to_lowercase();
        self.query = query;
        self.visible = self.rows.iter().enumerate().filter_map(|(index, row)| {
            (needle.is_empty() || row.title.to_lowercase().contains(&needle)
                || row.folder.to_lowercase().contains(&needle)).then_some(index)
        }).collect();
        self.cursor = 0;
        if !self.visible.is_empty() {
            self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        }
    }

    fn tab(&mut self, backward: bool) {
        let mut targets = vec![Target::Query];
        if !self.visible.is_empty() {
            targets.push(Target::List);
        }
        targets.push(Target::Cancel);
        if !self.selected.is_empty() {
            targets.push(Target::Add);
        }
        let index = targets.iter().position(|target| *target == self.target).unwrap_or(0);
        let offset = if backward { targets.len() - 1 } else { 1 };
        self.target = targets[(index + offset) % targets.len()];
        if self.target == Target::List {
            self.scroll.scroll_to_item(self.cursor, ScrollStrategy::Center);
        }
    }

    fn toggle(&mut self, cursor: usize) {
        self.target = Target::List;
        self.cursor = cursor;
        let index = self.visible[cursor];
        if !self.selected.remove(&index) {
            self.selected.insert(index);
        }
    }
}

impl RootView {
    fn project_thread_candidates(&self, project: &AgentProject) -> Vec<Row> {
        let home = self.refresh_home();
        let mut assigned = BTreeSet::new();
        for key in self.agent_projects.assigned_threads() {
            assigned.insert(self.thread_anchor(key));
            let native_key = key.0.split_once('/').and_then(|(provider, id)| {
                let native = hisyocode_core::event_replay::native_session_id(&home, id)?;
                Some(ThreadKey(format!("{provider}/{native}")))
            });
            if let Some(native_key) = native_key {
                assigned.insert(self.thread_anchor(&native_key));
            }
        }

        let mut rows: Vec<_> = self.list.sessions.iter().filter_map(|session| {
            let key = ThreadKey::of(session);
            let meta = self.sidebar.store.threads.get(&key);
            if session.parent.is_some() || threads::is_archived(meta) || threads::is_deleted(meta)
                || meta.is_some_and(|meta| meta.side_session)
                || !self.is_thread_anchor(&key)
                || assigned.contains(&key)
            {
                return None;
            }
            let active = self.active_switch_session(session);
            let info = self.live.thread_info(self.active_switch_thread_id(session));
            if info.is_some_and(|info| info.parent.is_some() || assigned.contains(&ThreadKey::of_agent(info))
                || info.native_session_id.as_deref()
                    .is_some_and(|id| assigned.contains(&ThreadKey::with_id(active, id))))
                || self.fresh_launches.get(&key).is_some_and(|launch| launch.project.is_some())
            {
                return None;
            }
            let cwd = active.cwd.as_ref().or(session.cwd.as_ref()).map(|path| path.to_string_lossy());
            let location = self.live.session_location(active);
            let in_project_folder = cwd.as_deref().is_some_and(|cwd| {
                project.folders.iter().any(|folder| folder.remote.is_none() && folder.location == location
                    && hisyocode_core::project::workspaces::folder_contains(&folder.path, cwd, &location))
            });
            Some(Row {
                key,
                title: self.presented_title(session).to_owned(),
                agent: session_list::agent_label(&active.agent),
                folder: cwd.as_deref().map_or_else(String::new, workspaces::folder_name),
                updated_at: session.updated_at.max(active.updated_at).or(active.started_at).or(session.started_at),
                in_project_folder,
            })
        }).collect();
        rows.sort_unstable_by(|a, b| {
            b.in_project_folder.cmp(&a.in_project_folder).then(b.updated_at.cmp(&a.updated_at)).then(a.key.cmp(&b.key))
        });
        rows
    }

    pub(in crate::root) fn open_project_thread_picker(&mut self, project: UuidString) {
        let Some(entry) = self.agent_projects.get(&project) else { return };
        let rows = self.project_thread_candidates(entry);
        self.close_overlays();
        self.reset_project_thread_query();
        self.focus_composer();
        self.project_thread_picker = Some(Dialog {
            project,
            query: String::new(),
            visible: (0..rows.len()).collect(),
            rows,
            selected: BTreeSet::new(),
            target: Target::Query,
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            error: None,
        });
    }

    pub(in crate::root) fn close_project_thread_picker(&mut self) {
        self.project_thread_picker = None;
        self.focus = Focus::List;
    }

    fn add_project_threads(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &self.project_thread_picker else { return };
        if dialog.selected.is_empty() {
            return;
        }
        let project = dialog.project.clone();
        let keys: Vec<_> = dialog.selected.iter().map(|&index| dialog.rows[index].key.clone()).collect();
        match self.set_threads_project(&keys, Some(project.clone())) {
            Ok(()) => {
                self.close_project_thread_picker();
                self.sidebar.sync_clock();
                self.sidebar.show_toast(&i18n::project_threads_added(self.fill.prefs.language, keys.len()), false);
                self.notify_sidebar(cx);
            }
            Err(error) => {
                hisyocode_core::dlog::err("agent_projects.add_threads", &format!("project={project} threads={} error={error}", keys.len()));
                if let Some(dialog) = &mut self.project_thread_picker {
                    dialog.error = Some(error);
                }
            }
        }
    }

    pub(in crate::root) fn project_thread_picker_key(&mut self, stroke: &str, held: bool, cx: &mut Context<Self>) -> bool {
        let Some(dialog) = &mut self.project_thread_picker else { return false };
        match stroke {
            "escape" => self.close_project_thread_picker(),
            "tab" | "shift-tab" => dialog.tab(stroke == "shift-tab"),
            "up" | "down" if matches!(dialog.target, Target::Query | Target::List) => {
                if !dialog.visible.is_empty() {
                    dialog.cursor = match (dialog.target, stroke) {
                        (Target::Query, "down") => 0,
                        (Target::Query, _) => dialog.visible.len() - 1,
                        (_, "down") => (dialog.cursor + 1).min(dialog.visible.len() - 1),
                        _ => dialog.cursor.saturating_sub(1),
                    };
                    dialog.target = Target::List;
                    dialog.scroll.scroll_to_item(dialog.cursor, ScrollStrategy::Center);
                }
            }
            "enter" | "space" if dialog.target == Target::Cancel => {
                if !held {
                    self.close_project_thread_picker();
                }
            }
            "enter" | "space" if stroke == "enter" || dialog.target == Target::Add => {
                if !held {
                    self.add_project_threads(cx);
                }
            }
            "space" if dialog.target == Target::List => {
                if !held {
                    dialog.toggle(dialog.cursor);
                }
            }
            _ => return false,
        }
        self.keyboard_navigation = true;
        true
    }

    pub(in crate::root) fn render_project_thread_picker(&self, window: &Window, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.project_thread_picker.as_ref()?;
        let project = self.agent_projects.get(&dialog.project)?;
        let theme = Theme::current();
        let viewport = window.viewport_size();
        let count = dialog.selected.len();
        let list = uniform_list(
            "project-thread-rows", dialog.visible.len(),
            cx.processor(move |root, range: std::ops::Range<usize>, _, cx| {
                let Some(dialog) = &root.project_thread_picker else { return Vec::new() };
                range.filter_map(|index| dialog.visible.get(index).map(|&row| {
                    root.render_project_thread_row(dialog, index, row, theme, cx)
                })).collect()
            }),
        ).track_scroll(dialog.scroll.clone()).flex_1().w_full().min_h_0();
        let cancel = ui::button_shell("project-thread-cancel", ui::ButtonVariant::Secondary, false, true, theme)
            .debug_selector(|| "project-thread-cancel".into())
            .when(self.keyboard_navigation && dialog.target == Target::Cancel, |button| button.border_color(rgb(theme.ring)))
            .child(self.label("キャンセル"))
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.close_project_thread_picker();
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }));
        let add = ui::button_shell("project-thread-add", ui::ButtonVariant::Primary, false, count > 0, theme)
            .debug_selector(|| "project-thread-add".into())
            .when(self.keyboard_navigation && dialog.target == Target::Add, |button| button.border_color(rgb(theme.ring)))
            .child(format!("{} ({count})", self.label("追加")))
            .when(count > 0, |button| button.on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.add_project_threads(cx);
                root.ensure_focus(cx).focus(window);
                cx.notify();
            })));
        let field = InputField::ProjectThreadQuery;
        Some(div().id("project-thread-picker").absolute().inset_0().occlude()
            .flex().justify_center().items_center()
            .child(ui::scrim("project-thread-scrim", theme).absolute().inset_0())
            .child(ui::surface_motion("project-thread-picker-motion", ui::modal_surface(theme)
                .id("project-thread-picker-panel").debug_selector(|| "project-thread-picker-panel".into()).occlude()
                .flex().flex_col().gap_3().w(theme::DIALOG_W).max_w(viewport.width * 0.94)
                .max_h(viewport.height * 0.92).h(viewport.height * 0.72)
                .child(theme::single_line(format!("{} · {}", self.label("スレッドを追加"), project.name))
                    .flex_shrink_0().font_weight(gpui::FontWeight::SEMIBOLD))
                .child(ui::input_shell("project-thread-query", dialog.input_target().is_some(), false, theme)
                    .debug_selector(|| "project-thread-query".into())
                    .min_h(theme::CONTROL_H).flex_shrink_0().flex().items_center().px(theme::SP_2)
                    .child(input_field(&self.text_input, field, &dialog.query, self.label("題名やフォルダ名で絞り込む"), cx)))
                .when_else(dialog.visible.is_empty(),
                    |panel| panel.child(div().flex_1().child(ui::empty_message(
                        Some(self.label("追加できるスレッドがありません").into()), theme))),
                    |panel| panel.child(list),
                )
                .when_some(dialog.error.clone(), |panel, error| panel.child(
                    ui::error_banner_shell(theme).child(div().min_w_0()
                        .child(self.label("スレッドを追加できませんでした"))
                        .child(div().text_size(theme::TEXT_XS).child(error)))
                ))
                .child(div().flex().flex_shrink_0().justify_end().gap_2().child(cancel).child(add)),
                theme::MOTION_BASE, theme::MOTION_SHIFT))
            .into_any_element())
    }

    fn render_project_thread_row(
        &self, dialog: &Dialog, index: usize, row_index: usize, theme: Theme, cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let row = &dialog.rows[row_index];
        let selected = dialog.selected.contains(&row_index);
        let focused = self.keyboard_navigation && dialog.target == Target::List && dialog.cursor == index;
        let meta = session_list::join_meta([row.agent.as_str(), row.folder.as_str()]);
        ui::menu_row_shell(("project-thread-row", row_index), true, theme)
            .debug_selector(|| format!("project-thread-row-{}", row.key.0))
            .h(theme::SIDEBAR_ROW_MIN_H)
            .when(selected, |row| row.bg(rgb(theme.bg[2])))
            .when(focused, |row| row.border_color(rgb(theme.ring)))
            .child(div().flex().flex_col().flex_1().min_w_0()
                .child(theme::single_line(row.title.clone()).text_color(rgb(theme.fg[0])))
                .child(theme::single_line(meta).text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1]))))
            .when_some(row.updated_at, |item, at| {
                let date = local_date(at);
                let clock = local_clock(at);
                let time = &clock[..5];
                let label = if date == local_date(self.sidebar.now_ms) {
                    time.to_owned()
                } else {
                    format!("{} {time}", &date[5..])
                };
                item.child(div().id("project-thread-time").flex_shrink_0().text_size(theme::TEXT_XS)
                    .tooltip(theme::tooltip(format!("{date} {time}")))
                    .child(label))
            })
            .child(div().size(theme::SP_4).flex_shrink_0()
                .when(selected, |mark| mark.child(ui::icon(Icon::Check, theme::SP_4, theme.fg[0]))))
            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                if let Some(dialog) = &mut root.project_thread_picker {
                    dialog.toggle(index);
                }
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }))
    }
}
