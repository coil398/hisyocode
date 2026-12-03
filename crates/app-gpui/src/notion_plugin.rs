use std::path::Path;

use gpui::prelude::*;
use gpui::{div, px, AnyElement, ClickEvent, Context, SharedString};
use hisyocode_core::notion::{
    self, Error, PageBatch, RecentPage, Task, TaskDatabase, TaskProperty,
};
use hisyocode_core::{dlog, oauth, sys};

use super::super::{disclosure_icon, input_field, InputField, RootView, Theme};
use super::super::sidebar_reorder::{reorder_handle, SidebarItem};
use super::NativePlugin;
use crate::settings::{control_button, hint, setting_row};
use crate::theme::{single_line, CONTROL_H, CONTROL_SM_H, TEXT_XS};
use crate::ui::{
    button_shell, icon_button, input_shell, provider_logo, ButtonVariant, Icon, ProviderAsset,
};

const ID: &str = "notion";
const PAGE_LIMIT: usize = 8;
const LOGO: ProviderAsset = ProviderAsset {
    id: ID,
    path: "providers/notion.svg",
    bytes: include_bytes!("../assets/providers/notion.svg"),
    color: false,
};
const INTEGRATIONS_URL: &str = "https://www.notion.so/profile/integrations";

pub(super) struct NotionPlugin;

#[derive(Default)]
struct NotionState {
    connected: bool,
    connecting: bool,
    saving: bool,
    client_id: String,
    client_secret: String,
    token: String,
    pages: Vec<RecentPage>,
    next_cursor: Option<String>,
    section: Section,
    fetch_error: Option<&'static str>,
    reconnect: bool,
    fetch_revision: u64,
    pending_fetch: Option<u64>,
    #[cfg(test)]
    opened_url: Option<String>,
}

#[derive(Default)]
enum Section {
    #[default]
    Pages,
    Databases(Vec<TaskDatabase>),
    Properties(TaskDatabase, Vec<TaskProperty>),
    Tasks(TaskDatabase, TaskProperty, Vec<Task>),
}

impl NotionState {
    fn finish_job<T>(
        &mut self,
        revision: u64,
        failure: &'static str,
        result: Result<T, Error>,
        apply: impl FnOnce(&mut Self, T),
    ) {
        if self.pending_fetch != Some(revision) {
            return;
        }
        self.pending_fetch = None;
        match result {
            Ok(value) => apply(self, value),
            Err(Error::Reconnect) => {
                self.reconnect = true;
                self.pages.clear();
                self.next_cursor = None;
                self.section = Section::Pages;
            }
            Err(_) => self.fetch_error = Some(failure),
        }
    }

    fn apply_pages(&mut self, batch: PageBatch, append: bool) {
        if !append {
            self.pages.clear();
        }
        for page in batch.pages {
            if !self.pages.iter().any(|existing| existing.id == page.id) {
                self.pages.push(page);
            }
        }
        self.next_cursor = batch.next_cursor;
    }

    fn fetch_status(&self) -> Option<&'static str> {
        if self.pending_fetch.is_some() {
            return Some("読み込み中…");
        }
        self.fetch_error.or(match &self.section {
            Section::Pages if self.pages.is_empty() => Some("ページがない"),
            Section::Databases(databases) if databases.is_empty() => Some("データベースがない"),
            Section::Properties(_, properties) if properties.is_empty() => Some("状態の項目がない"),
            Section::Tasks(_, _, tasks) if tasks.is_empty() => Some("未完了タスクはない"),
            _ => None,
        })
    }
}

impl NativePlugin for NotionPlugin {
    fn id(&self) -> &'static str {
        ID
    }

    fn logo(&self) -> Option<&'static ProviderAsset> {
        Some(&LOGO)
    }

    fn start(&self, root: &mut RootView, _home: &Path, _cx: &mut Context<RootView>) {
        let state = root.plugins.native_state.get_mut::<NotionState>();
        state.saving = true;
        let _ = root.serial_command(
            "notion.load",
            || Ok(!notion::token().is_empty()),
            |root, result| {
                let state = root.plugins.native_state.get_mut::<NotionState>();
                state.saving = false;
                state.connected = result?;
                refresh(root);
                Ok(())
            },
        );
    }

    fn enabled(&self, root: &RootView) -> bool {
        root.plugins
            .native_state
            .get::<NotionState>()
            .is_some_and(|state| state.connected)
    }

    fn toggle(&self, root: &mut RootView) -> Result<(), String> {
        let state = root.plugins.native_state.get_mut::<NotionState>();
        if state.saving || state.connecting || state.pending_fetch.is_some() {
            return Ok(());
        }
        if state.connected {
            state.saving = true;
            return root.serial_command(
                "notion.disconnect",
                notion::clear_token,
                |root, result| {
                    let state = root.plugins.native_state.get_mut::<NotionState>();
                    state.saving = false;
                    result?;
                    *state = NotionState {
                        fetch_revision: state.fetch_revision,
                        ..NotionState::default()
                    };
                    Ok(())
                },
            );
        } else {
            connect(root);
        }
        Ok(())
    }

    fn select(&self, root: &mut RootView) -> Result<(), String> {
        let state = root.plugins.config.state_mut(ID);
        state.collapsed = !state.collapsed;
        root.save_plugins_config()
    }

    fn render_sidebar(
        &self,
        root: &RootView,
        theme: Theme,
        cx: &mut Context<RootView>,
    ) -> AnyElement {
        let Some(state) = root.plugins.native_state.get::<NotionState>() else {
            return div().into_any_element();
        };
        let open = !root
            .plugins
            .config
            .state(ID)
            .is_some_and(|state| state.collapsed);
        div()
            .id("notion-group")
            .debug_selector(|| "notion-group".into())
            .flex()
            .flex_col()
            .w_full()
            .flex_shrink_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .min_w_0()
                    .px_1()
                    .child(
                        reorder_handle(button_shell(
                            "notion-group-name",
                            ButtonVariant::Ghost,
                            false,
                            true,
                            theme,
                        )
                        .flex_1()
                        .min_w_0()
                        .h(CONTROL_SM_H)
                        .justify_start()
                        .px_1()
                        .py_1()
                        .child(disclosure_icon(open, theme))
                        .children(provider_logo(ID, px(14.)))
                        .child("Notion")
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                root.last_error = NotionPlugin.select(root).err();
                                cx.notify();
                            },
                        )), SidebarItem::Plugin(ID.into()), "Notion", theme, cx),
                    )
                    .when(state.reconnect, |header| {
                        header.child(
                            sidebar_button(
                                "notion-reconnect",
                                "再接続".into(),
                                !state.connecting && !state.saving,
                                theme,
                            )
                            .debug_selector(|| "notion-reconnect".into())
                            .on_click(cx.listener(
                                |root, _: &ClickEvent, _, cx| {
                                    root.last_error = root.dispatch("plugins.openSettings").err();
                                    if root.last_error.is_none() {
                                        root.settings.menu = Some("notion-settings".into());
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                    })
                    .when(!state.reconnect, |header| {
                        header.child(
                            icon_button(
                                "notion-sidebar-refresh",
                                Icon::RefreshCw,
                                "Notion を更新",
                                ButtonVariant::Ghost,
                                false,
                                state.pending_fetch.is_none(),
                                theme,
                            )
                            .size(px(22.))
                            .on_click(cx.listener(
                                |root, _: &ClickEvent, _, cx| {
                                    refresh(root);
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            )
            .when(open && !state.reconnect, |group| {
                group.child(render_content(state, theme, cx))
            })
            .into_any_element()
    }

    fn render_settings(
        &self,
        root: &RootView,
        theme: Theme,
        cx: &mut Context<RootView>,
    ) -> AnyElement {
        let state = root.plugins.native_state.get::<NotionState>();
        let connected = self.enabled(root);
        let connecting = state.is_some_and(|state| state.connecting);
        let saving = state.is_some_and(|state| state.saving);
        let title = div()
            .flex()
            .items_center()
            .gap_1()
            .children(provider_logo(ID, px(14.)))
            .child("Notion");
        let mut card = div()
            .id("settings-row-notion")
            .debug_selector(|| "settings-row-notion".into())
            .flex()
            .flex_col();

        if saving {
            card = card.child(title);
        } else if connecting {
            card = card.child(setting_row(
                title,
                "接続中",
                control_button("notion-cancel", "中止", false, theme)
                    .on_click(|_, _, _| oauth::cancel_listen()),
                theme,
            ));
        } else if connected && !state.is_some_and(|state| state.reconnect) {
            card = card.child(setting_row(
                title,
                "連携中",
                div()
                    .flex()
                    .gap_2()
                    .child(
                        control_button("notion-refresh", "更新", false, theme).on_click(
                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                refresh(root);
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        control_button("notion-disconnect", "切断", false, theme).on_click(
                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = NotionPlugin.toggle(root).err();
                                cx.notify();
                            }),
                        ),
                    ),
                theme,
            ));
        } else {
            let setup_open = root.settings.menu.as_deref() == Some("notion-settings");
            let setup = crate::ui::compact_button(
                "notion-settings",
                "設定方法",
                crate::ui::ButtonVariant::Secondary,
                setup_open,
                true,
                theme,
            )
            .relative()
            .debug_selector(|| "notion-settings".into())
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                root.settings.menu = if root.settings.menu.as_deref() == Some("notion-settings") {
                    None
                } else {
                    Some("notion-settings".into())
                };
                cx.notify();
            }))
            .when(setup_open, |button| {
                button.child(crate::ui::trigger_popover(
                    gpui::Corner::TopRight,
                    crate::ui::popover_surface(theme)
                        .id("notion-setup")
                        .debug_selector(|| "notion-setup".into())
                        .w(crate::theme::DIALOG_W)
                        .p(crate::theme::SP_3)
                        .overflow_y_scroll()
                        .on_mouse_down_out(cx.listener(|root, _: &gpui::MouseDownEvent, _, cx| {
                            // The popup owns its input focus while it is open.
                            if !matches!(root.input_target(), Some(InputField::NativePlugin(ID, _)))
                            {
                                root.settings.menu = None;
                                cx.notify();
                            }
                        }))
                        .child(render_setup(root, theme, cx)),
                    None,
                ))
            });
            card = card.child(setting_row(
                title,
                "",
                div()
                    .flex()
                    .items_center()
                    .gap(crate::theme::SP_2)
                    .child(setup)
                    .child(
                        control_button("notion-connect", "接続", false, theme).on_click(
                            cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.settings.menu = None;
                                if root.plugins.native_state.get::<NotionState>().is_some_and(|state| state.reconnect) {
                                    connect(root);
                                } else {
                                    root.last_error = NotionPlugin.toggle(root).err();
                                }
                                cx.notify();
                            }),
                        ),
                    ),
                theme,
            ));
        }
        card.into_any_element()
    }

    fn secret_field(&self, key: &str) -> bool {
        matches!(key, "client_secret" | "token")
    }

    fn field_text<'a>(&self, root: &'a RootView, key: &str) -> &'a str {
        let Some(state) = root.plugins.native_state.get::<NotionState>() else {
            return "";
        };
        match key {
            "client_id" => &state.client_id,
            "client_secret" => &state.client_secret,
            "token" => &state.token,
            _ => "",
        }
    }

    fn set_field_text(&self, root: &mut RootView, key: &str, text: String) {
        let state = root.plugins.native_state.get_mut::<NotionState>();
        match key {
            "client_id" => state.client_id = text,
            "client_secret" => state.client_secret = text,
            "token" => state.token = text,
            _ => {}
        }
    }

    fn submit_field(&self, root: &mut RootView, key: &str) -> Result<(), String> {
        let state = root.plugins.native_state.get_mut::<NotionState>();
        if state.saving || state.connecting {
            return Ok(());
        }
        match key {
            "token" => {
                let token = state.token.clone();
                state.saving = true;
                root.serial_command(
                    "notion.token.save",
                    move || notion::set_token(&token),
                    |root, result| {
                        root.plugins.native_state.get_mut::<NotionState>().saving = false;
                        result?;
                        connected(root);
                        end_editing(root);
                        Ok(())
                    },
                )
            }
            "client_id" | "client_secret" => {
                let id = state.client_id.clone();
                let secret = state.client_secret.clone();
                state.saving = true;
                root.serial_command(
                    "notion.client.save",
                    move || notion::save_client(&id, &secret),
                    |root, result| {
                        let state = root.plugins.native_state.get_mut::<NotionState>();
                        state.saving = false;
                        result?;
                        state.client_secret.clear();
                        end_editing(root);
                        Ok(())
                    },
                )
            }
            _ => Ok(()),
        }
    }
}

fn end_editing(root: &mut RootView) {
    if matches!(
        root.plugins.settings_editing,
        Some((InputField::NativePlugin(ID, _), _))
    ) {
        root.plugins.settings_editing = None;
    }
}

fn connected(root: &mut RootView) {
    let state = root.plugins.native_state.get_mut::<NotionState>();
    state.connected = true;
    state.reconnect = false;
    state.section = Section::Pages;
    state.token.clear();
    state.client_secret.clear();
    root.mark_plugin_visible(ID);
    refresh(root);
}

fn connect(root: &mut RootView) {
    let state = root.plugins.native_state.get_mut::<NotionState>();
    if state.connecting || state.saving || state.pending_fetch.is_some() {
        return;
    }
    state.connecting = true;
    end_editing(root);
    oauth::reset_listen();
    root.local_jobs.push((
        "notion.login",
        Box::new(|| {
            let result = notion::login();
            let status = match result.as_ref().map_err(String::as_str) {
                Ok(_) => "connected",
                Err("やめました") => "canceled",
                Err("NEED_NOTION_OAUTH") => "needs_client",
                Err(_) => "failed",
            };
            dlog::kv("notion.login", &[("status", status)]);
            Ok(Box::new(move |root| {
                root.plugins
                    .native_state
                    .get_mut::<NotionState>()
                    .connecting = false;
                match result {
                    Ok(_) => {
                        connected(root);
                        Ok(())
                    }
                    Err(error) if error == "やめました" => Ok(()),
                    Err(error) if error == "NEED_NOTION_OAUTH" => {
                        root.settings.menu = Some("notion-settings".into());
                        Ok(())
                    }
                    Err(error) => Err(error),
                }
            }))
        }),
    ));
}

fn refresh(root: &mut RootView) {
    let state = root.plugins.native_state.get_mut::<NotionState>();
    match &state.section {
        Section::Pages => fetch_pages(root, None),
        Section::Databases(_) => fetch_databases(root),
        Section::Properties(database, _) => {
            let database = database.clone();
            select_database(root, database);
        }
        Section::Tasks(database, property, _) => {
            let (database, property) = (database.clone(), property.clone());
            fetch_tasks(root, database, property);
        }
    }
}

fn run_job<T: Send + 'static>(
    root: &mut RootView,
    name: &'static str,
    failure: &'static str,
    work: impl FnOnce() -> Result<T, Error> + Send + 'static,
    apply: impl FnOnce(&mut NotionState, T) + Send + 'static,
) {
    let state = root.plugins.native_state.get_mut::<NotionState>();
    if !state.connected || state.reconnect || state.saving || state.pending_fetch.is_some() {
        return;
    }
    state.fetch_revision += 1;
    let revision = state.fetch_revision;
    state.pending_fetch = Some(revision);
    state.fetch_error = None;
    root.local_jobs.push((
        name,
        Box::new(move || {
            let result = work();
            if let Err(error) = &result {
                dlog::err(name, &error.to_string());
            }
            Ok(Box::new(move |root| {
                root.plugins
                    .native_state
                    .get_mut::<NotionState>()
                    .finish_job(revision, failure, result, apply);
                Ok(())
            }))
        }),
    ));
}

fn fetch_pages(root: &mut RootView, cursor: Option<String>) {
    let append = cursor.is_some();
    run_job(
        root,
        "notion.recent_pages",
        "ページを取得できない",
        move || notion::recent_pages(PAGE_LIMIT, cursor.as_deref()),
        move |state, batch| state.apply_pages(batch, append),
    );
}

fn fetch_databases(root: &mut RootView) {
    run_job(
        root,
        "notion.task_databases",
        "データベースを取得できない",
        notion::task_databases,
        |state, databases| state.section = Section::Databases(databases),
    );
}

fn select_database(root: &mut RootView, database: TaskDatabase) {
    run_job(
        root,
        "notion.task_properties",
        "状態の項目を取得できない",
        move || {
            let mut properties = notion::task_properties(&database)?;
            if properties.len() == 1 {
                let property = properties.remove(0);
                let tasks = notion::open_tasks(&database, &property)?;
                Ok(Section::Tasks(database, property, tasks))
            } else {
                Ok(Section::Properties(database, properties))
            }
        },
        |state, section| state.section = section,
    );
}

fn fetch_tasks(root: &mut RootView, database: TaskDatabase, property: TaskProperty) {
    run_job(
        root,
        "notion.open_tasks",
        "タスクを取得できない",
        move || {
            let tasks = notion::open_tasks(&database, &property)?;
            Ok(Section::Tasks(database, property, tasks))
        },
        |state, section| state.section = section,
    );
}

fn complete_task(root: &mut RootView, task_id: String, property: TaskProperty) {
    run_job(
        root,
        "notion.complete_task",
        "タスクを完了にできない",
        move || {
            notion::complete_task(&task_id, &property)?;
            Ok(task_id)
        },
        |state, completed| {
            if let Section::Tasks(_, _, tasks) = &mut state.section {
                tasks.retain(|task| task.id != completed);
            }
        },
    );
}

fn sidebar_button(
    id: impl Into<gpui::ElementId>,
    label: String,
    enabled: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    button_shell(id, ButtonVariant::Ghost, false, enabled, theme)
        .min_w_0()
        .h(CONTROL_SM_H)
        .justify_start()
        .px_2()
        .text_size(TEXT_XS)
        .child(single_line(label))
}

fn render_content(state: &NotionState, theme: Theme, cx: &mut Context<RootView>) -> gpui::Div {
    let idle = state.pending_fetch.is_none() && !state.saving;
    let pages = matches!(state.section, Section::Pages);
    let content = div()
        .flex()
        .flex_col()
        .child(
            div()
                .flex()
                .gap_1()
                .child(
                    sidebar_button(
                        "notion-section",
                        if pages { "タスク" } else { "ページ" }.into(),
                        idle,
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            if pages {
                                fetch_databases(root);
                            } else {
                                let state = root.plugins.native_state.get_mut::<NotionState>();
                                if state.pending_fetch.is_none() {
                                    state.section = Section::Pages;
                                    state.fetch_error = None;
                                    if state.pages.is_empty() {
                                        fetch_pages(root, None);
                                    }
                                }
                            }
                            cx.notify();
                        },
                    )),
                )
                .when(
                    matches!(state.section, Section::Properties(..) | Section::Tasks(..)),
                    |row| {
                        row.child(
                            sidebar_button("notion-databases", "データベース".into(), idle, theme)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    fetch_databases(root);
                                    cx.notify();
                                })),
                        )
                    },
                ),
        )
        .when_some(state.fetch_status(), |group, status| {
            group.child(
                hint(status, theme)
                    .min_w_0()
                    .truncate()
                    .px_2()
                    .debug_selector(|| "notion-page-status".into()),
            )
        });
    match &state.section {
        Section::Pages => content
            .children(state.pages.iter().map(|page| render_page(page, theme, cx)))
            .when_some(state.next_cursor.clone(), |group, cursor| {
                group.child(
                    sidebar_button("notion-more-pages", "もっと見る".into(), idle, theme)
                        .debug_selector(|| "notion-more-pages".into())
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            fetch_pages(root, Some(cursor.clone()));
                            cx.notify();
                        })),
                )
            }),
        Section::Databases(databases) => content.children(databases.iter().map(|database| {
            let label = notion_title(&database.title);
            let database = database.clone();
            sidebar_button(
                SharedString::from(format!("notion-db-{}", database.id)),
                label,
                idle,
                theme,
            )
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                select_database(root, database.clone());
                cx.notify();
            }))
        })),
        Section::Properties(database, properties) => content
            .child(hint(notion_title(&database.title), theme).px_2().truncate())
            .children(properties.iter().enumerate().map(|(index, property)| {
                let (database, property) = (database.clone(), property.clone());
                sidebar_button(
                    SharedString::from(format!("notion-property-{index}")),
                    property.name.clone(),
                    idle,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    fetch_tasks(root, database.clone(), property.clone());
                    cx.notify();
                }))
            })),
        Section::Tasks(database, property, tasks) => content
            .child(hint(notion_title(&database.title), theme).px_2().truncate())
            .children(tasks.iter().map(|task| {
                let (id, property) = (task.id.clone(), property.clone());
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .pl_2()
                    .gap_1()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(TEXT_XS)
                            .child(single_line(notion_title(&task.title))),
                    )
                    .child(
                        sidebar_button(
                            SharedString::from(format!("notion-complete-{id}")),
                            "完了".into(),
                            idle,
                            theme,
                        )
                        .flex_shrink_0()
                        .on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                complete_task(root, id.clone(), property.clone());
                                cx.notify();
                            },
                        )),
                    )
            })),
    }
}

fn notion_title(title: &str) -> String {
    if title.is_empty() {
        "無題".into()
    } else {
        title.into()
    }
}

fn render_setup(root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .child(
            div()
                .id("notion-integrations")
                .cursor_pointer()
                .child(
                    hint(
                        "1. Notion の「インテグレーション」で公開インテグレーションを作る",
                        theme,
                    )
                    .underline(),
                )
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.last_error = sys::open_url(INTEGRATIONS_URL).err();
                    cx.notify();
                })),
        )
        .child(hint(
            format!("リダイレクト URI に {} を入れる", oauth::NOTION_REDIRECT),
            theme,
        ))
        .child(setting_row(
            "2. クライアント ID とシークレットを入力して「保存」",
            "",
            div()
                .flex()
                .w_full()
                .items_center()
                .gap_2()
                .child(credential_input(
                    root,
                    "client_id",
                    "クライアント ID",
                    theme,
                    cx,
                ))
                .child(credential_input(
                    root,
                    "client_secret",
                    "シークレット",
                    theme,
                    cx,
                ))
                .child(
                    control_button("notion-save-client", "保存", false, theme).on_click(
                        cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error =
                                NotionPlugin.submit_field(root, "client_secret").err();
                            cx.notify();
                        }),
                    ),
                ),
            theme,
        ))
        .child(hint("3. 「接続」を押してブラウザで許可", theme))
        .child(crate::settings::hint("または内部インテグレーションで接続", theme).pt(crate::theme::SP_3))
        .child(setting_row(
            "内部インテグレーションのシークレットを入力して「保存」",
            "Notion のページの「接続」からインテグレーションを追加",
            div()
                .flex()
                .w_full()
                .items_center()
                .gap_2()
                .child(credential_input(root, "token", "ntn_…", theme, cx))
                .child(
                    control_button("notion-save-token", "保存", false, theme).on_click(
                        cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = NotionPlugin.submit_field(root, "token").err();
                            cx.notify();
                        }),
                    ),
                ),
            theme,
        ))
}

fn credential_input(
    root: &RootView,
    key: &'static str,
    hint_text: &'static str,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<gpui::Div> {
    let field = InputField::NativePlugin(ID, key);
    input_shell(key, root.input_target() == Some(field), true, theme)
        .flex()
        .flex_1()
        .min_w_0()
        .h(CONTROL_H)
        .items_center()
        .px_2()
        .child(div().flex_1().min_w_0().child(input_field(
            &root.text_input,
            field,
            NotionPlugin.field_text(root, key),
            hint_text,
            cx,
        )))
        .on_mouse_down(
            gpui::MouseButton::Left,
            cx.listener(move |root, _, window, cx| {
                root.focus_plugin_settings_input(field, None);
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }),
        )
}

fn render_page(
    page: &RecentPage,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<gpui::Div> {
    let id = format!("notion-page-{}", page.id);
    let url = page.url.clone();
    sidebar_button(
        SharedString::from(id.clone()),
        notion_title(&page.title),
        true,
        theme,
    )
    .debug_selector(move || id.clone())
    .w_full()
    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
        #[cfg(not(test))]
        {
            root.last_error = sys::open_url(&url).err();
        }
        #[cfg(test)]
        {
            root.plugins
                .native_state
                .get_mut::<NotionState>()
                .opened_url = Some(url.clone());
        }
        cx.notify();
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Page;
    use crate::ui_diagnostics::draw_for_bounds;

    fn setup(
        cx: &mut gpui::TestAppContext,
    ) -> (gpui::Entity<RootView>, &mut gpui::VisualTestContext) {
        let (root, cx) = cx.add_window_view(|_, _| RootView::with_sessions(Vec::new()));
        cx.simulate_resize(gpui::size(px(1100.), px(880.)));
        (root, cx)
    }

    #[gpui::test]
    fn renders_notion_card_and_finds_it_by_name(cx: &mut gpui::TestAppContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |root, cx| {
            root.dispatch("settings.open").unwrap();
            root.settings.select_page(Page::Plugins);
            cx.notify();
        });
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("settings-row-notion").is_some());
        assert!(cx.debug_bounds("notion-connect").is_some());
        assert!(cx.debug_bounds("notion-save-client").is_none());
        let setup = cx.debug_bounds("notion-settings").unwrap().center();
        cx.simulate_click(setup, gpui::Modifiers::default());
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("notion-save-client").is_some());
        assert!(cx.debug_bounds("notion-save-token").is_some());
        view.update(cx, |root, cx| {
            root.settings.set_query("Notion".into());
            cx.notify();
        });
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("settings-result-notion").is_some());
    }

    #[gpui::test]
    fn sidebar_shows_pages_only_when_connected_and_opens_the_selected_url(
        cx: &mut gpui::TestAppContext,
    ) {
        let (view, cx) = setup(cx);
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("notion-group").is_none());

        view.update(cx, |root, cx| {
            let state = root.plugins.native_state.get_mut::<NotionState>();
            state.connected = true;
            state.pages = [
                ("one", "企画案", "https://www.notion.so/one"),
                ("two", "", "https://www.notion.so/two"),
            ]
            .into_iter()
            .map(|(id, title, url)| RecentPage {
                id: id.into(),
                title: title.into(),
                url: url.into(),
                last_edited: String::new(),
            })
            .collect();
            cx.notify();
        });
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("notion-group").is_some());
        assert!(cx.debug_bounds("notion-page-one").is_some());
        let page = cx.debug_bounds("notion-page-two").unwrap();
        cx.simulate_click(page.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            let state = root.plugins.native_state.get::<NotionState>().unwrap();
            assert_eq!(
                state.opened_url.as_deref(),
                Some("https://www.notion.so/two")
            );
            assert!(!root.displaying_web_plugin());
        });

        view.update(cx, |root, cx| {
            let state = root.plugins.native_state.get_mut::<NotionState>();
            state.connected = false;
            state.opened_url = None;
            cx.notify();
        });
        cx.update(draw_for_bounds);
        cx.simulate_click(page.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert!(!root.has_visible_sidebar_plugins());
            assert!(root
                .plugins
                .native_state
                .get::<NotionState>()
                .unwrap()
                .opened_url
                .is_none());
        });
    }

    #[gpui::test]
    fn sidebar_handles_loading_failure_and_recovery(cx: &mut gpui::TestAppContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |root, cx| {
            let state = root.plugins.native_state.get_mut::<NotionState>();
            state.connected = true;
            state.pending_fetch = Some(2);
            state.finish_job(
                1,
                "ページを取得できない",
                Err("old request".into()),
                |_, ()| (),
            );
            assert_eq!(state.fetch_status(), Some("読み込み中…"));
            cx.notify();
        });
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("notion-page-status").is_some());

        view.update(cx, |root, cx| {
            let state = root.plugins.native_state.get_mut::<NotionState>();
            state.finish_job(
                2,
                "ページを取得できない",
                Err("fixture request failed".into()),
                |_, ()| (),
            );
            assert_eq!(state.fetch_status(), Some("ページを取得できない"));
            cx.notify();
        });
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("notion-page-status").is_some());

        view.update(cx, |root, cx| {
            let state = root.plugins.native_state.get_mut::<NotionState>();
            state.pending_fetch = Some(3);
            state.fetch_error = None;
            state.finish_job(
                3,
                "ページを取得できない",
                Ok(PageBatch {
                    pages: Vec::new(),
                    next_cursor: None,
                }),
                |state, batch| state.apply_pages(batch, false),
            );
            assert_eq!(state.fetch_status(), Some("ページがない"));
            state.pending_fetch = Some(4);
            state.finish_job(
                4,
                "ページを取得できない",
                Ok(PageBatch {
                    pages: vec![RecentPage {
                        id: "recovered".into(),
                        title: "議事録".into(),
                        url: "https://www.notion.so/recovered".into(),
                        last_edited: "2026-11-30T00:00:00Z".into(),
                    }],
                    next_cursor: Some("next".into()),
                }),
                |state, batch| state.apply_pages(batch, false),
            );
            assert_eq!(state.fetch_status(), None);
            cx.notify();
        });
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("notion-page-recovered").is_some());
        assert!(cx.debug_bounds("notion-more-pages").is_some());
    }

    #[gpui::test]
    fn revoked_connection_opens_notion_settings_from_sidebar(cx: &mut gpui::TestAppContext) {
        let (view, cx) = setup(cx);
        view.update(cx, |root, cx| {
            let state = root.plugins.native_state.get_mut::<NotionState>();
            state.connected = true;
            state.pending_fetch = Some(1);
            state.finish_job(1, "ページを取得できない", Err(Error::Reconnect), |_, ()| ());
            cx.notify();
        });
        cx.update(draw_for_bounds);
        let reconnect = cx.debug_bounds("notion-reconnect").unwrap();
        cx.simulate_click(reconnect.center(), gpui::Modifiers::default());
        cx.update(draw_for_bounds);
        assert!(cx.debug_bounds("notion-connect").is_some());
        assert!(cx.debug_bounds("notion-save-token").is_some());
    }
}
