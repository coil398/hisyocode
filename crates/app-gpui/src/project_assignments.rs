use super::*;
use super::{composer_controls::ranked_catalog_models, fanout_ui::Destination};
use crate::{theme, ui};
use gpui::{ScrollStrategy, UniformListScrollHandle, uniform_list};
use hisyocode_core::{
    account_profiles::{self, AccountHome},
    agent_projects::{self, ProjectRole},
    model_catalog::{Model, ModelState},
    usage_history::limit_display,
    work_split::UuidString,
};

#[derive(Clone, Debug, PartialEq, Eq)]
enum Target {
    Name(usize),
    Picker(usize),
    Remove(usize),
    Add,
    Provider(String),
    ModelQuery,
    Models,
    Effort(Option<String>),
    Account(usize),
    Cancel,
    Save,
}

struct RolePicker {
    index: usize,
    query: String,
    cursor: usize,
    scroll: UniformListScrollHandle,
}

impl RolePicker {
    fn new(index: usize) -> Self {
        Self {
            index,
            query: String::new(),
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
        }
    }

    fn search(&mut self, query: String) {
        self.query = query;
        self.cursor = 0;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }
}

struct Account {
    provider: &'static str,
    name: String,
    label: String,
}

pub(super) struct Dialog {
    project: UuidString,
    location: Location,
    roles: Vec<ProjectRole>,
    accounts: BTreeMap<String, Vec<String>>,
    rows: Vec<Account>,
    picker: Option<RolePicker>,
    target: Target,
    scroll: gpui::ScrollHandle,
    load_error: bool,
    error: Option<String>,
}

impl Dialog {
    pub(super) fn field(&self) -> Option<InputField> {
        match self.target {
            Target::Name(index) => Some(InputField::ProjectRoleName(index)),
            Target::ModelQuery => Some(InputField::ProjectRoleModelQuery),
            _ => None,
        }
    }

    pub(super) fn focus_model_query(&mut self) {
        self.target = Target::ModelQuery;
    }

    pub(super) fn model_query(&self) -> &str {
        self.picker.as_ref().map_or("", |picker| &picker.query)
    }

    pub(super) fn set_model_query(&mut self, query: String) {
        if let Some(picker) = &mut self.picker {
            picker.search(query);
        }
    }

    pub(super) fn focus_name(&mut self, index: usize) {
        self.target = Target::Name(index);
    }

    pub(super) fn name(&self, index: usize) -> &str {
        self.roles.get(index).map_or("", |role| role.name.as_str())
    }

    pub(super) fn set_name(&mut self, index: usize, name: String) {
        if let Some(role) = self.roles.get_mut(index) {
            role.name = name;
        }
    }

    fn targets(&self, providers: Vec<String>, model: Option<&Model>) -> Vec<Target> {
        let mut picker_targets = providers
            .into_iter()
            .map(Target::Provider)
            .collect::<Vec<_>>();
        picker_targets.extend([Target::ModelQuery, Target::Models]);
        if let Some(model) = model.filter(|model| !model.efforts.is_empty()) {
            picker_targets.extend(
                std::iter::once(Target::Effort(None)).chain(
                    model
                        .efforts
                        .iter()
                        .cloned()
                        .map(|effort| Target::Effort(Some(effort))),
                ),
            );
        }
        (0..self.roles.len())
            .flat_map(|index| {
                [
                    Target::Name(index),
                    Target::Picker(index),
                    Target::Remove(index),
                ]
                .into_iter()
                .chain(
                    self.picker
                        .as_ref()
                        .filter(move |picker| picker.index == index)
                        .into_iter()
                        .flat_map(|_| picker_targets.iter().cloned()),
                )
            })
            .chain([Target::Add])
            .chain((0..self.rows.len()).map(Target::Account))
            .chain([Target::Cancel, Target::Save])
            .collect()
    }

    fn focus_target(&mut self, target: Target) {
        let open_index = self.picker.as_ref().map(|picker| picker.index);
        let extra = usize::from(open_index.is_some());
        let item = match target {
            Target::Name(index) | Target::Picker(index) | Target::Remove(index) => {
                Some(index + 1 + usize::from(open_index.is_some_and(|open| open < index)))
            }
            Target::Provider(_) | Target::ModelQuery | Target::Models | Target::Effort(_) => {
                open_index.map(|index| index + 2)
            }
            Target::Add => Some(self.roles.len() + 1 + extra),
            Target::Account(index) => Some(self.roles.len() + 3 + extra + index),
            Target::Cancel | Target::Save => None,
        };
        if let Some(item) = item {
            self.scroll.scroll_to_item(item);
        }
        self.target = target;
    }

    fn selected_model<'a>(
        &self,
        catalog: &'a ModelCatalog,
        role: &ProjectRole,
    ) -> Option<&'a Model> {
        let id = role.model.as_deref()?;
        catalog
            .get(role.provider.as_str(), &self.location)?
            .models
            .iter()
            .find(|model| model.matches_id(id))
    }

    fn toggle(&mut self, index: usize) {
        let account = &self.rows[index];
        let allowed = self.accounts.entry(account.provider.into()).or_default();
        if let Some(index) = allowed.iter().position(|name| name == &account.name) {
            allowed.remove(index);
        } else {
            allowed.push(account.name.clone());
        }
        if allowed.is_empty() {
            self.accounts.remove(account.provider);
        }
    }
}

impl RootView {
    pub(super) fn open_project_assignments(&mut self, id: UuidString) {
        let Some(project) = self.agent_projects.get(&id) else {
            return;
        };
        let location = project
            .local_folders()
            .next()
            .map_or(Location::Native, |folder| folder.location.clone());
        let mut dialog = Dialog {
            project: id,
            location,
            roles: project.roles.clone(),
            accounts: project.accounts.clone(),
            rows: Vec::new(),
            picker: None,
            target: Target::Cancel,
            scroll: gpui::ScrollHandle::new(),
            load_error: false,
            error: None,
        };
        let home = self.refresh_home();
        match AccountHome::for_location(&home, &dialog.location) {
            Ok(home) => {
                for provider in account_profiles::PROVIDERS {
                    match home.names(provider) {
                        Ok(names) if !names.is_empty() => {
                            let labels = home.labels(provider);
                            dialog
                                .rows
                                .extend(std::iter::once(String::new()).chain(names).map(|name| {
                                    let label = if name.is_empty() && !labels.contains_key("") {
                                        self.label("既定のアカウント").into()
                                    } else {
                                        account_profiles::display_name(
                                            &labels,
                                            (!name.is_empty()).then_some(name.as_str()),
                                        )
                                    };
                                    Account {
                                        provider,
                                        name,
                                        label,
                                    }
                                }));
                        }
                        Ok(_) => {}
                        Err(error) => {
                            hisyocode_core::dlog::err(
                                "agent_projects.load_account_profiles",
                                &error,
                            );
                            dialog.load_error = true;
                        }
                    }
                }
            }
            Err(error) => {
                hisyocode_core::dlog::err("agent_projects.load_account_profiles", &error);
                dialog.load_error = true;
            }
        }
        dialog.target = dialog.targets(Vec::new(), None).remove(0);
        self.focus_composer();
        self.reset_project_role_inputs();
        if let Some(editor) = &mut self.project_editor {
            editor.assignments_focused = true;
            editor.confirm_tasks_focused = false;
        }
        self.project_assignments = Some(dialog);
    }

    fn close_project_assignments(&mut self) {
        self.reset_project_role_inputs();
        self.project_assignments = None;
        self.focus_composer();
    }

    fn project_assignment_providers(&self, dialog: &Dialog) -> Vec<String> {
        self.fanout_providers(&Destination {
            remote: None,
            location: dialog.location.clone(),
        })
    }

    fn project_role_providers(&self, dialog: &Dialog, role: &ProjectRole) -> Vec<String> {
        let mut providers = self.project_assignment_providers(dialog);
        if !providers.contains(&role.provider.0) {
            providers.insert(0, role.provider.0.clone());
        }
        providers
    }

    fn project_role_models(&self, dialog: &Dialog, picker: &RolePicker) -> Option<Vec<Model>> {
        let (generation, prefs) = self.frame_data().model_prefs.as_ref()?;
        (*generation == self.settings.data_generation).then(|| {
            ranked_catalog_models(
                &self.models,
                &dialog.location,
                &dialog.roles[picker.index].provider,
                prefs,
                &picker.query,
            )
        })
    }

    fn close_project_role_picker(&mut self) {
        let dialog = self.project_assignments.as_mut().unwrap();
        if let Some(picker) = dialog.picker.take() {
            dialog.focus_target(Target::Picker(picker.index));
            self.reset_project_role_query();
        }
    }

    fn select_project_role_model(&mut self, cursor: usize, model: Option<&Model>) {
        let dialog = self.project_assignments.as_mut().unwrap();
        let picker = dialog.picker.as_mut().unwrap();
        picker.cursor = cursor;
        let role = &mut dialog.roles[picker.index];
        let id = model.map(|model| model.id.clone());
        if role.model != id {
            if !role
                .effort
                .as_ref()
                .is_some_and(|effort| model.is_some_and(|model| model.efforts.contains(effort)))
            {
                role.effort = None;
            }
            role.model = id;
        }
        dialog.focus_target(Target::Models);
    }

    fn activate_project_assignment(&mut self, target: Target) {
        let first_provider = if target == Target::Add {
            self.project_assignment_providers(self.project_assignments.as_ref().unwrap())
                .into_iter()
                .next()
        } else {
            None
        };
        let dialog = self.project_assignments.as_mut().unwrap();
        match target {
            Target::Name(_) | Target::ModelQuery | Target::Models => {}
            Target::Picker(index)
                if dialog
                    .picker
                    .as_ref()
                    .is_some_and(|picker| picker.index == index) =>
            {
                self.close_project_role_picker();
            }
            Target::Picker(index) => {
                dialog.picker = Some(RolePicker::new(index));
                dialog.focus_target(Target::Picker(index));
                self.reset_project_role_query();
            }
            Target::Remove(index) => {
                dialog.roles.remove(index);
                if let Some(picker) = &mut dialog.picker {
                    if picker.index == index {
                        dialog.picker = None;
                    } else if picker.index > index {
                        picker.index -= 1;
                    }
                }
                dialog.focus_target(if index < dialog.roles.len() {
                    Target::Name(index)
                } else {
                    Target::Add
                });
                self.reset_project_role_inputs();
            }
            Target::Add => {
                let index = dialog.roles.len();
                dialog.roles.push(ProjectRole {
                    name: String::new(),
                    provider: ProviderId(first_provider.unwrap_or_else(|| "claude".into())),
                    model: None,
                    effort: None,
                });
                dialog.picker = Some(RolePicker::new(index));
                dialog.focus_target(Target::Name(index));
                self.reset_project_role_query();
            }
            Target::Provider(ref provider) => {
                let picker = dialog.picker.as_mut().unwrap();
                let role = &mut dialog.roles[picker.index];
                if &role.provider.0 != provider {
                    role.provider.0.clone_from(provider);
                    role.model = None;
                    role.effort = None;
                    picker.search(String::new());
                    self.reset_project_role_query();
                }
                self.project_assignments
                    .as_mut()
                    .unwrap()
                    .focus_target(target);
            }
            Target::Effort(ref effort) => {
                let index = dialog.picker.as_ref().unwrap().index;
                dialog.roles[index].effort.clone_from(effort);
                dialog.focus_target(target);
            }
            Target::Account(index) => {
                dialog.target = target;
                dialog.toggle(index);
            }
            Target::Cancel => self.close_project_assignments(),
            Target::Save => self.save_project_assignments(),
        }
    }

    fn save_project_assignments(&mut self) {
        let validation_error = self.label("担当の名前を入力してください");
        let home = self.refresh_home();
        let dialog = self.project_assignments.as_mut().unwrap();
        if let Some(index) = dialog
            .roles
            .iter()
            .position(|role| role.name.trim().is_empty())
        {
            dialog.error = Some(validation_error.into());
            dialog.focus_target(Target::Name(index));
            return;
        }
        match agent_projects::update(&home, &dialog.project, |project| {
            project.roles.clone_from(&dialog.roles);
            project.accounts.clone_from(&dialog.accounts);
        }) {
            Ok(_) => {
                self.reload_agent_projects();
                self.close_project_assignments();
            }
            Err(error) => {
                hisyocode_core::dlog::err("agent_projects.save_assignments", &error);
                dialog.error = Some(error);
            }
        }
    }

    pub(super) fn project_assignments_key(&mut self, stroke: &str) -> bool {
        let Some(dialog) = &self.project_assignments else {
            return false;
        };
        match stroke {
            "escape" if dialog.picker.is_some() => self.close_project_role_picker(),
            "escape" => self.close_project_assignments(),
            "tab" | "shift-tab" => {
                self.keyboard_navigation = true;
                let (providers, model) = dialog.picker.as_ref().map_or_else(
                    || (Vec::new(), None),
                    |picker| {
                        let role = &dialog.roles[picker.index];
                        (
                            self.project_role_providers(dialog, role),
                            dialog.selected_model(&self.models, role),
                        )
                    },
                );
                let targets = dialog.targets(providers, model);
                let anchor = dialog
                    .picker
                    .as_ref()
                    .map_or(Target::Add, |picker| Target::Picker(picker.index));
                let current = targets
                    .iter()
                    .position(|target| *target == dialog.target)
                    .or_else(|| targets.iter().position(|target| *target == anchor))
                    .unwrap();
                let step = if stroke == "tab" {
                    1
                } else {
                    targets.len() - 1
                };
                self.project_assignments
                    .as_mut()
                    .unwrap()
                    .focus_target(targets[(current + step) % targets.len()].clone());
            }
            "up" | "down" | "enter" | "space" if dialog.target == Target::Models => {
                self.keyboard_navigation = true;
                let picker = dialog.picker.as_ref().unwrap();
                let models = self.project_role_models(dialog, picker).unwrap_or_default();
                let cursor = picker.cursor.min(models.len());
                match stroke {
                    "up" | "down" => {
                        let picker = self
                            .project_assignments
                            .as_mut()
                            .unwrap()
                            .picker
                            .as_mut()
                            .unwrap();
                        picker.cursor = if stroke == "up" {
                            cursor.saturating_sub(1)
                        } else {
                            (cursor + 1).min(models.len())
                        };
                        picker
                            .scroll
                            .scroll_to_item(picker.cursor, ScrollStrategy::Center);
                    }
                    _ => self.select_project_role_model(
                        cursor,
                        cursor.checked_sub(1).and_then(|index| models.get(index)),
                    ),
                }
            }
            "enter" | "space" if dialog.field().is_none() => {
                let target = dialog.target.clone();
                self.activate_project_assignment(target);
            }
            _ => return false,
        }
        true
    }

    fn project_assignment_button(
        &self,
        id: impl Into<SharedString>,
        label: impl Into<SharedString>,
        target: Target,
        variant: ui::ButtonVariant,
        active: bool,
        cx: &mut Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let id = id.into();
        let theme = Theme::current();
        let focused = self.keyboard_navigation
            && self
                .project_assignments
                .as_ref()
                .is_some_and(|dialog| dialog.target == target);
        ui::compact_button(id.clone(), label, variant, active, true, theme)
            .when(focused, |button| button.border_color(rgb(theme.ring)))
            .debug_selector(move || id.to_string())
            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                root.activate_project_assignment(target.clone());
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }))
    }

    fn render_project_role_picker(
        &self,
        dialog: &Dialog,
        picker: &RolePicker,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let role = &dialog.roles[picker.index];
        let model = dialog.selected_model(&self.models, role);
        let entry = self.models.get(role.provider.as_str(), &dialog.location);
        let models = self.project_role_models(dialog, picker);
        let status = match entry.map(|entry| entry.state) {
            Some(ModelState::Loading) => Some("読み込み中…"),
            Some(ModelState::Ready) if models.is_none() => Some("読み込み中…"),
            Some(ModelState::Ready) => None,
            None if self.models.refreshing => Some("読み込み中…"),
            _ => Some("モデル一覧を取得できません"),
        };
        let models = models.unwrap_or_default();
        let theme = Theme::current();
        let query = InputField::ProjectRoleModelQuery;
        let model_count = models.len() + 1;
        let cursor = picker.cursor.min(models.len());
        let list_focused = self.keyboard_navigation && dialog.target == Target::Models;
        let selected_id = role.model.clone();
        let default_model = self.label("既定のモデル");
        let providers = div().flex().flex_wrap().gap(theme::SP_1).children(
            self.project_role_providers(dialog, role)
                .into_iter()
                .map(|provider| {
                    self.project_assignment_button(
                        format!("project-role-provider-{provider}"),
                        crate::live::provider_label(&provider).to_owned(),
                        Target::Provider(provider.clone()),
                        ui::ButtonVariant::Secondary,
                        role.provider.0 == provider,
                        cx,
                    )
                }),
        );
        let list = uniform_list(
            ("project-role-models", picker.index),
            model_count,
            cx.processor(move |_, range: std::ops::Range<usize>, _, cx| {
                range
                    .map(|index| {
                        let model = index.checked_sub(1).map(|index| &models[index]);
                        let label = model.map_or(default_model, Model::display_name).to_owned();
                        let selected = model.map_or(selected_id.is_none(), |model| {
                            selected_id
                                .as_deref()
                                .is_some_and(|id| model.matches_id(id))
                        });
                        let debug_id = model.map_or("default", |model| &model.id).to_owned();
                        let model = model.cloned();
                        ui::menu_row(
                            ("project-role-model", index),
                            None,
                            label,
                            selected,
                            true,
                            theme,
                        )
                        .when(list_focused && index == cursor, |row| {
                            row.border_color(rgb(theme.ring))
                        })
                        .debug_selector(move || format!("project-role-model-{debug_id}"))
                        .on_click(cx.listener(
                            move |root, _: &ClickEvent, window, cx| {
                                root.select_project_role_model(index, model.as_ref());
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            },
                        ))
                    })
                    .collect()
            }),
        )
        .h(gpui::rems(theme::CONTROL_H.0 * 5.))
        .track_scroll(picker.scroll.clone());
        div()
            .id(("project-role-picker", picker.index))
            .debug_selector(|| "project-role-picker".into())
            .flex()
            .flex_col()
            .flex_shrink_0()
            .gap(theme::SP_1)
            .pl(theme::SP_3)
            .child(providers)
            .child(
                ui::input_shell(
                    "project-role-model-query",
                    dialog.field() == Some(query),
                    true,
                    theme,
                )
                .debug_selector(|| "project-role-model-query".into())
                .px(theme::SP_2)
                .py(theme::SP_1)
                .child(input_field(
                    &self.text_input,
                    query,
                    &picker.query,
                    self.label("モデルを検索"),
                    cx,
                )),
            )
            .child(list)
            .when_some(status, |panel, status| {
                panel.child(ui::empty_message(Some(self.label(status).into()), theme))
            })
            .when_some(
                model.filter(|model| !model.efforts.is_empty()),
                |panel, model| {
                    panel.child(
                        div().flex().flex_wrap().gap(theme::SP_1).children(
                            std::iter::once((None, self.label("既定")))
                                .chain(model.efforts.iter().map(|effort| {
                                    (Some(effort.clone()), model.effort_label(effort))
                                }))
                                .enumerate()
                                .map(|(index, (effort, label))| {
                                    self.project_assignment_button(
                                        format!("project-role-effort-{index}"),
                                        label.to_owned(),
                                        Target::Effort(effort.clone()),
                                        ui::ButtonVariant::Secondary,
                                        role.effort == effort,
                                        cx,
                                    )
                                }),
                        ),
                    )
                },
            )
            .into_any_element()
    }

    pub(super) fn render_project_assignments(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let dialog = self.project_assignments.as_ref()?;
        let theme = Theme::current();
        let viewport = window.viewport_size();
        let body = div()
            .id("project-assignments-body")
            .flex()
            .flex_col()
            .gap(theme::SP_2)
            .min_h_0()
            .overflow_y_scroll()
            .track_scroll(&dialog.scroll)
            .child(ui::section_heading(self.label("担当"), theme))
            .children(dialog.roles.iter().enumerate().flat_map(|(index, role)| {
                let name_id = format!("project-role-name-{index}");
                let field = InputField::ProjectRoleName(index);
                let model = dialog.selected_model(&self.models, role);
                let summary = [
                    crate::live::provider_label(role.provider.as_str()),
                    model
                        .map(Model::display_name)
                        .or(role.model.as_deref())
                        .unwrap_or_else(|| self.label("既定のモデル")),
                ]
                .into_iter()
                .chain(
                    role.effort
                        .as_deref()
                        .map(|effort| model.map_or(effort, |model| model.effort_label(effort))),
                )
                .collect::<Vec<_>>()
                .join(" · ");
                let picker = dialog
                    .picker
                    .as_ref()
                    .filter(|picker| picker.index == index);
                let row = div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_2)
                    .flex_shrink_0()
                    .child(
                        ui::input_shell(
                            ("project-role-name", index),
                            dialog.field() == Some(field),
                            true,
                            theme,
                        )
                        .debug_selector(move || name_id.clone())
                        .flex_1()
                        .min_w_0()
                        .px(theme::SP_2)
                        .py(theme::SP_1)
                        .child(input_field(
                            &self.text_input,
                            field,
                            &role.name,
                            self.label("名前"),
                            cx,
                        )),
                    )
                    .child(
                        self.project_assignment_button(
                            format!("project-role-picker-{index}"),
                            summary,
                            Target::Picker(index),
                            ui::ButtonVariant::Secondary,
                            picker.is_some(),
                            cx,
                        )
                        .flex_1()
                        .min_w_0(),
                    )
                    .child(self.project_assignment_button(
                        format!("project-role-remove-{index}"),
                        self.label("外す"),
                        Target::Remove(index),
                        ui::ButtonVariant::Secondary,
                        false,
                        cx,
                    ));
                std::iter::once(row.into_any_element())
                    .chain(picker.map(|picker| self.render_project_role_picker(dialog, picker, cx)))
            }))
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .child(self.project_assignment_button(
                        "project-role-add",
                        self.label("担当を追加"),
                        Target::Add,
                        ui::ButtonVariant::Secondary,
                        false,
                        cx,
                    )),
            )
            .when(!dialog.rows.is_empty(), |body| {
                body.child(ui::section_heading(self.label("使うアカウント"), theme))
                    .children(dialog.rows.iter().enumerate().map(|(index, account)| {
                        let allowed = dialog.accounts.get(account.provider);
                        let on = allowed.is_some_and(|names| names.contains(&account.name));
                        let last = dialog
                            .rows
                            .get(index + 1)
                            .is_none_or(|next| next.provider != account.provider);
                        let usage = self
                            .usage_page
                            .thread_limit(
                                None,
                                &self.live,
                                &dialog.location,
                                account.provider,
                                (!account.name.is_empty()).then_some(account.name.as_str()),
                            )
                            .and_then(|limit| {
                                limit
                                    .snapshot
                                    .windows
                                    .iter()
                                    .map(|window| limit_display(window, self.sidebar.now_ms))
                                    .max_by(|a, b| a.used_percent.total_cmp(&b.used_percent))
                            })
                            .map_or_else(
                                || self.label("使用量はまだ届いていません").to_owned(),
                                |display| display.percent,
                            );
                        let target = Target::Account(index);
                        let focused = self.keyboard_navigation && dialog.target == target;
                        let id = format!("project-account-{}-{index}", account.provider);
                        div()
                            .flex()
                            .flex_col()
                            .gap(theme::SP_1)
                            .flex_shrink_0()
                            .when(account.name.is_empty(), |row| {
                                row.child(ui::section_heading(
                                    crate::live::provider_label(account.provider),
                                    theme,
                                ))
                            })
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(theme::SP_2)
                                    .child(div().flex_1().min_w_0().child(account.label.clone()))
                                    .child(
                                        div()
                                            .text_size(theme::TEXT_XS)
                                            .text_color(rgb(theme.fg[1]))
                                            .child(usage),
                                    )
                                    .child(
                                        ui::toggle_switch(id, &account.label, on, theme)
                                            .when(focused, |toggle| {
                                                toggle.border_color(rgb(theme.ring))
                                            })
                                            .on_click(cx.listener(
                                                move |root, _: &ClickEvent, window, cx| {
                                                    root.activate_project_assignment(
                                                        target.clone(),
                                                    );
                                                    root.ensure_focus(cx).focus(window);
                                                    cx.notify();
                                                },
                                            )),
                                    ),
                            )
                            .when(last && allowed.is_none_or(Vec::is_empty), |row| {
                                row.child(
                                    div()
                                        .text_size(theme::TEXT_XS)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(self.label("調整役と同じアカウントを使います")),
                                )
                            })
                    }))
            })
            .when(dialog.load_error, |body| {
                body.child(
                    ui::error_banner_shell(theme)
                        .child(self.label("アカウントを読み込めませんでした")),
                )
            });
        Some(
            div()
                .id("project-assignments")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .justify_center()
                .items_center()
                .child(
                    ui::scrim("project-assignments-scrim", theme)
                        .absolute()
                        .inset_0(),
                )
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.close_project_assignments();
                    cx.notify();
                }))
                .child(ui::surface_motion(
                    "project-assignments-motion",
                    ui::modal_surface(theme)
                        .id("project-assignments-panel")
                        .debug_selector(|| "project-assignments-panel".into())
                        .occlude()
                        .flex()
                        .flex_col()
                        .gap(theme::SP_3)
                        .w(theme::DIALOG_W)
                        .max_w(viewport.width * 0.94)
                        .max_h(viewport.height * 0.92)
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(self.label("担当とアカウント")),
                        )
                        .child(body)
                        .when_some(dialog.error.as_ref(), |panel, error| {
                            panel.child(ui::error_banner_shell(theme).child(error.clone()))
                        })
                        .child(
                            div()
                                .flex()
                                .flex_shrink_0()
                                .justify_end()
                                .gap(theme::SP_2)
                                .child(self.project_assignment_button(
                                    "project-assignments-cancel",
                                    self.label("キャンセル"),
                                    Target::Cancel,
                                    ui::ButtonVariant::Secondary,
                                    false,
                                    cx,
                                ))
                                .child(self.project_assignment_button(
                                    "project-assignments-save",
                                    self.label("保存"),
                                    Target::Save,
                                    ui::ButtonVariant::Primary,
                                    false,
                                    cx,
                                )),
                        ),
                    theme::MOTION_BASE,
                    theme::MOTION_SHIFT,
                ))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn project_assignments_saves_name_and_accounts_and_discards_with_escape(
        cx: &mut gpui::TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let accounts = AccountHome::for_location(home, &Location::Native).unwrap();
        let profile = "project-work";
        accounts.create("codex", profile).unwrap();
        accounts.set_label("codex", Some(profile), "Work").unwrap();
        let project =
            agent_projects::create(home, "Release".into(), String::new(), String::new(), vec![])
                .unwrap();
        let id = project.id.clone();
        let role = ProjectRole {
            name: "Writer".into(),
            provider: ProviderId("codex".into()),
            model: Some("test-model".into()),
            effort: Some("high".into()),
        };
        let project =
            agent_projects::update(home, &id, |project| project.roles.push(role.clone())).unwrap();

        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.refresh.home = Some(home.to_owned());
            root.apply_agent_projects(projects::Projects::load(home));
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        view.update(cx, |root, cx| {
            root.edit_agent_project(None);
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("project-assignments-open").is_none());
        view.update(cx, |root, cx| {
            root.edit_agent_project(Some(id.clone()));
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("project-assignments-open").is_some());
        cx.simulate_keystrokes("tab tab tab enter");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("project-assignments-panel").is_some());
        assert!(cx.debug_bounds("project-account-codex-0").is_some());
        assert!(cx.debug_bounds("project-account-codex-1").is_some());
        assert!(cx.debug_bounds("project-account-claude-0").is_none());
        view.read_with(cx, |root, _| {
            assert_eq!(
                root.project_assignments.as_ref().unwrap().rows[1].label,
                "Work"
            );
        });

        cx.simulate_keystrokes("cmd-a backspace shift-tab enter");
        view.read_with(cx, |root, _| {
            let dialog = root.project_assignments.as_ref().unwrap();
            assert_eq!(
                dialog.error.as_deref(),
                Some(root.label("担当の名前を入力してください"))
            );
            assert_eq!(dialog.field(), Some(InputField::ProjectRoleName(0)));
        });
        assert_eq!(agent_projects::load(home, &id).unwrap().unwrap(), project);
        cx.simulate_input("Editor");
        cx.simulate_keystrokes("tab tab tab tab tab space tab tab enter");
        let saved = agent_projects::load(home, &id).unwrap().unwrap();
        assert_eq!(
            saved.roles,
            [ProjectRole {
                name: "Editor".into(),
                ..role
            }]
        );
        assert_eq!(
            saved.accounts,
            BTreeMap::from([("codex".into(), vec![profile.into()])])
        );
        assert_eq!(saved.revision, project.revision + 1);
        view.read_with(cx, |root, _| {
            assert!(root.project_editor.is_some());
            assert!(root.project_assignments.is_none());
        });

        cx.simulate_keystrokes("space tab tab tab tab space tab space escape");
        assert_eq!(agent_projects::load(home, &id).unwrap().unwrap(), saved);
        view.read_with(cx, |root, _| {
            assert!(root.project_editor.is_some());
            assert!(root.project_assignments.is_none());
        });
    }

    #[gpui::test]
    fn project_assignments_adds_role_and_saves_catalog_choices(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let project =
            agent_projects::create(home, "Release".into(), String::new(), String::new(), vec![])
                .unwrap();
        let id = project.id;
        model_prefs::hide(home, "hidden-model").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.refresh.home = Some(home.to_owned());
            root.apply_agent_projects(projects::Projects::load(home));
            let model = |id: &str, name: &str| Model {
                id: id.into(),
                name: name.into(),
                ..Default::default()
            };
            root.models.entries = [
                ("claude", vec![model("claude-model", "Claude Model")]),
                (
                    "codex",
                    vec![
                        model("unrelated-id", "General Model"),
                        model("hidden-model", "Launch Hidden"),
                        Model {
                            efforts: vec!["low".into(), "high".into()],
                            ..model("release-id", "Launch Model")
                        },
                    ],
                ),
            ]
            .into_iter()
            .map(|(provider, models)| model_catalog::ModelList {
                provider: provider.into(),
                location: Location::Native,
                state: ModelState::Ready,
                failure: None,
                fetched_at_ms: Some(1),
                models,
            })
            .collect();
            root.open_project_assignments(id.clone());
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.simulate_keystrokes("space");
        view.read_with(cx, |root, _| {
            let dialog = root.project_assignments.as_ref().unwrap();
            assert_eq!(dialog.field(), Some(InputField::ProjectRoleName(0)));
            assert_eq!(dialog.picker.as_ref().unwrap().index, 0);
            assert_eq!(
                dialog.roles[0],
                ProjectRole {
                    name: String::new(),
                    provider: ProviderId("claude".into()),
                    model: None,
                    effort: None,
                }
            );
        });
        cx.simulate_input("Editor");
        cx.simulate_keystrokes("tab space");
        view.read_with(cx, |root, _| {
            assert!(root.project_assignments.as_ref().unwrap().picker.is_none());
        });
        cx.simulate_keystrokes("space tab tab tab enter tab");
        cx.simulate_input("launch");
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("project-role-model-default").is_some());
        assert!(cx.debug_bounds("project-role-model-release-id").is_some());
        view.read_with(cx, |root, _| {
            let dialog = root.project_assignments.as_ref().unwrap();
            let picker = dialog.picker.as_ref().unwrap();
            assert_eq!(picker.query, "launch");
            let models = root.project_role_models(dialog, picker).unwrap();
            assert_eq!(
                models
                    .iter()
                    .map(|model| model.id.as_str())
                    .collect::<Vec<_>>(),
                ["release-id"]
            );
        });
        cx.simulate_keystrokes("tab down enter tab tab tab space");
        assert!(
            agent_projects::load(home, &id)
                .unwrap()
                .unwrap()
                .roles
                .is_empty()
        );
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |root, _| {
            let dialog = root.project_assignments.as_ref().unwrap();
            assert!(dialog.picker.is_none());
            assert_eq!(dialog.target, Target::Picker(0));
        });
        cx.simulate_keystrokes("shift-tab shift-tab enter");
        let saved = agent_projects::load(home, &id).unwrap().unwrap();
        assert_eq!(
            saved.roles,
            [ProjectRole {
                name: "Editor".into(),
                provider: ProviderId("codex".into()),
                model: Some("release-id".into()),
                effort: Some("high".into()),
            }]
        );

        view.update(cx, |root, cx| {
            root.open_project_assignments(id.clone());
            cx.notify();
        });
        cx.simulate_keystrokes("tab enter tab tab enter");
        view.read_with(cx, |root, _| {
            let dialog = root.project_assignments.as_ref().unwrap();
            assert_eq!(
                dialog.roles[0],
                ProjectRole {
                    provider: ProviderId("claude".into()),
                    model: None,
                    effort: None,
                    ..saved.roles[0].clone()
                }
            );
        });
        cx.simulate_keystrokes("escape escape");
        assert_eq!(agent_projects::load(home, &id).unwrap().unwrap(), saved);
    }
}
