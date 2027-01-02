use std::collections::BTreeSet;
use std::ops::Range;

use gpui::{
    AnyElement, ClickEvent, Context, IntoElement, ScrollStrategy, SharedString,
    UniformListScrollHandle, Window, div, prelude::*, px, rgb, uniform_list,
};
use hisyocode_core::{
    project::session_groups::{SessionGroup, SessionGroups},
    sys::{local_clock, local_date},
    threads::{self, ThreadKey},
};

use super::sidebar_reorder::{SidebarItem, drag_handle, reorder_target};
use super::{Focus, RootView, SidebarContext, disclosure_icon, session_list, workspaces};
use crate::{
    root::text_input::{InputField, input_field},
    theme::{self, Theme},
    ui::{self, ButtonVariant, Icon},
};

pub(in crate::root) const SESSION_GROUP_PREFIX: &str = "session-group:";
pub(in crate::root) const SESSION_GROUPS_SECTION: &str = "session-groups";

pub(in crate::root) fn is_group(section: &str) -> bool {
    section.starts_with(SESSION_GROUP_PREFIX)
}

pub(in crate::root) fn group_id(section: &str) -> Option<&str> {
    let head = section.split('/').next()?;
    head.strip_prefix(SESSION_GROUP_PREFIX)
}

pub(in crate::root) fn group_section(id: &str) -> String {
    format!("{SESSION_GROUP_PREFIX}{id}")
}

pub(in crate::root) fn is_members_section(section: &str) -> bool {
    is_group(section) && section.ends_with("/members")
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::root) struct GroupSummary {
    pub(in crate::root) count: usize,
    pub(in crate::root) running: bool,
    pub(in crate::root) attention: bool,
    pub(in crate::root) unread: u64,
}

pub(in crate::root) struct SessionGroupEditor {
    pub(in crate::root) group_id: Option<String>,
    pub(in crate::root) name: String,
    pub(in crate::root) seed_threads: Vec<ThreadKey>,
    pub(in crate::root) adopt_open_grid: bool,
    error: Option<String>,
}

struct PickerRow {
    key: ThreadKey,
    title: String,
    agent: String,
    folder: String,
    remote_name: Option<String>,
    updated_at: Option<u64>,
    in_other_group: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum PickerTarget {
    Query,
    List,
    Cancel,
    Save,
}

pub(in crate::root) struct SessionGroupPicker {
    pub(in crate::root) group_id: String,
    pub(in crate::root) query: String,
    rows: Vec<PickerRow>,
    visible: Vec<usize>,
    selected: BTreeSet<ThreadKey>,
    original_order: Vec<ThreadKey>,
    target: PickerTarget,
    cursor: usize,
    scroll: UniformListScrollHandle,
    error: Option<String>,
}

impl SessionGroupPicker {
    pub(in crate::root) fn input_target(&self) -> Option<InputField> {
        (self.target == PickerTarget::Query).then_some(InputField::SessionGroupQuery)
    }

    pub(in crate::root) fn focus_query(&mut self) {
        self.target = PickerTarget::Query;
    }

    pub(in crate::root) fn set_query(&mut self, query: String) {
        let needle = query.trim().to_lowercase();
        self.query = query;
        self.visible = self
            .rows
            .iter()
            .enumerate()
            .filter_map(|(index, row)| {
                (needle.is_empty()
                    || row.title.to_lowercase().contains(&needle)
                    || row.folder.to_lowercase().contains(&needle)
                    || row.agent.to_lowercase().contains(&needle)
                    || row
                        .remote_name
                        .as_deref()
                        .is_some_and(|name| name.to_lowercase().contains(&needle)))
                .then_some(index)
            })
            .collect();
        self.cursor = 0;
        if !self.visible.is_empty() {
            self.scroll.scroll_to_item_strict(0, ScrollStrategy::Top);
        }
    }

    fn tab(&mut self, backward: bool) {
        let mut targets = vec![PickerTarget::Query];
        if !self.visible.is_empty() {
            targets.push(PickerTarget::List);
        }
        targets.push(PickerTarget::Cancel);
        targets.push(PickerTarget::Save);
        let index = targets
            .iter()
            .position(|target| *target == self.target)
            .unwrap_or(0);
        let offset = if backward { targets.len() - 1 } else { 1 };
        self.target = targets[(index + offset) % targets.len()];
        if self.target == PickerTarget::List {
            self.scroll
                .scroll_to_item(self.cursor, ScrollStrategy::Center);
        }
    }

    fn toggle(&mut self, cursor: usize) {
        let Some(&row_index) = self.visible.get(cursor) else {
            return;
        };
        self.target = PickerTarget::List;
        self.cursor = cursor;
        let key = &self.rows[row_index].key;
        if !self.selected.remove(key) {
            self.selected.insert(key.clone());
        }
    }

    fn ordered_selection(&self) -> Vec<ThreadKey> {
        let mut ordered = Vec::new();
        for key in &self.original_order {
            if self.selected.contains(key) && !ordered.contains(key) {
                ordered.push(key.clone());
            }
        }
        for row in &self.rows {
            if self.selected.contains(&row.key) && !ordered.contains(&row.key) {
                ordered.push(row.key.clone());
            }
        }
        ordered
    }
}

fn group_action_button(
    id: impl Into<gpui::ElementId>,
    icon: Icon,
    tooltip: &'static str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    ui::icon_button(id, icon, tooltip, ButtonVariant::Ghost, false, true, theme).size(px(22.))
}

fn running_dot(section: &str, theme: Theme) -> gpui::Div {
    let selector = format!("session-group-running-{section}");
    theme::dot(theme.status_bar(theme::StatusTone::Running)).debug_selector(|| selector)
}

impl RootView {
    pub(in crate::root) fn apply_session_groups(&mut self, groups: Result<SessionGroups, String>) {
        match groups {
            Ok(groups) => {
                if self
                    .session_group_editor
                    .as_ref()
                    .and_then(|editor| editor.group_id.as_deref())
                    .is_some_and(|id| groups.get(id).is_none())
                {
                    self.session_group_editor = None;
                }
                if self
                    .session_group_picker
                    .as_ref()
                    .is_some_and(|dialog| groups.get(&dialog.group_id).is_none())
                {
                    self.session_group_picker = None;
                }
                self.session_groups = std::sync::Arc::new(groups);
            }
            Err(error) => hisyocode_core::dlog::err("session_groups.load_ui", &error),
        }
    }

    pub(in crate::root) fn change_session_groups(
        &mut self,
        edit: impl FnOnce(&mut SessionGroups),
    ) -> Result<(), String> {
        let mut next = self.session_groups.clone();
        edit(std::sync::Arc::make_mut(&mut next));
        if let Some(home) = self.term_base.clone() {
            let snapshot = (*next).clone();
            self.save_state_file("preferences.session-groups.save", move || snapshot.save(&home))?;
        }
        self.session_groups = next;
        Ok(())
    }

    pub(in crate::root) fn session_group_eligible(&self, key: &ThreadKey) -> bool {
        if key.0.starts_with("hermes:") {
            return false;
        }
        let anchor = self.thread_anchor(key);
        let meta = self.sidebar.store.threads.get(&anchor);
        if threads::is_deleted(meta) || meta.is_some_and(|meta| meta.side_session) {
            return false;
        }
        if let Some((remote_id, thread_id)) = anchor.0.strip_prefix('@').and_then(|k| k.rsplit_once(':')) {
            if let Some(panel) = self.remotes.iter().find(|panel| panel.remote.id == remote_id) {
                let tid = hisyocode_core::agent::ThreadId(thread_id.to_owned());
                if panel.panel.threads.iter().any(|info| info.thread_id == tid && info.parent.is_some()) {
                    return false;
                }
                if panel.session(&tid).is_some_and(|session| session.parent.is_some()) {
                    return false;
                }
            }
            return true;
        }
        if let Some(session) = self.sidebar_session(&anchor) {
            if session.parent.is_some() {
                return false;
            }
            let active = self.active_switch_session(session);
            if self
                .live
                .thread_info(self.active_switch_thread_id(session))
                .is_some_and(|info| info.parent.is_some())
                || active.parent.is_some()
            {
                return false;
            }
        }
        true
    }

    pub(in crate::root) fn session_group_of(&self, key: &ThreadKey) -> Option<&SessionGroup> {
        let anchor = self.thread_anchor(key);
        self.session_groups
            .group_of(&anchor)
            .or_else(|| self.session_groups.group_of(key))
    }

    pub(in crate::root) fn session_group_muted(&self, key: &ThreadKey) -> bool {
        if self.session_groups.muted.is_empty() {
            return false;
        }
        let anchor = self.thread_anchor(key);
        if self
            .session_groups
            .group_id_of(&anchor)
            .or_else(|| self.session_groups.group_id_of(key))
            .is_some_and(|id| self.session_groups.is_muted(id))
        {
            return true;
        }
        if let Some(index) = self.sidebar_layout_cache.as_deref() {
            if let Some(id) = index.session_group_id(&anchor).or_else(|| index.session_group_id(key)) {
                return self.session_groups.is_muted(id);
            }
        }
        false
    }

    pub(in crate::root) fn create_session_group_with_threads(
        &mut self,
        name: String,
        seeds: Vec<ThreadKey>,
    ) -> Result<String, String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(self.label("グループ名を入力してください").into());
        }
        let mut threads = Vec::new();
        let mut seen = BTreeSet::new();
        for key in seeds {
            if self.session_group_eligible(&key) {
                let anchor = self.thread_anchor(&key);
                if seen.insert(anchor.clone()) {
                    threads.push(anchor);
                }
            }
        }
        let mut created_id = String::new();
        let mut inner_err = None;
        let name = trimmed.to_owned();
        self.change_session_groups(|groups| match groups.create_group(name, threads) {
            Ok(group) => created_id = group.id.clone(),
            Err(error) => inner_err = Some(error),
        })?;
        if let Some(error) = inner_err {
            return Err(error);
        }
        Ok(created_id)
    }

    #[cfg(test)]
    pub(in crate::root) fn create_session_group(
        &mut self,
        name: String,
        seed: Option<ThreadKey>,
    ) -> Result<String, String> {
        self.create_session_group_with_threads(name, seed.into_iter().collect())
    }

    pub(in crate::root) fn rename_session_group(&mut self, id: &str, name: String) -> Result<(), String> {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            return Err(self.label("グループ名を入力してください").into());
        }
        if self.session_groups.get(id).is_none() {
            return Err(self.label("グループが見つかりません").into());
        }
        let id = id.to_owned();
        let name = trimmed.to_owned();
        self.change_session_groups(|groups| {
            let _ = groups.rename_group(&id, name);
        })
    }

    pub(in crate::root) fn delete_session_group(&mut self, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.change_session_groups(|groups| {
            groups.delete_group(&id);
        })
    }

    pub(in crate::root) fn add_thread_to_session_group(
        &mut self,
        group_id: &str,
        key: &ThreadKey,
    ) -> Result<(), String> {
        if !self.session_group_eligible(key) {
            return Ok(());
        }
        let anchor = self.thread_anchor(key);
        let group_id = group_id.to_owned();
        self.change_session_groups(|groups| {
            groups.add_thread(&group_id, anchor);
        })
    }

    pub(in crate::root) fn remove_thread_from_session_group(&mut self, key: &ThreadKey) -> Result<(), String> {
        let anchor = self.thread_anchor(key);
        if self.session_groups.group_id_of(&anchor).is_none()
            && self.session_groups.group_id_of(key).is_none()
        {
            return Ok(());
        }
        let key = key.clone();
        self.change_session_groups(|groups| {
            groups.remove_thread(&anchor);
            if key != anchor {
                groups.remove_thread(&key);
            }
        })
    }

    pub(in crate::root) fn remove_threads_from_session_groups(&mut self, keys: &[ThreadKey]) {
        if self.session_groups.groups.is_empty() || keys.is_empty() {
            return;
        }
        let mut to_remove = BTreeSet::new();
        for key in keys {
            to_remove.insert(self.thread_anchor(key));
            to_remove.insert(key.clone());
        }
        let any_present = self
            .session_groups
            .groups
            .iter()
            .any(|group| group.threads.iter().any(|thread| to_remove.contains(thread)));
        if !any_present {
            return;
        }
        if let Err(error) = self.change_session_groups(|groups| {
            groups.remove_threads(&to_remove);
        }) {
            hisyocode_core::dlog::err("session_groups.remove_deleted", &error);
        }
    }

    pub(in crate::root) fn set_session_group_threads(
        &mut self,
        group_id: &str,
        threads: Vec<ThreadKey>,
    ) -> Result<(), String> {
        let mut normalized = Vec::new();
        let mut seen = BTreeSet::new();
        for key in threads {
            let anchor = self.thread_anchor(&key);
            if seen.insert(anchor.clone()) {
                normalized.push(anchor);
            }
        }
        let group_id = group_id.to_owned();
        self.change_session_groups(|groups| {
            groups.set_group_threads(&group_id, normalized);
        })
    }

    pub(in crate::root) fn reorder_session_group(
        &mut self,
        dragged_id: &str,
        target_id: &str,
        after: bool,
    ) -> Result<(), String> {
        if dragged_id == target_id {
            return Ok(());
        }
        let dragged_id = dragged_id.to_owned();
        let target_id = target_id.to_owned();
        self.change_session_groups(|groups| {
            groups.reorder_group(&dragged_id, &target_id, after);
        })
    }

    pub(in crate::root) fn reorder_session_group_thread(
        &mut self,
        group_id: &str,
        dragged: &ThreadKey,
        target: &ThreadKey,
        after: bool,
    ) -> Result<(), String> {
        if !self.session_group_eligible(dragged) {
            return Ok(());
        }
        let dragged = self.thread_anchor(dragged);
        let target = self.thread_anchor(target);
        if dragged == target {
            return Ok(());
        }
        let group_id = group_id.to_owned();
        self.change_session_groups(|groups| {
            groups.add_thread(&group_id, dragged.clone());
            groups.reorder_thread(&group_id, &dragged, &target, after);
        })
    }

    pub(in crate::root) fn toggle_session_group(&mut self, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.change_session_groups(|groups| groups.toggle_collapsed(&id))
    }

    pub(in crate::root) fn toggle_all_session_groups(&mut self) -> Result<(), String> {
        self.change_session_groups(SessionGroups::toggle_all_collapsed)
    }

    pub(in crate::root) fn toggle_session_group_muted(&mut self, id: &str) -> Result<(), String> {
        let id = id.to_owned();
        self.change_session_groups(|groups| groups.toggle_muted(&id))
    }

    pub(in crate::root) fn open_session_group_creator(&mut self, seed_thread: Option<ThreadKey>) {
        self.open_session_group_creator_with_threads(seed_thread.into_iter().collect(), false);
    }

    pub(in crate::root) fn open_session_group_creator_with_threads(
        &mut self,
        seed_threads: Vec<ThreadKey>,
        adopt_open_grid: bool,
    ) {
        self.close_overlays();
        self.reset_session_group_name();
        self.session_group_editor = Some(SessionGroupEditor {
            group_id: None,
            name: String::new(),
            seed_threads,
            adopt_open_grid,
            error: None,
        });
        self.focus = Focus::Composer;
    }

    pub(in crate::root) fn open_session_group_rename(&mut self, id: String) {
        let Some(name) = self.session_groups.get(&id).map(|group| group.name.clone()) else {
            return;
        };
        self.close_overlays();
        self.reset_session_group_name();
        self.session_group_editor = Some(SessionGroupEditor {
            group_id: Some(id),
            name,
            seed_threads: Vec::new(),
            adopt_open_grid: false,
            error: None,
        });
        self.focus = Focus::Composer;
    }

    pub(in crate::root) fn close_session_group_editor(&mut self) {
        self.session_group_editor = None;
        self.focus = Focus::List;
    }

    fn confirm_session_group_editor(&mut self, cx: &mut Context<Self>) {
        let Some(editor) = self.session_group_editor.as_ref() else {
            return;
        };
        let name = editor.name.clone();
        let group_id = editor.group_id.clone();
        let seed_threads = editor.seed_threads.clone();
        let adopt_open_grid = editor.adopt_open_grid;
        let result = match group_id {
            Some(id) => self.rename_session_group(&id, name).map(|()| None),
            None => self
                .create_session_group_with_threads(name, seed_threads)
                .map(Some),
        };
        match result {
            Ok(created_id) => {
                if adopt_open_grid {
                    if let Some(id) = created_id {
                        if self.session_grid.open
                            && matches!(
                                self.session_grid.source,
                                Some(
                                    super::session_grid::GridSource::AdHoc
                                        | super::session_grid::GridSource::Project(_)
                                )
                            )
                        {
                            let prefs = self.session_grid.prefs();
                            let group_id = id.clone();
                            let _ = self.change_session_groups(|groups| {
                                if let Some(group) = groups.get_mut(&group_id) {
                                    group.grid = prefs;
                                }
                            });
                            self.session_grid.source =
                                Some(super::session_grid::GridSource::Group(id));
                        }
                    }
                }
                self.close_session_group_editor();
                self.sync_session_grid_source(cx);
                self.notify_sidebar(cx);
            }
            Err(error) => {
                if let Some(editor) = &mut self.session_group_editor {
                    editor.error = Some(error);
                }
            }
        }
    }

    pub(in crate::root) fn session_group_editor_key(
        &mut self,
        stroke: &str,
        held: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.session_group_editor.is_none() {
            return false;
        }
        match stroke {
            "escape" => self.close_session_group_editor(),
            "enter" => {
                if !held {
                    self.confirm_session_group_editor(cx);
                }
            }
            _ => return false,
        }
        true
    }

    fn session_group_candidates(&self, group_id: &str) -> (Vec<PickerRow>, BTreeSet<ThreadKey>, Vec<ThreadKey>) {
        let original_order = self
            .session_groups
            .get(group_id)
            .map(|group| group.threads.clone())
            .unwrap_or_default();
        let selected: BTreeSet<ThreadKey> = original_order.iter().cloned().collect();
        let mut rows = Vec::new();
        for session in &self.list.sessions {
            let key = ThreadKey::of(session);
            let meta = self.sidebar.store.threads.get(&key);
            if session.parent.is_some()
                || threads::is_archived(meta)
                || threads::is_deleted(meta)
                || meta.is_some_and(|meta| meta.side_session)
                || !self.is_thread_anchor(&key)
            {
                continue;
            }
            let active = self.active_switch_session(session);
            if self
                .live
                .thread_info(self.active_switch_thread_id(session))
                .is_some_and(|info| info.parent.is_some())
            {
                continue;
            }
            let cwd = active.cwd.as_ref().or(session.cwd.as_ref()).map(|path| path.to_string_lossy());
            let in_other_group = self
                .session_groups
                .group_of(&key)
                .filter(|group| group.id != group_id)
                .map(|group| group.name.clone());
            rows.push(PickerRow {
                key,
                title: self.presented_title(session).to_owned(),
                agent: session_list::agent_label(&active.agent),
                folder: cwd.as_deref().map_or_else(String::new, workspaces::folder_name),
                remote_name: None,
                updated_at: session
                    .updated_at
                    .max(active.updated_at)
                    .or(active.started_at)
                    .or(session.started_at),
                in_other_group,
            });
        }
        for panel in &self.remotes {
            for info in crate::remote::sidebar_threads(&panel.panel.threads) {
                let key = ThreadKey(format!("@{}:{}", panel.remote.id, info.thread_id.0));
                let meta = self.sidebar.store.threads.get(&key);
                if threads::is_deleted(meta)
                    || meta.is_some_and(|meta| meta.side_session)
                    || info.parent.is_some()
                {
                    continue;
                }
                let session = panel.session(&info.thread_id);
                if session.is_some_and(|session| session.parent.is_some()) {
                    continue;
                }
                let title = session
                    .map(|session| self.presented_title(session).to_owned())
                    .or_else(|| info.prompt_title.clone())
                    .unwrap_or_else(|| info.thread_id.0.clone());
                let agent = session
                    .map(|session| session_list::agent_label(&session.agent))
                    .unwrap_or_else(|| info.provider.0.clone());
                let folder = session
                    .and_then(|session| session.cwd.as_ref())
                    .map(|path| workspaces::folder_name(&path.to_string_lossy()))
                    .unwrap_or_default();
                let updated_at = session.and_then(|session| session.updated_at.or(session.started_at));
                let in_other_group = self
                    .session_groups
                    .group_of(&key)
                    .filter(|group| group.id != group_id)
                    .map(|group| group.name.clone());
                rows.push(PickerRow {
                    key,
                    title,
                    agent,
                    folder,
                    remote_name: Some(panel.remote.name.clone()),
                    updated_at,
                    in_other_group,
                });
            }
        }
        rows.sort_unstable_by(|a, b| {
            let a_selected = selected.contains(&a.key);
            let b_selected = selected.contains(&b.key);
            b_selected
                .cmp(&a_selected)
                .then(b.updated_at.cmp(&a.updated_at))
                .then(a.key.cmp(&b.key))
        });
        (rows, selected, original_order)
    }

    pub(in crate::root) fn open_session_group_picker(&mut self, group_id: String) {
        if self.session_groups.get(&group_id).is_none() {
            return;
        }
        let (rows, selected, original_order) = self.session_group_candidates(&group_id);
        self.close_overlays();
        self.reset_session_group_query();
        self.focus_composer();
        self.session_group_picker = Some(SessionGroupPicker {
            group_id,
            query: String::new(),
            visible: (0..rows.len()).collect(),
            rows,
            selected,
            original_order,
            target: PickerTarget::Query,
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            error: None,
        });
    }

    pub(in crate::root) fn close_session_group_picker(&mut self) {
        self.session_group_picker = None;
        self.focus = Focus::List;
    }

    fn save_session_group_picker(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &self.session_group_picker else {
            return;
        };
        let group_id = dialog.group_id.clone();
        let threads = dialog.ordered_selection();
        match self.set_session_group_threads(&group_id, threads) {
            Ok(()) => {
                self.close_session_group_picker();
                self.sync_session_grid_source(cx);
                self.notify_sidebar(cx);
            }
            Err(error) => {
                if let Some(dialog) = &mut self.session_group_picker {
                    dialog.error = Some(error);
                }
            }
        }
    }

    pub(in crate::root) fn session_group_picker_key(
        &mut self,
        stroke: &str,
        held: bool,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(dialog) = &mut self.session_group_picker else {
            return false;
        };
        match stroke {
            "escape" => self.close_session_group_picker(),
            "tab" | "shift-tab" => dialog.tab(stroke == "shift-tab"),
            "up" | "down" if matches!(dialog.target, PickerTarget::Query | PickerTarget::List) => {
                if !dialog.visible.is_empty() {
                    dialog.cursor = match (dialog.target, stroke) {
                        (PickerTarget::Query, "down") => 0,
                        (PickerTarget::Query, _) => dialog.visible.len() - 1,
                        (_, "down") => (dialog.cursor + 1).min(dialog.visible.len() - 1),
                        _ => dialog.cursor.saturating_sub(1),
                    };
                    dialog.target = PickerTarget::List;
                    dialog
                        .scroll
                        .scroll_to_item(dialog.cursor, ScrollStrategy::Center);
                }
            }
            "enter" | "space" if dialog.target == PickerTarget::Cancel => {
                if !held {
                    self.close_session_group_picker();
                }
            }
            "enter" | "space" if stroke == "enter" || dialog.target == PickerTarget::Save => {
                if !held {
                    self.save_session_group_picker(cx);
                }
            }
            "space" if dialog.target == PickerTarget::List => {
                if !held {
                    dialog.toggle(dialog.cursor);
                }
            }
            _ => return false,
        }
        self.keyboard_navigation = true;
        true
    }

    pub(in crate::root) fn groups_sidebar_heading(
        &self,
        summary: GroupSummary,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let all_collapsed = self.session_groups.all_collapsed;
        let heading = if self.session_groups.groups.is_empty() {
            div()
                .id("groups-heading")
                .flex_1()
                .child(self.label("グループ"))
        } else {
            workspaces::disclosure_header(
                "groups-heading",
                theme,
                self.keyboard_navigation,
                cx,
                RootView::toggle_all_session_groups,
            )
            .flex()
            .flex_1()
            .items_center()
            .gap_1()
            .child(disclosure_icon(!all_collapsed, theme))
            .child(div().flex_1().child(self.label("グループ")))
            .when(all_collapsed && summary.running, |row| {
                row.child(running_dot(SESSION_GROUPS_SECTION, theme))
            })
            .when(all_collapsed && summary.attention, |row| {
                row.child(workspaces::attention_dot(SESSION_GROUPS_SECTION, theme))
            })
            .when(all_collapsed, |row| {
                row.children(ui::unread_badge(summary.unread, theme))
            })
            .when(summary.count > 0, |row| {
                row.child(workspaces::sidebar_count(summary.count, theme))
            })
        };
        div()
            .id("groups-read-menu")
            .flex()
            .justify_between()
            .items_center()
            .gap_1()
            .px_2()
            .py(theme::SP_HALF)
            .flex_shrink_0()
            .text_size(theme::TEXT_XS)
            .text_color(rgb(theme.fg[1]))
            .child(heading.debug_selector(|| "groups-heading".into()))
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(|root, event: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    root.open_section_read_menu(Some(SESSION_GROUPS_SECTION), event.position);
                    cx.notify();
                }),
            )
            .child(
                group_action_button("group-create", Icon::Plus, self.label("グループを追加"), theme)
                    .debug_selector(|| "group-create".into())
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.open_session_group_creator(None);
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    })),
            )
    }

    pub(in crate::root) fn session_group_header(
        &self,
        group: String,
        name: String,
        summary: GroupSummary,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = group_id(&group).unwrap_or_default().to_owned();
        let open = self.sidebar_group_open(&group);
        let hover_group = SharedString::from(group.clone());
        let header_selector = format!("section-{group}");
        let toggle_selector = format!("session-group-toggle-{id}");
        let add_selector = format!("session-group-add-{id}");
        let toggle_id = id.clone();
        let open_id = id.clone();
        let menu_id = id.clone();
        let add_id = id.clone();
        let running_id = id.clone();
        let item = SidebarItem::SessionGroup(id.clone());

        let chevron = div()
            .id(SharedString::from(toggle_selector.clone()))
            .debug_selector(move || toggle_selector)
            .flex()
            .items_center()
            .justify_center()
            .flex_shrink_0()
            .size(theme::SP_4)
            .rounded(theme::R_XS)
            .cursor_pointer()
            .hover(|style| style.bg(Theme::mix(theme.fg[0], theme.bg[2], 10)))
            .child(disclosure_icon(open, theme))
            .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                cx.stop_propagation();
                root.last_error = root.toggle_session_group(&toggle_id).err();
                cx.notify();
            }));

        let body = drag_handle(
            div()
                .id(SharedString::from(format!("session-group-body-{id}")))
                .flex()
                .flex_1()
                .min_w_0()
                .h_full()
                .items_center()
                .gap_1()
                .child(theme::single_line(name.clone()).flex_1().min_w_0())
                .when(!open && summary.running, |row| {
                    row.child(running_dot(&running_id, theme))
                })
                .when(!open && summary.attention, |row| {
                    row.child(workspaces::attention_dot(&group, theme))
                })
                .when(!open, |row| row.children(ui::unread_badge(summary.unread, theme)))
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.open_session_group_grid(&open_id, None, window, cx);
                    cx.notify();
                })),
            item.clone(),
            name,
            theme,
        )
        .cursor_pointer();

        let row = div()
            .id(hover_group.clone())
            .group(hover_group.clone())
            .debug_selector(move || header_selector)
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .h(theme::CONTROL_SM_H)
            .min_h(theme::CONTROL_SM_H)
            .px_1()
            .rounded(theme::R_SM)
            .border_1()
            .border_color(gpui::transparent_black())
            .text_size(theme::TEXT_XS)
            .text_color(rgb(theme.fg[1]))
            .hover(move |style| style.bg(rgb(theme.bg[2])))
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |root, event: &gpui::MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    root.show_sidebar_context(
                        SidebarContext::SessionGroup(menu_id.clone()),
                        event.position,
                    );
                    cx.notify();
                }),
            )
            .child(chevron)
            .child(body)
            .child(
                ui::reveal_on_hover(
                    group_action_button(
                        SharedString::from(add_selector.clone()),
                        Icon::Plus,
                        self.label("グループにスレッドを追加"),
                        theme,
                    )
                    .debug_selector(move || add_selector),
                    hover_group,
                    theme,
                )
                .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    cx.stop_propagation();
                    root.open_session_group_picker(add_id.clone());
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
            )
            .when(summary.count > 0, |row| {
                row.child(workspaces::sidebar_count(summary.count, theme))
            });

        reorder_target(row, item, theme, cx)
    }

    pub(in crate::root) fn session_group_menu(
        &self,
        id: String,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let section = group_section(&id);
        let keys = self.section_read_keys(Some(&section));
        let muted = self.session_groups.is_muted(&id);
        let grid_id = id.clone();
        let add_id = id.clone();
        let rename_id = id.clone();
        let mute_id = id.clone();
        let delete_id = id;
        ui::popover_surface(theme)
            .w(theme::MENU_W_MIN)
            .p_1()
            .flex()
            .flex_col()
            .child(
                ui::menu_row(
                    "session-group-open-grid",
                    None,
                    self.label("まとめて表示"),
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "session-group-open-grid".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.sidebar_context = None;
                    root.open_session_group_grid(&grid_id, None, window, cx);
                    cx.notify();
                })),
            )
            .child(
                ui::menu_row(
                    "session-group-add-threads",
                    None,
                    self.label("スレッドを追加"),
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "session-group-add-threads".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.sidebar_context = None;
                    root.open_session_group_picker(add_id.clone());
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
            )
            .child(
                ui::menu_row(
                    "session-group-rename",
                    None,
                    self.label("名前を変更"),
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "session-group-rename".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.sidebar_context = None;
                    root.open_session_group_rename(rename_id.clone());
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
            )
            .child(self.mark_all_read_row(keys, Vec::new(), theme, cx))
            .child(
                ui::menu_row(
                    "session-group-mute",
                    None,
                    self.label(if muted { "通知を再開" } else { "通知を止める" }),
                    false,
                    true,
                    theme,
                )
                .debug_selector(|| "session-group-mute".into())
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.sidebar_context = None;
                    root.last_error = root.toggle_session_group_muted(&mute_id).err();
                    cx.notify();
                })),
            )
            .child(div().mx_1().my_1().h(px(1.)).bg(rgb(theme.line)))
            .child(
                ui::menu_row_shell("session-group-delete", true, theme)
                    .debug_selector(|| "session-group-delete".into())
                    .child(
                        theme::single_line(self.label("グループを削除"))
                            .flex_1()
                            .text_color(rgb(theme.danger)),
                    )
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.sidebar_context = None;
                        root.last_error = root.delete_session_group(&delete_id).err();
                        root.sync_session_grid_source(cx);
                        root.notify_sidebar(cx);
                    })),
            )
    }

    pub(in crate::root) fn render_session_group_editor(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let editor = self.session_group_editor.as_ref()?;
        let theme = Theme::current();
        let is_rename = editor.group_id.is_some();
        let title = self.label(if is_rename {
            "名前を変更"
        } else {
            "新規グループを作成"
        });
        let confirm_label = self.label(if is_rename { "保存" } else { "作成" });
        let seed_summary = if editor.seed_threads.len() == 1 {
            self.sidebar_session(&editor.seed_threads[0])
                .map(|session| self.presented_title(session).to_owned())
        } else if editor.seed_threads.len() > 1 {
            Some(format!("{}", editor.seed_threads.len()))
        } else {
            None
        };

        Some(
            div()
                .id("session-group-editor")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .justify_center()
                .items_center()
                .child(ui::scrim("session-group-editor-scrim", theme).absolute().inset_0())
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.close_session_group_editor();
                    cx.notify();
                }))
                .child(
                    ui::surface_motion(
                        "session-group-editor-motion",
                        ui::modal_surface(theme)
                            .id("session-group-editor-panel")
                            .debug_selector(|| "session-group-editor-panel".into())
                            .occlude()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .w(theme::SHEET_W)
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .child(
                                div()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(title),
                            )
                            .when_some(seed_summary, |panel, thread_title| {
                                panel.child(
                                    theme::single_line(format!(
                                        "{}: {thread_title}",
                                        self.label("グループにスレッドを追加")
                                    ))
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[1])),
                                )
                            })
                            .child(
                                ui::input_shell(
                                    "session-group-name",
                                    self.input_target() == Some(InputField::SessionGroupName),
                                    false,
                                    theme,
                                )
                                .debug_selector(|| "session-group-name".into())
                                .min_h(theme::CONTROL_H)
                                .flex()
                                .items_center()
                                .px(theme::SP_2)
                                .child(input_field(
                                    &self.text_input,
                                    InputField::SessionGroupName,
                                    &editor.name,
                                    self.label("グループ名を入力"),
                                    cx,
                                )),
                            )
                            .when_some(editor.error.clone(), |panel, error| {
                                panel.child(ui::error_banner_shell(theme).child(error))
                            })
                            .child(
                                div()
                                    .flex()
                                    .justify_end()
                                    .gap_2()
                                    .child(
                                        ui::button_shell(
                                            "session-group-editor-cancel",
                                            ButtonVariant::Secondary,
                                            false,
                                            true,
                                            theme,
                                        )
                                        .debug_selector(|| "session-group-editor-cancel".into())
                                        .child(self.label("キャンセル"))
                                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                            root.close_session_group_editor();
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        })),
                                    )
                                    .child(
                                        ui::button_shell(
                                            "session-group-editor-save",
                                            ButtonVariant::Primary,
                                            false,
                                            true,
                                            theme,
                                        )
                                        .debug_selector(|| "session-group-editor-save".into())
                                        .child(confirm_label)
                                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                            root.confirm_session_group_editor(cx);
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        })),
                                    ),
                            ),
                        theme::MOTION_BASE,
                        theme::MOTION_SHIFT,
                    ),
                )
                .into_any_element(),
        )
    }

    pub(in crate::root) fn render_session_group_picker(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let dialog = self.session_group_picker.as_ref()?;
        let group = self.session_groups.get(&dialog.group_id)?;
        let theme = Theme::current();
        let viewport = window.viewport_size();
        let count = dialog.selected.len();
        let list = uniform_list(
            "session-group-picker-rows",
            dialog.visible.len(),
            cx.processor(move |root, range: Range<usize>, _, cx| {
                let Some(dialog) = &root.session_group_picker else {
                    return Vec::new();
                };
                range
                    .filter_map(|index| {
                        dialog.visible.get(index).map(|&row| {
                            root.render_session_group_picker_row(dialog, index, row, theme, cx)
                        })
                    })
                    .collect()
            }),
        )
        .track_scroll(dialog.scroll.clone())
        .flex_1()
        .w_full()
        .min_h_0();

        let cancel = ui::button_shell(
            "session-group-picker-cancel",
            ButtonVariant::Secondary,
            false,
            true,
            theme,
        )
        .debug_selector(|| "session-group-picker-cancel".into())
        .when(
            self.keyboard_navigation && dialog.target == PickerTarget::Cancel,
            |button| button.border_color(rgb(theme.ring)),
        )
        .child(self.label("キャンセル"))
        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
            root.close_session_group_picker();
            root.ensure_focus(cx).focus(window);
            cx.notify();
        }));

        let save = ui::button_shell(
            "session-group-picker-save",
            ButtonVariant::Primary,
            false,
            true,
            theme,
        )
        .debug_selector(|| "session-group-picker-save".into())
        .when(
            self.keyboard_navigation && dialog.target == PickerTarget::Save,
            |button| button.border_color(rgb(theme.ring)),
        )
        .child(format!("{} ({count})", self.label("保存")))
        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
            root.save_session_group_picker(cx);
            root.ensure_focus(cx).focus(window);
            cx.notify();
        }));

        Some(
            div()
                .id("session-group-picker")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .justify_center()
                .items_center()
                .child(ui::scrim("session-group-picker-scrim", theme).absolute().inset_0())
                .child(
                    ui::surface_motion(
                        "session-group-picker-motion",
                        ui::modal_surface(theme)
                            .id("session-group-picker-panel")
                            .debug_selector(|| "session-group-picker-panel".into())
                            .occlude()
                            .flex()
                            .flex_col()
                            .gap_3()
                            .w(theme::DIALOG_W)
                            .max_w(viewport.width * 0.94)
                            .max_h(viewport.height * 0.92)
                            .h(viewport.height * 0.72)
                            .child(
                                theme::single_line(format!(
                                    "{} · {}",
                                    self.label("スレッドを追加"),
                                    group.name
                                ))
                                .flex_shrink_0()
                                .font_weight(gpui::FontWeight::SEMIBOLD),
                            )
                            .child(
                                ui::input_shell(
                                    "session-group-picker-query",
                                    dialog.input_target().is_some(),
                                    false,
                                    theme,
                                )
                                .debug_selector(|| "session-group-picker-query".into())
                                .min_h(theme::CONTROL_H)
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .px(theme::SP_2)
                                .child(input_field(
                                    &self.text_input,
                                    InputField::SessionGroupQuery,
                                    &dialog.query,
                                    self.label("題名やフォルダ名で絞り込む"),
                                    cx,
                                )),
                            )
                            .when_else(
                                dialog.visible.is_empty(),
                                |panel| {
                                    panel.child(div().flex_1().child(ui::empty_message(
                                        Some(self.label("追加できるスレッドがありません").into()),
                                        theme,
                                    )))
                                },
                                |panel| panel.child(list),
                            )
                            .when_some(dialog.error.clone(), |panel, error| {
                                panel.child(ui::error_banner_shell(theme).child(error))
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_shrink_0()
                                    .justify_end()
                                    .gap_2()
                                    .child(cancel)
                                    .child(save),
                            ),
                        theme::MOTION_BASE,
                        theme::MOTION_SHIFT,
                    ),
                )
                .into_any_element(),
        )
    }

    fn render_session_group_picker_row(
        &self,
        dialog: &SessionGroupPicker,
        index: usize,
        row_index: usize,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let row = &dialog.rows[row_index];
        let selected = dialog.selected.contains(&row.key);
        let focused = self.keyboard_navigation
            && dialog.target == PickerTarget::List
            && dialog.cursor == index;
        let meta = session_list::join_meta([
            row.agent.as_str(),
            row.remote_name.as_deref().unwrap_or(""),
            row.folder.as_str(),
        ]);
        ui::menu_row_shell(("session-group-picker-row", row_index), true, theme)
            .debug_selector(|| format!("session-group-picker-row-{}", row.key.0))
            .h(theme::SIDEBAR_ROW_MIN_H)
            .when(selected, |item| item.bg(rgb(theme.bg[2])))
            .when(focused, |item| item.border_color(rgb(theme.ring)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .child(theme::single_line(row.title.clone()).text_color(rgb(theme.fg[0])))
                    .child(
                        theme::single_line(meta)
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1])),
                    ),
            )
            .when_some(row.in_other_group.clone(), |item, other| {
                item.child(
                    theme::single_line(other)
                        .flex_shrink_0()
                        .text_size(theme::TEXT_MICRO)
                        .text_color(rgb(theme.fg[2])),
                )
            })
            .when_some(row.updated_at, |item, at| {
                let date = local_date(at);
                let clock = local_clock(at);
                let time = &clock[..5];
                let label = if date == local_date(self.sidebar.now_ms) {
                    time.to_owned()
                } else {
                    format!("{} {time}", &date[5..])
                };
                item.child(
                    div()
                        .id(("session-group-picker-time", row_index))
                        .flex_shrink_0()
                        .text_size(theme::TEXT_XS)
                        .tooltip(theme::tooltip(format!("{date} {time}")))
                        .child(label),
                )
            })
            .child(
                div()
                    .size(theme::SP_4)
                    .flex_shrink_0()
                    .when(selected, |mark| {
                        mark.child(ui::icon(Icon::Check, theme::SP_4, theme.fg[0]))
                    }),
            )
            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                if let Some(dialog) = &mut root.session_group_picker {
                    dialog.toggle(index);
                }
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }))
    }
}

#[cfg(test)]
mod tests;
