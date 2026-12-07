use std::{
    cell::RefCell,
    path::{Path, PathBuf},
};

use gpui::{
    AnyElement, Context, Div, InteractiveElement, IntoElement, MouseButton, ParentElement,
    SharedString, Stateful, StatefulInteractiveElement, Styled, div, prelude::FluentBuilder,
};
use hisyocode_core::{
    config_edit::{Error, Snapshot, Target},
    hook_edit::{self, Document, Form, Kind, Source},
    session_hooks::{Filesystem, Provider},
    session_prompts::{self, Application, InstructionFolder, InstructionKind, Query},
};

use super::{Focus, InputField, RootView, input_field};
use crate::{
    theme::{self, Theme},
    ui::{self, ButtonVariant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Field {
    Name,
    Text,
    Event,
    Matcher,
    Action,
    Timeout,
}

impl Field {
    pub(super) fn multiline(self) -> bool {
        matches!(self, Self::Text | Self::Action)
    }
}

#[derive(Clone, Copy)]
enum Action {
    Close,
    Back,
    Instruction(usize, usize),
    NewInstruction(usize, InstructionKind),
    OpenRule,
    HookSource(usize),
    Hook(Option<usize>),
    HookKind(Kind),
    Save,
    Delete,
    ConfirmDelete,
}

#[derive(Clone, Copy)]
enum Control {
    Field(Field),
    Button(Action),
}

struct Folder {
    source: InstructionFolder,
    files: Vec<(Target, Application)>,
}

enum Catalog {
    Loading,
    Instructions {
        query: Query,
        filesystem: Filesystem,
        folders: Vec<Folder>,
    },
    Hooks {
        provider: Provider,
        sources: Vec<Source>,
    },
}

impl Catalog {
    fn instruction_files(query: &Query, filesystem: &Filesystem) -> Vec<Folder> {
        session_prompts::instruction_folders(query, filesystem)
            .into_iter()
            .map(|source| {
                let files = source
                    .files
                    .iter()
                    .map(|target| {
                        let condition = target
                            .open()
                            .ok()
                            .and_then(|snapshot| {
                                snapshot
                                    .text()
                                    .map(|text| source.application(target.path(), text))
                            })
                            .unwrap_or(Application::Unknown);
                        (target.clone(), condition)
                    })
                    .collect();
                Folder { source, files }
            })
            .collect()
    }
}

enum Screen {
    List,
    RuleName {
        folder: usize,
        kind: InstructionKind,
        name: String,
    },
    Instruction {
        target: Target,
        snapshot: Snapshot,
        text: String,
    },
    Hooks {
        source: usize,
        document: Document,
    },
    Hook {
        source: usize,
        document: Document,
        index: Option<usize>,
        form: Form,
        delete: bool,
    },
}

pub(super) struct Dialog {
    return_focus: Focus,
    hooks: bool,
    home: PathBuf,
    catalog: Catalog,
    screen: Screen,
    generation: u64,
    controls: RefCell<Vec<Control>>,
    focused: Option<usize>,
    field: Option<Field>,
    error: Option<&'static str>,
    status: Option<&'static str>,
    load: Option<(Query, Option<Provider>)>,
}

fn error_label(error: Error) -> &'static str {
    match error {
        Error::Boundary => "この場所のファイルは編集できません",
        Error::Changed => "ファイルが変更されています。開き直してください",
        Error::Busy => "ファイルを保存できませんでした。ほかで保存中です",
        Error::Read => "設定ファイルを開けませんでした",
        Error::Write => "設定ファイルを保存できませんでした",
        Error::Format => "設定の形式を確認してください",
        Error::Event => "この種類に対応するイベントを入力してください",
        Error::Action => "コマンドかプロンプトを入力してください",
        Error::Timeout => "タイムアウトの秒数を確認してください",
    }
}

pub(super) fn application_label(root: &RootView, condition: Application) -> String {
    match condition {
        Application::Always => root.label("常に適用").into(),
        Application::Manual => root.label("手動で適用").into(),
        Application::Paths(paths) => format!("{} · {}", root.label("パスで適用"), paths.join(", ")),
        Application::Description(description) => {
            format!("{} · {description}", root.label("説明で適用"))
        }
        Application::Unknown => root.label("適用条件を確認できません").into(),
    }
}

impl RootView {
    pub(super) fn open_provider_config(&mut self, hooks: bool) -> Result<(), String> {
        let query = self
            .provider_config_query()
            .ok_or_else(|| self.label("この AI の設定は編集できません").to_owned())?;
        let provider = if hooks {
            Some(self.provider_config_hook_provider().ok_or_else(|| {
                self.label("この AI のフックは画面から編集できません")
                    .to_owned()
            })?)
        } else {
            None
        };
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        self.provider_config_generation = self.provider_config_generation.wrapping_add(1);
        let generation = self.provider_config_generation;
        let return_focus = if let Some(dialog) = &self.provider_config {
            dialog.return_focus
        } else if self.palette.open {
            if self.settings.open {
                Focus::Settings
            } else {
                self.settings.return_focus
            }
        } else {
            self.focus
        };
        self.provider_config = Some(Dialog {
            return_focus,
            hooks,
            home: home.clone(),
            catalog: Catalog::Loading,
            screen: Screen::List,
            generation,
            controls: RefCell::default(),
            focused: None,
            field: None,
            error: None,
            status: None,
            load: Some((query, provider)),
        });
        self.palette.close();
        self.focus = Focus::Settings;
        self.settings.focus_nav = true;
        self.reset_provider_config_input();
        Ok(())
    }

    pub(super) fn load_provider_config(&mut self, cx: &mut Context<Self>) {
        let Some(dialog) = &mut self.provider_config else {
            return;
        };
        let Some((query, provider)) = dialog.load.take() else {
            return;
        };
        let generation = dialog.generation;
        let home = dialog.home.clone();
        let filesystems = self.provider_config_filesystems();
        cx.spawn(async move |view, cx| {
            let catalog = cx
                .background_executor()
                .spawn(async move {
                    let filesystem = filesystems
                        .resolve(home, &query.location)
                        .ok_or(Error::Read)?;
                    Ok(if let Some(provider) = provider {
                        let sources = hook_edit::sources(
                            provider,
                            &filesystem,
                            &query.location,
                            query.cwd.as_deref(),
                        );
                        Catalog::Hooks { provider, sources }
                    } else {
                        let folders = Catalog::instruction_files(&query, &filesystem);
                        Catalog::Instructions {
                            query,
                            filesystem,
                            folders,
                        }
                    })
                })
                .await;
            let _ = view.update(cx, |root, cx| {
                let Some(dialog) = root
                    .provider_config
                    .as_mut()
                    .filter(|dialog| dialog.generation == generation)
                else {
                    return;
                };
                match catalog {
                    Ok(catalog) => dialog.catalog = catalog,
                    Err(error) => dialog.error = Some(error_label(error)),
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn provider_config_field(&self) -> Option<Field> {
        self.provider_config.as_ref()?.field
    }

    pub(super) fn provider_config_scope(&self) -> Option<String> {
        self.provider_config
            .as_ref()
            .map(|dialog| dialog.generation.to_string())
    }

    pub(super) fn provider_config_text(&self, field: Field) -> &str {
        let Some(dialog) = &self.provider_config else {
            return "";
        };
        match (&dialog.screen, field) {
            (Screen::RuleName { name, .. }, Field::Name) => name,
            (Screen::Instruction { text, .. }, Field::Text) => text,
            (Screen::Hook { form, .. }, Field::Event) => &form.event,
            (Screen::Hook { form, .. }, Field::Matcher) => &form.matcher,
            (Screen::Hook { form, .. }, Field::Action) => &form.action,
            (Screen::Hook { form, .. }, Field::Timeout) => &form.timeout,
            _ => "",
        }
    }

    pub(super) fn set_provider_config_text(&mut self, field: Field, value: String) {
        let Some(dialog) = &mut self.provider_config else {
            return;
        };
        let text = match (&mut dialog.screen, field) {
            (Screen::RuleName { name, .. }, Field::Name) => name,
            (Screen::Instruction { text, .. }, Field::Text) => text,
            (Screen::Hook { form, .. }, Field::Event) => &mut form.event,
            (Screen::Hook { form, .. }, Field::Matcher) => &mut form.matcher,
            (Screen::Hook { form, .. }, Field::Action) => &mut form.action,
            (Screen::Hook { form, .. }, Field::Timeout) => &mut form.timeout,
            _ => return,
        };
        *text = value;
    }

    pub(super) fn focus_provider_config_field(&mut self, field: Field) {
        if let Some(dialog) = &mut self.provider_config {
            dialog.field = Some(field);
            dialog.focused = dialog
                .controls
                .borrow()
                .iter()
                .position(|control| matches!(control, Control::Field(f) if *f == field));
        }
    }

    fn provider_config_action(&mut self, action: Action, cx: &mut Context<Self>) {
        if matches!(action, Action::Close) {
            if let Some(dialog) = self.provider_config.take() {
                self.focus = dialog.return_focus;
            }
            self.reset_provider_config_input();
        } else if let Some(dialog) = &mut self.provider_config {
            dialog.error = None;
            dialog.status = None;
            match dialog.action(action) {
                Ok(Transition::Screen) => {
                    self.provider_config_generation =
                        self.provider_config_generation.wrapping_add(1);
                    dialog.generation = self.provider_config_generation;
                    dialog.focused = None;
                    self.reset_provider_config_input();
                }
                Ok(Transition::Saved) => {
                    self.provider_config_generation =
                        self.provider_config_generation.wrapping_add(1);
                    dialog.generation = self.provider_config_generation;
                    dialog.focused = None;
                    self.reset_provider_config_input();
                    self.refresh_provider_config_panels(cx);
                }
                Ok(Transition::Same) => {}
                Err(error) => dialog.error = Some(error_label(error)),
            }
        }
        cx.notify();
    }

    pub(super) fn provider_config_navigation(
        &mut self,
        stroke: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(dialog) = self.provider_config.as_mut() else {
            return false;
        };
        let action = match stroke {
            "escape" => Some(Action::Close),
            "tab" | "shift-tab" => {
                let controls = dialog.controls.borrow();
                let count = controls.len();
                if count > 0 {
                    let focused = dialog.focused.or_else(|| dialog.field.and_then(|active| {
                        controls.iter().position(|control| matches!(control, Control::Field(field) if *field == active))
                    }));
                    let next = match (focused, stroke) {
                        (Some(index), "tab") => (index + 1) % count,
                        (Some(index), _) => (index + count - 1) % count,
                        (None, "tab") => 0,
                        (None, _) => count - 1,
                    };
                    dialog.focused = Some(next);
                    dialog.field = match controls[next] {
                        Control::Field(field) => Some(field),
                        _ => None,
                    };
                }
                None
            }
            "enter" | "space" if dialog.field.is_none() => {
                if let Some(Control::Button(action)) = dialog
                    .focused
                    .and_then(|index| dialog.controls.borrow().get(index).copied())
                {
                    Some(action)
                } else {
                    None
                }
            }
            "ctrl-s" | "cmd-s"
                if matches!(
                    dialog.screen,
                    Screen::Instruction { .. } | Screen::Hook { delete: false, .. }
                ) =>
            {
                Some(Action::Save)
            }
            _ => return false,
        };
        if let Some(action) = action {
            self.provider_config_action(action, cx);
        }
        true
    }

    pub(super) fn render_provider_config(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let dialog = self.provider_config.as_ref()?;
        dialog.controls.borrow_mut().clear();
        let theme = Theme::current();
        let title = if dialog.hooks {
            "フックを編集"
        } else {
            "指示ファイルを編集"
        };
        let mut body = div()
            .id("provider-config-scroll")
            .min_h_0()
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(theme::SP_2);
        let mut footer = config_row();
        match &dialog.screen {
            Screen::List => {
                body = self.render_config_catalog(dialog, body, cx);
            }
            Screen::RuleName { folder, kind, .. } => {
                if let Catalog::Instructions { folders, .. } = &dialog.catalog {
                    body = body
                        .child(path_label(&folders[*folder].source.folder))
                        .child(kind.label());
                }
                body = body.child(self.config_field(dialog, Field::Name, "ルール名", "", cx));
                footer = footer.child(self.config_button(
                    dialog,
                    Action::OpenRule,
                    self.label("作成"),
                    ButtonVariant::Primary,
                    false,
                    cx,
                ));
            }
            Screen::Instruction { target, text, .. } => {
                let condition = if let Catalog::Instructions { folders, .. } = &dialog.catalog {
                    folders
                        .iter()
                        .rev()
                        .find(|folder| target.path().starts_with(&folder.source.folder))
                        .map(|folder| folder.source.application(target.path(), text))
                        .unwrap_or(Application::Unknown)
                } else {
                    Application::Unknown
                };
                body = body
                    .child(path_label(target.path()))
                    .child(application_label(self, condition))
                    .child(self.config_field(dialog, Field::Text, "指示文", "", cx));
                footer = footer.child(self.config_button(
                    dialog,
                    Action::Save,
                    self.label("保存"),
                    ButtonVariant::Primary,
                    false,
                    cx,
                ));
            }
            Screen::Hooks { source, document } => {
                if let Catalog::Hooks { sources, .. } = &dialog.catalog {
                    body = body.child(path_label(sources[*source].target.path()));
                }
                body = body.child(self.config_button(
                    dialog,
                    Action::Hook(None),
                    self.label("フックを追加"),
                    ButtonVariant::Primary,
                    false,
                    cx,
                ));
                for (index, entry) in document.entries.iter().enumerate() {
                    let form = &entry.form;
                    let details = [
                        form.event.as_str(),
                        &form.matcher,
                        form.action.lines().next().unwrap_or(""),
                    ]
                    .into_iter()
                    .filter(|text| !text.is_empty())
                    .collect::<Vec<_>>()
                    .join(" · ");
                    body = body.child(self.config_button(
                        dialog,
                        Action::Hook(Some(index)),
                        details,
                        ButtonVariant::Secondary,
                        false,
                        cx,
                    ));
                }
            }
            Screen::Hook {
                source,
                index,
                form,
                delete,
                ..
            } => {
                let Catalog::Hooks { sources, .. } = &dialog.catalog else {
                    return None;
                };
                let provider = sources[*source].provider;
                body = body.child(path_label(sources[*source].target.path()));
                if *delete {
                    body = body.child(self.label("このフックを削除しますか？"));
                    footer = footer.child(self.config_button(
                        dialog,
                        Action::ConfirmDelete,
                        self.label("削除"),
                        ButtonVariant::Danger,
                        false,
                        cx,
                    ));
                } else {
                    let mut row = config_row().child(self.config_button(
                        dialog,
                        Action::HookKind(Kind::Command),
                        self.label("コマンド型"),
                        ButtonVariant::Secondary,
                        form.kind == Kind::Command,
                        cx,
                    ));
                    if hook_edit::supports_prompt(provider) {
                        row = row.child(self.config_button(
                            dialog,
                            Action::HookKind(Kind::Prompt),
                            self.label("プロンプト型"),
                            ButtonVariant::Secondary,
                            form.kind == Kind::Prompt,
                            cx,
                        ));
                    }
                    body = body
                        .child(row)
                        .child(self.config_field(
                            dialog,
                            Field::Event,
                            "フックのイベント",
                            hook_edit::event_examples(provider, form.kind),
                            cx,
                        ))
                        .child(self.config_field(
                            dialog,
                            Field::Matcher,
                            "マッチャー",
                            self.label("任意"),
                            cx,
                        ))
                        .child(self.config_field(
                            dialog,
                            Field::Action,
                            if form.kind == Kind::Prompt {
                                "プロンプト"
                            } else {
                                "実行するコマンド"
                            },
                            "",
                            cx,
                        ))
                        .child(self.config_field(
                            dialog,
                            Field::Timeout,
                            "タイムアウト（秒）",
                            self.label("任意"),
                            cx,
                        ));
                    footer = footer.child(self.config_button(
                        dialog,
                        Action::Save,
                        self.label("保存"),
                        ButtonVariant::Primary,
                        false,
                        cx,
                    ));
                    if index.is_some() {
                        footer = footer.child(self.config_button(
                            dialog,
                            Action::Delete,
                            self.label("削除"),
                            ButtonVariant::Danger,
                            false,
                            cx,
                        ));
                    }
                }
            }
        }
        if !matches!(dialog.screen, Screen::List) {
            footer = footer.child(self.config_button(
                dialog,
                Action::Back,
                self.label("戻る"),
                ButtonVariant::Ghost,
                false,
                cx,
            ));
        }
        footer = footer.child(self.config_button(
            dialog,
            Action::Close,
            self.label("閉じる"),
            ButtonVariant::Ghost,
            false,
            cx,
        ));
        Some(
            div()
                .id("provider-config-dialog")
                .debug_selector(|| "provider-config-dialog".into())
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ui::scrim("provider-config-scrim", theme)
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation()),
                )
                .child(
                    ui::modal_surface(theme)
                        .id("provider-config-modal")
                        .occlude()
                        .w(theme::SHEET_W + theme::SHEET_W / 2.)
                        .max_w(gpui::relative(0.94))
                        .max_h(gpui::relative(0.9))
                        .child(ui::section_heading(self.label(title), theme))
                        .child(body)
                        .when_some(dialog.error, |modal, error| {
                            modal.child(ui::error_banner_shell(theme).child(self.label(error)))
                        })
                        .when_some(dialog.status, |modal, status| {
                            modal.child(self.label(status))
                        })
                        .child(footer),
                )
                .into_any_element(),
        )
    }

    fn render_config_catalog(
        &self,
        dialog: &Dialog,
        mut body: Stateful<Div>,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let theme = Theme::current();
        match &dialog.catalog {
            Catalog::Loading => {
                if dialog.error.is_none() {
                    body = body.child(self.label("読み込み中"));
                }
            }
            Catalog::Instructions { folders, .. } => {
                for (folder_index, folder) in folders.iter().enumerate() {
                    if folder.files.is_empty() && folder.source.create.is_empty() {
                        continue;
                    }
                    let scope = if folder.source.global {
                        "ユーザーの設定"
                    } else {
                        "対象フォルダ"
                    };
                    body = body
                        .child(ui::section_heading(self.label(scope), theme))
                        .child(path_label(&folder.source.folder));
                    for (index, (target, condition)) in folder.files.iter().enumerate() {
                        let path = target
                            .path()
                            .strip_prefix(&folder.source.folder)
                            .unwrap_or(target.path());
                        let name = path.display().to_string();
                        body = body
                            .child(self.config_button(
                                dialog,
                                Action::Instruction(folder_index, index),
                                name,
                                ButtonVariant::Secondary,
                                false,
                                cx,
                            ))
                            .child(application_label(self, condition.clone()));
                    }
                    if !folder.source.create.is_empty() {
                        body = body.child(config_row().children(folder.source.create.iter().map(
                            |&kind| {
                                self.config_button(
                                    dialog,
                                    Action::NewInstruction(folder_index, kind),
                                    format!("{} · {}", self.label("作成"), kind.label()),
                                    ButtonVariant::Ghost,
                                    false,
                                    cx,
                                )
                            },
                        )));
                    }
                }
            }
            Catalog::Hooks { provider, sources } => {
                let availability = if sources.is_empty() {
                    "この AI のフックは画面から編集できません"
                } else if hook_edit::supports_prompt(*provider) {
                    "コマンド型・プロンプト型"
                } else {
                    "コマンド型のみ"
                };
                body = body.child(self.label(availability));
                for (index, source) in sources.iter().enumerate() {
                    let scope = match source.scope {
                        hook_edit::Scope::User => "ユーザーの設定",
                        hook_edit::Scope::Project => "フォルダの設定",
                        hook_edit::Scope::Local => "この PC のフォルダ設定",
                    };
                    body = body
                        .child(self.config_button(
                            dialog,
                            Action::HookSource(index),
                            self.label(scope),
                            ButtonVariant::Secondary,
                            false,
                            cx,
                        ))
                        .child(path_label(source.target.path()));
                }
            }
        }
        body
    }

    fn config_button(
        &self,
        dialog: &Dialog,
        action: Action,
        label: impl Into<SharedString>,
        variant: ButtonVariant,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let mut controls = dialog.controls.borrow_mut();
        let index = controls.len();
        controls.push(Control::Button(action));
        ui::button_shell(
            ("provider-config-button", index),
            variant,
            selected,
            true,
            Theme::current(),
        )
        .when(dialog.focused == Some(index), |button| {
            button.border_color(gpui::rgb(Theme::current().ring))
        })
        .child(theme::single_line(label))
        .on_click(cx.listener(move |root, _, window, cx| {
            if let Some(dialog) = root.provider_config.as_mut() {
                dialog.focused = Some(index);
                dialog.field = None;
            }
            root.provider_config_action(action, cx);
            root.ensure_focus(cx).focus(window);
        }))
    }

    fn config_field(
        &self,
        dialog: &Dialog,
        field: Field,
        label: &'static str,
        hint: &str,
        cx: &mut Context<Self>,
    ) -> Div {
        dialog.controls.borrow_mut().push(Control::Field(field));
        div()
            .flex()
            .flex_col()
            .gap(theme::SP_1)
            .child(self.label(label))
            .child(
                ui::input_shell(
                    ("provider-config-field", field as usize),
                    dialog.field == Some(field),
                    false,
                    Theme::current(),
                )
                .child(input_field(
                    &self.text_input,
                    InputField::ProviderConfig(field),
                    self.provider_config_text(field),
                    hint,
                    cx,
                )),
            )
    }
}

fn path_label(path: &Path) -> Div {
    div()
        .font_family(theme::font_mono())
        .text_size(theme::TEXT_XS)
        .child(path.display().to_string())
}

fn config_row() -> Div {
    div().flex().flex_wrap().gap(theme::SP_2)
}

enum Transition {
    Screen,
    Saved,
    Same,
}

impl Dialog {
    fn instructions(&self) -> Result<&[Folder], Error> {
        match &self.catalog {
            Catalog::Instructions { folders, .. } => Ok(folders),
            _ => Err(Error::Format),
        }
    }

    fn sources(&self) -> Result<&[Source], Error> {
        match &self.catalog {
            Catalog::Hooks { sources, .. } => Ok(sources),
            _ => Err(Error::Format),
        }
    }

    fn instruction(target: Target, template: &str) -> Result<Screen, Error> {
        let snapshot = target.open()?;
        let text = snapshot.text().unwrap_or(template).replace("\r\n", "\n");
        Ok(Screen::Instruction {
            target,
            snapshot,
            text,
        })
    }

    fn action(&mut self, action: Action) -> Result<Transition, Error> {
        let mut transition = Transition::Screen;
        self.screen = match action {
            Action::Close => return Ok(Transition::Same),
            Action::Back => match &mut self.screen {
                Screen::Hook { delete, .. } if *delete => {
                    *delete = false;
                    self.field = Some(Field::Event);
                    return Ok(Transition::Same);
                }
                Screen::Hook { source, .. } => {
                    let source = *source;
                    Screen::Hooks {
                        source,
                        document: self.sources()?[source].open()?,
                    }
                }
                _ => Screen::List,
            },
            Action::Instruction(folder, index) => {
                Self::instruction(self.instructions()?[folder].files[index].0.clone(), "")?
            }
            Action::NewInstruction(folder, kind) if kind.rule() => Screen::RuleName {
                folder,
                kind,
                name: String::new(),
            },
            Action::NewInstruction(folder, kind) => Self::instruction(
                self.instructions()?[folder].source.target(kind, "")?,
                kind.template(),
            )?,
            Action::OpenRule => {
                let Screen::RuleName { folder, kind, name } = &self.screen else {
                    return Err(Error::Format);
                };
                let target = self.instructions()?[*folder]
                    .source
                    .target(*kind, name.trim())?;
                Self::instruction(target, kind.template())?
            }
            Action::HookSource(source) => Screen::Hooks {
                source,
                document: self.sources()?[source].open()?,
            },
            Action::Hook(index) => {
                let Screen::Hooks { source, document } = &self.screen else {
                    return Err(Error::Format);
                };
                let source = *source;
                let form = index
                    .map(|i| document.entries[i].form.clone())
                    .unwrap_or_else(|| Form {
                        event: String::new(),
                        matcher: String::new(),
                        kind: Kind::Command,
                        action: String::new(),
                        timeout: String::new(),
                    });
                let Screen::Hooks { document, .. } =
                    std::mem::replace(&mut self.screen, Screen::List)
                else {
                    unreachable!()
                };
                Screen::Hook {
                    source,
                    document,
                    index,
                    form,
                    delete: false,
                }
            }
            Action::HookKind(kind) => {
                if let Screen::Hook { form, .. } = &mut self.screen {
                    form.kind = kind;
                }
                return Ok(Transition::Same);
            }
            Action::Delete => {
                if let Screen::Hook { delete, .. } = &mut self.screen {
                    *delete = true;
                    self.field = None;
                    self.focused = None;
                }
                return Ok(Transition::Same);
            }
            Action::Save | Action::ConfirmDelete => {
                transition = Transition::Saved;
                let next = match &self.screen {
                    Screen::Instruction { snapshot, text, .. } => {
                        snapshot.save(&self.home, text)?;
                        if let Catalog::Instructions {
                            query,
                            filesystem,
                            folders,
                        } = &mut self.catalog
                        {
                            *folders = Catalog::instruction_files(query, filesystem);
                        }
                        Screen::List
                    }
                    Screen::Hook {
                        source,
                        document,
                        index,
                        form,
                        ..
                    } => {
                        let save = matches!(action, Action::Save);
                        document.save(&self.home, *index, save.then_some(form))?;
                        Screen::Hooks {
                            source: *source,
                            document: self.sources()?[*source].open()?,
                        }
                    }
                    _ => return Err(Error::Format),
                };
                self.status = Some(if matches!(action, Action::Save) {
                    "設定を保存しました"
                } else {
                    "フックを削除しました"
                });
                next
            }
        };
        self.field = match self.screen {
            Screen::Instruction { .. } => Some(Field::Text),
            Screen::RuleName { .. } => Some(Field::Name),
            Screen::Hook { .. } => Some(Field::Event),
            _ => None,
        };
        Ok(transition)
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::root::{PanelTab, ThreadKey, tests::session};
    use hisyocode_core::{
        i18n::ui_label,
        session::{AgentKind, TurnStatus},
        ui_prefs::UiLanguage,
    };

    fn root(home: &Path, project: &Path) -> RootView {
        let mut thread = session("provider-config", "Config", TurnStatus::Completed);
        thread.agent = AgentKind::Claude;
        thread.cwd = Some(project.to_path_buf());
        let mut root = RootView::with_sessions(vec![thread]);
        root.term_base = Some(home.to_path_buf());
        root.list.select(0);
        root.fill.prefs.language = UiLanguage::En;
        root
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        cx.run_until_parked();
        let bounds = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing {selector}"));
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        cx.run_until_parked();
    }

    #[gpui::test]
    fn instruction_files_save_with_keyboard_and_keep_separate_undo(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("repo");
        fs::create_dir_all(project.join(".claude")).unwrap();
        fs::create_dir(project.join(".git")).unwrap();
        fs::write(project.join("CLAUDE.md"), "first\nsecond").unwrap();
        fs::write(project.join(".claude/CLAUDE.md"), "first\nsecond").unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = root(home.path(), &project);
            root.show_panel_tab(PanelTab::Prompts);
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(900.)));
        click(cx, "instructions.edit");
        assert!(cx.debug_bounds("provider-config-dialog").is_some());
        view.update(cx, |root, cx| {
            let dialog = root.provider_config.as_ref().unwrap();
            let index = dialog
                .instructions()
                .unwrap()
                .iter()
                .position(|f| f.source.folder == project)
                .unwrap();
            root.provider_config_action(Action::Instruction(index, 0), cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-a a enter b up down");
        view.read_with(cx, |root, _| {
            assert_eq!(root.panel_tab(), Some(PanelTab::Prompts));
            assert_eq!(root.provider_config_text(Field::Text), "a\nb");
        });
        cx.simulate_keystrokes("ctrl-z ctrl-shift-z tab");
        view.read_with(cx, |root, _| assert_eq!(root.provider_config_field(), None));
        cx.simulate_keystrokes("shift-tab");
        view.read_with(cx, |root, _| {
            assert_eq!(root.provider_config_field(), Some(Field::Text))
        });
        cx.simulate_keystrokes("tab enter");
        assert_eq!(
            fs::read_to_string(project.join(".claude/CLAUDE.md")).unwrap(),
            "a\nb"
        );
        view.update(cx, |root, cx| {
            let dialog = root.provider_config.as_ref().unwrap();
            let index = dialog
                .instructions()
                .unwrap()
                .iter()
                .position(|f| f.source.folder == project)
                .unwrap();
            root.provider_config_action(Action::Instruction(index, 1), cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-z ctrl-shift-z up down");
        view.read_with(cx, |root, _| {
            assert_eq!(root.provider_config_text(Field::Text), "first\nsecond")
        });
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |root, _| assert!(root.provider_config.is_none()));
    }

    #[gpui::test]
    fn instruction_editor_owns_keys_until_it_returns_focus_to_the_split_conversation(
        cx: &mut gpui::TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("repo");
        fs::create_dir_all(project.join(".git")).unwrap();
        fs::write(project.join("CLAUDE.md"), "seed").unwrap();
        let mut companion = session("companion", "Companion", TurnStatus::Completed);
        companion.agent = AgentKind::Claude;
        companion.cwd = Some(project.clone());
        let key = ThreadKey::of(&companion);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = root(home.path(), &project);
            root.list.sessions.push(companion);
            root.request_conversation("conversation.split", Some(key.clone())).unwrap();
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1400.), gpui::px(900.)));
        cx.run_until_parked();
        assert!(cx.debug_bounds("conversation-companion").is_some());
        view.read_with(cx, |root, _| assert!(root.companion_owns_focus()));
        cx.simulate_input("companion draft");
        view.update(cx, |root, cx| {
            assert_eq!(root.conversation_draft(&key).draft, "companion draft");
            root.show_panel_tab(PanelTab::Prompts);
            cx.notify();
        });
        click(cx, "instructions.edit");
        view.update(cx, |root, cx| {
            assert_eq!(root.focus, Focus::Settings);
            assert!(!root.companion_owns_focus());
            let index = root.provider_config.as_ref().unwrap().instructions().unwrap()
                .iter().position(|folder| folder.source.folder == project).unwrap();
            root.provider_config_action(Action::Instruction(index, 0), cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-a a enter b tab");
        view.read_with(cx, |root, _| {
            assert_eq!(root.provider_config_text(Field::Text), "a\nb");
            assert_eq!(root.provider_config_field(), None);
            assert_eq!(root.conversation_draft(&key).draft, "companion draft");
            assert!(root.composer.draft.is_empty());
        });
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |root, _| {
            assert!(root.provider_config.is_none());
            assert!(root.companion_owns_focus());
        });
        cx.simulate_input(" restored");
        view.read_with(cx, |root, _| {
            assert_eq!(root.conversation_draft(&key).draft, "companion draft restored");
        });
        assert_eq!(fs::read_to_string(project.join("CLAUDE.md")).unwrap(), "seed");
    }

    #[gpui::test]
    fn hook_form_adds_prompt_edits_the_same_record_and_deletes(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let project = home.path().join("repo");
        fs::create_dir(&project).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = root(home.path(), &project);
            root.show_panel_tab(PanelTab::Hooks);
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(900.)));
        click(cx, "hooks.edit");
        view.update(cx, |root, cx| {
            root.provider_config_action(Action::HookSource(2), cx);
            root.provider_config_action(Action::Hook(None), cx);
            root.provider_config_action(Action::HookKind(Kind::Prompt), cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-s");
        view.read_with(cx, |root, _| {
            let error = root.provider_config.as_ref().unwrap().error.unwrap();
            assert_eq!(
                root.label(error),
                "Enter an event supported by this hook type"
            );
        });
        cx.simulate_input("Stop");
        cx.simulate_keystrokes("tab tab");
        cx.simulate_input("Review");
        cx.simulate_keystrokes("enter j up down ctrl-z ctrl-shift-z tab");
        view.read_with(cx, |root, _| {
            assert_eq!(root.provider_config_text(Field::Action), "Review\nj");
            assert_eq!(root.provider_config_field(), Some(Field::Timeout));
            assert_eq!(root.panel_tab(), Some(PanelTab::Hooks));
        });
        cx.simulate_input("20");
        cx.simulate_keystrokes("ctrl-s");
        let path = project.join(".claude/settings.local.json");
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["hooks"]["Stop"][0]["hooks"][0]["prompt"], "Review\nj");
        assert_eq!(saved["hooks"]["Stop"][0]["hooks"][0]["timeout"], 20);
        view.update(cx, |root, cx| {
            root.provider_config_action(Action::Hook(Some(0)), cx)
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("ctrl-z tab tab ctrl-z ctrl-shift-z");
        view.read_with(cx, |root, _| {
            assert_eq!(root.provider_config_text(Field::Action), "Review\nj")
        });
        cx.simulate_keystrokes("ctrl-a k ctrl-s");
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["hooks"]["Stop"][0]["hooks"][0]["prompt"], "k");
        view.update(cx, |root, cx| {
            root.provider_config_action(Action::Hook(Some(0)), cx);
            root.provider_config_action(Action::Delete, cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("tab enter");
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["hooks"]["Stop"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn provider_editor_labels_and_errors_have_english_translations() {
        let labels = [
            "指示とフック",
            "指示ファイルを編集",
            "フックを編集",
            "フックを追加",
            "常に適用",
            "手動で適用",
            "パスで適用",
            "説明で適用",
            "適用条件を確認できません",
            "ルール名",
            "指示文",
            "このフックを削除しますか？",
            "コマンド型",
            "プロンプト型",
            "フックのイベント",
            "マッチャー",
            "実行するコマンド",
            "タイムアウト（秒）",
            "ユーザーの設定",
            "対象フォルダ",
            "コマンド型・プロンプト型",
            "コマンド型のみ",
            "フォルダの設定",
            "この PC のフォルダ設定",
            "設定を保存しました",
            "フックを削除しました",
            "この AI の設定は編集できません",
            "この AI のフックは画面から編集できません",
        ];
        for label in labels.into_iter().chain(
            [
                Error::Boundary,
                Error::Changed,
                Error::Busy,
                Error::Read,
                Error::Write,
                Error::Format,
                Error::Event,
                Error::Action,
                Error::Timeout,
            ]
            .into_iter()
            .map(error_label),
        ) {
            assert_ne!(ui_label(UiLanguage::En, label), label);
        }
    }
}
