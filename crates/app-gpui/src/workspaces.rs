use std::{collections::BTreeMap, path::Path};

use gpui::{div, prelude::*, px, rgb, ClickEvent, Context, IntoElement, SharedString, Window};
use hisyocode_core::{
    agent::ThreadId,
    threads::ThreadKey,
    workspaces::{Workspace, Workspaces},
};

use super::{ComposerMenu, Focus, RootView};
use crate::{
    root::text_input::{input_field, InputField},
    root::toolbar_button,
    settings::control_button,
    theme::Theme,
};

pub(super) type Sections = Vec<(String, String, Vec<ThreadKey>)>;

#[derive(Default)]
pub(super) struct WorkspaceEditor {
    pub(super) draft: Workspace,
    pub(super) picking_extra: bool,
    pub(super) selected_name: bool,
    error: Option<String>,
}

fn group_key(id: Option<u64>) -> String {
    id.map_or_else(|| "workspace:other".into(), |id| format!("workspace:{id}"))
}

fn workspace_button(
    id: impl Into<gpui::ElementId>,
    label: &str,
    tooltip: &str,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    toolbar_button(id, label, tooltip, theme).size(px(22.)).min_w(px(22.)).px_0()
}

impl RootView {
    pub(super) fn load_workspaces(&mut self, home: &Path) {
        match Workspaces::load(home) {
            Ok(workspaces) => self.workspaces = workspaces,
            Err(error) => self.workspace_error = Some(error),
        }
    }

    pub(crate) fn workspace_grouped(&self) -> bool {
        self.workspaces.grouped()
    }

    pub(super) fn toggle_workspace_grouping(&mut self) -> Result<(), String> {
        let grouped = !self.workspace_grouped();
        self.change_workspaces(|prefs| prefs.grouped = Some(grouped))
    }

    fn change_workspaces(&mut self, change: impl FnOnce(&mut Workspaces)) -> Result<(), String> {
        if let Some(error) = &self.workspace_error {
            return Err(error.clone());
        }
        let mut next = self.workspaces.clone();
        change(&mut next);
        if let Some(home) = &self.term_base {
            next.save(home)?;
        }
        self.workspaces = next;
        Ok(())
    }

    pub(super) fn record_workspace(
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

    pub(super) fn workspace_for_key(&self, key: &ThreadKey) -> Option<&Workspace> {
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

    pub(super) fn current_workspace(&self) -> Option<&Workspace> {
        if self.new_thread.open {
            return self.workspaces.get(self.new_thread.workspace?);
        }
        self.workspace_for_key(&self.displayed_key()?)
    }

    pub(super) fn workspace_sections(
        &self,
        sections: Sections,
        parents: &mut BTreeMap<ThreadKey, ThreadKey>,
        children: &mut BTreeMap<ThreadKey, Vec<ThreadKey>>,
    ) -> Sections {
        let membership: BTreeMap<_, _> = sections
            .iter()
            .flat_map(|(_, _, keys)| keys)
            .map(|key| {
                (
                    key.clone(),
                    self.workspace_for_key(key).map(|workspace| workspace.id),
                )
            })
            .collect();
        parents.retain(|child, parent| membership.get(child) == membership.get(parent));
        children.retain(|parent, keys| {
            keys.retain(|child| parents.get(child) == Some(parent));
            !keys.is_empty()
        });
        let mut grouped: BTreeMap<Option<u64>, [Vec<ThreadKey>; 3]> = BTreeMap::new();
        for key in sections.into_iter().flat_map(|(_, _, keys)| keys) {
            let id = membership[&key];
            let priority = usize::from(self.tree_row_status(&key, children).priority());
            grouped.entry(id).or_default()[priority].push(key);
        }
        let mut result = Vec::new();
        for (id, name) in self
            .workspaces
            .workspaces
            .iter()
            .map(|workspace| (Some(workspace.id), workspace.name.as_str()))
            .chain(std::iter::once((None, "その他")))
        {
            let states = grouped.remove(&id);
            if id.is_none() && states.is_none() {
                continue;
            }
            let group = group_key(id);
            result.push((group.clone(), name.into(), Vec::new()));
            let [waiting, working, done] = states.unwrap_or_default();
            for (status, label, keys) in [
                ("working", "実行中", working),
                ("active", "要対応", waiting),
                ("settled", "完了", done),
            ] {
                if !keys.is_empty() {
                    result.push((format!("{group}/{status}"), label.into(), keys));
                }
            }
        }
        result
    }

    pub(super) fn workspace_sidebar_heading(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .flex()
            .justify_between()
            .items_center()
            .gap_1()
            .px_3()
            .py_1()
            .flex_shrink_0()
            .child(div().text_size(crate::theme::TEXT_MICRO)
                .text_color(rgb(theme.fg[1])).child("ワークスペース"))
            .child(
                workspace_button("workspace-create", "+", "ワークスペースを追加", theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.edit_workspace(None);
                        cx.notify();
                    })),
            )
    }

    pub(super) fn workspace_group_header(
        &self,
        group: String,
        name: String,
        count: usize,
        selected_workspace: Option<u64>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = group
            .strip_prefix("workspace:")
            .and_then(|id| id.parse::<u64>().ok());
        let open = self.section_open(&group);
        let hover_group = SharedString::from(group.clone());
        let selector = format!("section-{group}");
        div()
            .id(hover_group.clone())
            .group(hover_group.clone())
            .flex()
            .items_center()
            .gap_1()
            .min_w_0()
            .px_1()
            .child(
                div()
                    .id("workspace-group-name")
                    .debug_selector(|| selector)
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1()
                    .px_1()
                    .py_1()
                    .cursor_pointer()
                    .rounded(crate::theme::R_SM)
                    .hover(|style| style.bg(rgb(theme.bg[2])))
                    .child(div().flex_shrink_0().text_color(rgb(theme.fg[1])).child(if open {
                        "▾"
                    } else {
                        "▸"
                    }))
                    .child(crate::theme::single_line(name))
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.open_sections
                            .insert(group.clone(), !root.section_open(&group));
                        cx.notify();
                    })),
            )
            .when_some(id, |row, id| {
                row.child(
                    div().id("workspace-actions").flex().flex_shrink_0().gap_1()
                        .when(selected_workspace != Some(id), |actions| {
                            actions.invisible().group_hover(hover_group, |style| style.visible())
                        })
                        .child(
                            workspace_button(
                                SharedString::from(format!("workspace-new-{id}")),
                                "+",
                                "ここで新規スレッド",
                                theme,
                            )
                            .debug_selector(move || format!("workspace-new-{id}"))
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.last_error = root.open_workspace_thread(id).err();
                                cx.notify();
                            })),
                        )
                        .child(
                            workspace_button(
                                SharedString::from(format!("workspace-edit-{id}")),
                                "…",
                                "ワークスペースを編集",
                                theme,
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.edit_workspace(Some(id));
                                cx.notify();
                            })),
                        ),
                )
            })
            .child(div().flex_shrink_0().px_2().text_size(crate::theme::TEXT_MICRO)
                .text_color(rgb(theme.fg[1])).child(count.to_string()))
    }

    fn edit_workspace(&mut self, id: Option<u64>) {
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
        self.change_workspaces(|workspaces| workspaces.put(draft))?;
        if id != 0 {
            self.open_sections.insert(group_key(Some(id)), true);
        }
        self.workspace_editor = None;
        Ok(())
    }

    fn remove_workspace(&mut self, id: u64) -> Result<(), String> {
        self.change_workspaces(|workspaces| workspaces.remove(id))?;
        self.open_sections.remove(&group_key(Some(id)));
        if self.new_thread.workspace == Some(id) {
            self.new_thread.workspace = None;
        }
        self.workspace_editor = None;
        Ok(())
    }

    pub(super) fn workspace_editor_key(&mut self, stroke: &str, cx: &mut Context<Self>) -> bool {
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
            "ctrl-v" | "cmd-v" => {
                if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
                    self.type_text(&text);
                }
            }
            "ctrl-a" | "cmd-a" => {
                self.workspace_editor.as_mut().unwrap().selected_name = true;
            }
            "backspace" => {
                let editor = self.workspace_editor.as_mut().unwrap();
                if std::mem::take(&mut editor.selected_name) {
                    editor.draft.name.clear();
                } else {
                    editor.draft.name.pop();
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
        editor.picking_extra = extra;
        let folder = editor.draft.folder.clone();
        let remote = editor.draft.remote.is_some();
        self.start_folder_picker(folder, remote);
    }

    pub(super) fn apply_workspace_folder(&mut self, path: String) {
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

    pub(super) fn render_workspace_editor(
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
        let anchor = self.folder_anchor.clone();
        div().id("workspace-editor").absolute().inset_0().occlude()
            .flex().justify_center().items_center().bg(gpui::rgba((theme.bg[1] << 8) | 0xB3))
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                if root.composer_menu.is_some() { root.focus_composer(); }
                else { root.workspace_editor = None; }
                cx.notify();
            }))
            .child(div().id("workspace-editor-panel").occlude()
                .flex().flex_col().gap_3().w(px(480.)).p_4()
                .rounded(crate::theme::R_MD).border_1().border_color(rgb(theme.line_strong)).bg(rgb(theme.card))
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(div().font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(if id == 0 { "ワークスペースを追加" } else { "ワークスペースを編集" }))
                .child(div().px_2().py_1().rounded(crate::theme::R_SM).border_1().border_color(rgb(theme.line))
                    .child(input_field(&self.text_input, InputField::WorkspaceName, &draft.name, "名前", cx)
                        .when(editor.selected_name, |text| text.bg(rgb(theme.bg[2])))))
                .child(div().relative()
                    .child(toolbar_button("workspace-location", &format!("{location} ▾"), "場所を選ぶ", theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.toggle_composer_menu(ComposerMenu::Location);
                            cx.notify();
                        })))
                    .when(self.composer_menu == Some(ComposerMenu::Location), |place| place.child(
                        gpui::deferred(gpui::anchored().anchor(gpui::Corner::TopLeft)
                            .snap_to_window_with_margin(px(8.)).child(self.render_location_picker(cx))).with_priority(2),
                    )))
                .child(div().relative().min_w_0()
                    .on_children_prepainted(move |bounds, _, _| anchor.set(bounds.first().copied()))
                    .child(toolbar_button("workspace-folder", if draft.folder.is_empty() { "フォルダを選ぶ" } else { &draft.folder },
                        "メインフォルダを選ぶ", theme).max_w_full()
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.pick_workspace_folder(false);
                            cx.notify();
                        })))
                    .when(self.composer_menu == Some(ComposerMenu::Folder), |picker| picker.child(self.render_folder_picker(window, cx))))
                .child(div().flex().flex_col().gap_1().max_h(px(160.)).id("workspace-extra-folders").overflow_y_scroll()
                    .children(draft.additional_folders.iter().enumerate().map(|(index, path)| {
                        div().flex().items_center().gap_2()
                            .child(crate::theme::single_line(path.clone()).flex_1())
                            .child(toolbar_button(("workspace-extra-remove", index), "×", "追加フォルダを外す", theme)
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    if let Some(editor) = &mut root.workspace_editor {
                                        editor.draft.additional_folders.remove(index);
                                    }
                                    cx.notify();
                                })))
                    })))
                .child(toolbar_button("workspace-extra-add", "追加フォルダを選ぶ", "追加フォルダを選ぶ", theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.pick_workspace_folder(true);
                        cx.notify();
                    })))
                .when(!draft.additional_folders.is_empty(), |panel| panel.child(div().text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1])).child("OpenCode・Grok・Devin：このプロバイダーは追加フォルダ未対応")))
                .when_some(editor.error.as_ref(), |panel, error| panel.child(div().text_color(rgb(theme.danger)).child(error.clone())))
                .child(div().flex().items_center().gap_2().justify_end()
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
                        })))))
            .into_any_element()
    }
}

fn folder_name(path: &str) -> String {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or(path)
        .to_owned()
}
