use std::{collections::BTreeSet, path::{Path, PathBuf}};

use gpui::{ClickEvent, Context, Div, Stateful, div};
use gpui::prelude::*;
use hisyocode_core::{
    agent::location::Location,
    i18n::ui_label,
    mcp_selection::managed::{self, AuthState, OAuthSettings, SecretEdits, Server, Summary, Transport},
};

use crate::{
    root::RootView,
    settings::{self, Page},
    theme::{SP_2, SP_3, Theme},
    ui::{self, ButtonVariant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Field {
    Name,
    Command,
    Args,
    Url,
    SecretKey,
    SecretValue,
    ClientId,
    Authorization,
    TokenEndpoint,
    Scope,
}

#[derive(Default)]
pub(super) struct Editor {
    id: Option<String>,
    project: bool,
    original_project: Option<PathBuf>,
    http: bool,
    claude: bool,
    codex: bool,
    name: String,
    command: String,
    args: String,
    url: String,
    original_url: Option<String>,
    oauth: OAuthSettings,
    secret_key: String,
    secret_value: String,
    saved_keys: BTreeSet<String>,
    secrets: SecretEdits,
}

impl Editor {
    pub(super) fn for_add() -> Self {
        Self { claude: true, codex: true, ..Default::default() }
    }

    fn new(summary: &Summary) -> Self {
        let server = &summary.server;
        let mut editor = Self {
            id: Some(summary.id.clone()),
            project: server.project.is_some(),
            original_project: server.project.clone(),
            claude: server.claude,
            codex: server.codex,
            name: server.name.clone(),
            saved_keys: summary.secret_keys.clone(),
            ..Default::default()
        };
        match &server.transport {
            Transport::Stdio { command, args } => {
                editor.command.clone_from(command);
                editor.args = serde_json::to_string(args).unwrap_or_default();
            }
            Transport::Http { url, oauth } => {
                editor.http = true;
                editor.url.clone_from(url);
                editor.original_url = Some(url.clone());
                editor.oauth.clone_from(oauth);
            }
        }
        editor
    }

    pub(super) fn text(&self, field: Field) -> &str {
        match field {
            Field::Name => &self.name,
            Field::Command => &self.command,
            Field::Args => &self.args,
            Field::Url => &self.url,
            Field::SecretKey => &self.secret_key,
            Field::SecretValue => &self.secret_value,
            Field::ClientId => &self.oauth.client_id,
            Field::Authorization => &self.oauth.authorization_endpoint,
            Field::TokenEndpoint => &self.oauth.token_endpoint,
            Field::Scope => &self.oauth.scope,
        }
    }

    pub(super) fn set_text(&mut self, field: Field, text: String) {
        match field {
            Field::Name => self.name = text,
            Field::Command => self.command = text,
            Field::Args => self.args = text,
            Field::Url => self.url = text,
            Field::SecretKey => self.secret_key = text,
            Field::SecretValue => self.secret_value = text,
            Field::ClientId => self.oauth.client_id = text,
            Field::Authorization => self.oauth.authorization_endpoint = text,
            Field::TokenEndpoint => self.oauth.token_endpoint = text,
            Field::Scope => self.oauth.scope = text,
        }
    }

    fn set_secret(&mut self) -> Result<(), &'static str> {
        let key = self.secret_key.trim();
        if key.is_empty() || self.secret_value.is_empty() {
            return Err("MCP の秘密情報の名前と値を入力してください");
        }
        self.secrets.remove.remove(key);
        self.secrets.set.insert(key.to_owned(), std::mem::take(&mut self.secret_value));
        self.secret_key.clear();
        Ok(())
    }

    fn request(&self, cwd: Option<&Path>) -> Result<(Server, SecretEdits), &'static str> {
        let transport = if self.http {
            Transport::Http { url: self.url.trim().to_owned(), oauth: self.oauth.clone() }
        } else {
            let args = if self.args.trim().is_empty() {
                Vec::new()
            } else {
                serde_json::from_str(&self.args).map_err(|_| managed::INVALID)?
            };
            Transport::Stdio { command: self.command.trim().to_owned(), args }
        };
        let project = if self.project {
            Some(
                self.original_project
                    .clone()
                    .or_else(|| cwd.map(Path::to_path_buf))
                    .ok_or(managed::PROJECT)?,
            )
        } else {
            None
        };
        let mut secrets = SecretEdits { remove: self.secrets.remove.clone(), set: self.secrets.set.clone() };
        if !self.secret_key.is_empty() || !self.secret_value.is_empty() {
            if self.secret_key.trim().is_empty() || self.secret_value.is_empty() {
                return Err("MCP の秘密情報の名前と値を入力してください");
            }
            secrets.set.insert(self.secret_key.trim().to_owned(), self.secret_value.clone());
        }
        Ok((Server {
            name: self.name.trim().to_owned(), project, claude: self.claude, codex: self.codex, transport,
        }, secrets))
    }
}

type Query = (Location, Option<PathBuf>);

fn run(
    root: &mut RootView,
    cx: &mut Context<RootView>,
    generation: Option<u64>,
    updates_prefs: bool,
    operation: impl FnOnce(&Path, &Query) -> Result<(), &'static str> + Send + 'static,
) {
    let state = &root.settings.agent_mcp;
    let Some(query) = state.query.clone() else { return };
    let home = state.home();
    cx.spawn(async move |view, cx| {
        let prefs_home = home.clone();
        let (query, saved, result) = cx.background_executor().spawn(async move {
            let saved = operation(&home, &query);
            let result = saved.and_then(|()| Ok((
                managed::list(&home, &query.0, query.1.as_deref())?,
                hisyocode_core::mcp_selection::discover(&home, &query.0, query.1.as_deref())
                    .map_err(|_| managed::LOAD_ERROR)?,
            )));
            (query, saved.is_ok(), result)
        }).await;
        let _ = view.update(cx, |root, cx| {
            if updates_prefs && saved {
                root.fill.prefs.mcp = hisyocode_core::ui_prefs::load(&prefs_home).mcp;
                cx.notify();
            }
            if saved {
                root.reload_session_mcp(cx);
            }
            if !root.settings.open || root.settings.page() != Page::Mcp
                || root.settings.agent_mcp.query.as_ref() != Some(&query)
            {
                return;
            }
            match result {
                Ok((servers, inventory)) => {
                    let state = &mut root.settings.agent_mcp;
                    state.managed = servers;
                    state.inventory = inventory;
                    state.close_editor(generation);
                    root.last_error = None;
                }
                Err(error) => root.last_error = Some(ui_label(root.fill.prefs.language, error).into()),
            }
            cx.notify();
        });
    }).detach();
}

fn button(
    id: impl Into<gpui::SharedString>, label: &'static str, theme: Theme, cx: &mut Context<RootView>,
    action: impl Fn(&mut RootView, &mut Context<RootView>) + 'static,
) -> Stateful<Div> {
    styled_button(id, label, ButtonVariant::Secondary, theme, cx, action)
}

fn styled_button(
    id: impl Into<gpui::SharedString>, label: &'static str, variant: ButtonVariant,
    theme: Theme, cx: &mut Context<RootView>,
    action: impl Fn(&mut RootView, &mut Context<RootView>) + 'static,
) -> Stateful<Div> {
    let id = id.into();
    ui::compact_button(id.clone(), label, variant, false, true, theme)
        .debug_selector(move || id.to_string()).tab_index(1).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
        action(root, cx);
        cx.notify();
    }))
}

fn save_button(
    label: &'static str, theme: Theme, cx: &mut Context<RootView>,
    action: impl Fn(&mut RootView, &mut Context<RootView>) + 'static,
) -> Stateful<Div> {
    styled_button("agent-mcp-save", label, ButtonVariant::Primary, theme, cx, action)
}

fn delete_button(
    id: String, label: &'static str, theme: Theme, cx: &mut Context<RootView>,
    action: impl Fn(&mut RootView, &mut Context<RootView>) + 'static,
) -> Stateful<Div> {
    styled_button(id, label, ButtonVariant::Danger, theme, cx, action)
}

pub(super) fn element(root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> Div {
    let state = &root.settings.agent_mcp;
    let lang = root.fill.prefs.language;
    let label = |ja| ui_label(lang, ja);
    let mut panel = div().flex().flex_col().gap(SP_2);
    if let Some(editor) = &state.editor {
        panel = panel.child(form(root, editor, theme, cx));
    } else {
        panel = panel.child(div().child(button("agent-mcp-add", label("MCP サーバーを追加"), theme, cx,
            |root, _| super::add(root))));
    }
    panel.children(state.managed.iter().map(|summary| {
        let scope = if summary.server.project.is_some() { "フォルダ" } else { "全体" };
        let auth = match summary.auth {
            AuthState::Unauthenticated => "ログインしていません",
            AuthState::Authenticated => "ログイン中",
            AuthState::Expired => "期限切れ",
        };
        let http = matches!(summary.server.transport, Transport::Http { .. });
        let description = if http { format!("{} · {}", label(scope), label(auth)) } else { label(scope).to_owned() };
        let id = &summary.id;
        let draft = summary.clone();
        let owned = id.clone();
        let remove_id = id.clone();
        let edit = button(format!("agent-mcp-edit-{id}"), label("編集"), theme, cx, move |root, _| {
            super::open_editor(root, Editor::new(&draft));
        });
        let delete = delete_button(format!("agent-mcp-delete-{id}"), label("削除"), theme, cx, move |root, cx| {
            let id = remove_id.clone();
            let state = &root.settings.agent_mcp;
            let generation = state.editor.as_ref().filter(|editor| editor.id.as_deref() == Some(&id))
                .and(state.editor_generation());
            run(root, cx, generation, false, move |home, _| managed::remove(home, &id));
        });
        let auth_buttons = div().flex().flex_wrap().gap(SP_2).when(http, |buttons| {
            let login_id = owned.clone();
            let logout_id = owned.clone();
            let refresh_id = owned.clone();
            buttons.child(button(format!("agent-mcp-login-{id}"), label("ログイン"), theme, cx, move |root, cx| {
                let id = login_id.clone();
                run(root, cx, None, false, move |home, _| {
                    managed::login(home, &id, |url| hisyocode_core::sys::open_url(url).is_ok(), lang).map(|_| ())
                });
            })).when(summary.auth != AuthState::Unauthenticated, |buttons| {
                buttons.child(button(format!("agent-mcp-refresh-{id}"), label("認証を更新"), theme, cx, move |root, cx| {
                    let id = refresh_id.clone();
                    run(root, cx, None, false, move |home, _| managed::refresh(home, &id).map(|_| ()));
                })).child(button(format!("agent-mcp-logout-{id}"), label("認証解除"), theme, cx, move |root, cx| {
                    let id = logout_id.clone();
                    run(root, cx, None, false, move |home, _| managed::logout(home, &id).map(|_| ()));
                }))
            })
        });
        div().flex().flex_col()
            .child(settings::setting_row(summary.server.name.clone(), &description,
                div().flex().flex_wrap().gap(SP_2).child(edit).child(delete), theme))
            .child(auth_buttons)
    }))
}

fn form(root: &RootView, editor: &Editor, theme: Theme, cx: &mut Context<RootView>) -> Div {
    let label = |ja| ui_label(root.fill.prefs.language, ja);
    let state = &root.settings.agent_mcp;
    let mut field = |field, title, hint| {
        let focused = state.focused == Some(field);
        let id = gpui::SharedString::from(format!("mcp-field-{field:?}"));
        settings::setting_row(label(title), "",
            ui::input_shell(id.clone(), focused, true, theme)
                .debug_selector(move || id.to_string())
                .w(gpui::relative(0.58))
                .child(crate::root::input_field(&root.text_input, crate::root::InputField::AgentMcp(field),
                    editor.text(field), hint, cx)), theme)
    };
    let fields = div().flex().flex_col()
        .child(field(Field::Name, "サーバー名", "my-server"))
        .when(editor.http, |form| form
            .child(field(Field::Url, "URL", "https://"))
            .child(field(Field::ClientId, "OAuth クライアント ID", label("自動検出")))
            .child(field(Field::Authorization, "認可エンドポイント", label("自動検出")))
            .child(field(Field::TokenEndpoint, "トークンエンドポイント", label("自動検出")))
            .child(field(Field::Scope, "OAuth スコープ", label("自動検出"))))
        .when(!editor.http, |form| form
            .child(field(Field::Command, "実行コマンド", ""))
            .child(field(Field::Args, "引数（JSON 配列）", "[]")))
        .child(field(Field::SecretKey, if editor.http { "ヘッダー名" } else { "環境変数名" }, ""))
        .child(field(Field::SecretValue, "秘密の値", label("未設定")));

    let option = |text, control: Stateful<Div>| div().flex().items_center().gap(SP_2).child(text).child(control);
    let group = div().flex().flex_wrap().gap(SP_3)
        .child(option(label("HTTP 接続"), settings::toggle_switch("agent-mcp-http", label("HTTP 接続"), editor.http, theme)
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                let state = &mut root.settings.agent_mcp;
                if let Some(editor) = &mut state.editor {
                    editor.http = !editor.http;
                    editor.secret_key.clear();
                    editor.secret_value.clear();
                    editor.secrets = SecretEdits::default();
                }
                state.focused = None;
                cx.notify();
            }))))
        .child(option(label("このフォルダのみ"), settings::toggle_switch("agent-mcp-project", label("このフォルダのみ"), editor.project, theme)
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                if let Some(editor) = &mut root.settings.agent_mcp.editor { editor.project = !editor.project; }
                cx.notify();
            }))))
        .child(option("Claude Code", settings::toggle_switch("agent-mcp-use-claude", "Claude Code", editor.claude, theme)
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                if let Some(editor) = &mut root.settings.agent_mcp.editor { editor.claude = !editor.claude; }
                cx.notify();
            }))))
        .child(option("Codex", settings::toggle_switch("agent-mcp-use-codex", "Codex", editor.codex, theme)
            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                if let Some(editor) = &mut root.settings.agent_mcp.editor { editor.codex = !editor.codex; }
                cx.notify();
            }))));
    let same_target = if editor.http {
        editor.original_url.as_deref() == Some(editor.url.trim())
    } else {
        editor.original_url.is_none()
    };
    let keys: BTreeSet<_> = editor.saved_keys.iter().filter(|_| same_target)
        .chain(editor.secrets.set.keys()).filter(|key| !editor.secrets.remove.contains(*key)).collect();
    let mut panel = div().flex().flex_col().gap(SP_2)
        .child(settings::section_label(label(if editor.id.is_some() { "MCP サーバーを編集" } else { "MCP サーバーを追加" }), theme))
        .child(group)
        .child(fields)
        .when(editor.http, |panel| panel
            .child(settings::hint(label("1. MCP の提供元で公開 OAuth クライアントを作り、以下の戻り先 URL を登録してください。"), theme))
             .child(div().flex().items_center().gap(SP_2)
                .child(settings::hint(managed::CALLBACK, theme))
                .child(button("agent-mcp-copy-callback", label("URL をコピー"), theme, cx, |_, cx| {
                    cx.write_to_clipboard(gpui::ClipboardItem::new_string(managed::CALLBACK.into()));
                })))
            .child(settings::hint(label("2. クライアント ID を入力してください。自動検出に対応している場合はエンドポイントを空欄にできます。"), theme))
            .child(settings::hint(label("3. 保存してから「ログイン」を押し、ブラウザーで許可してください。"), theme)));
    if editor.id.is_some() && !same_target && editor.original_url.is_some() {
        panel = panel.child(settings::hint(label("接続先を変えると保存したヘッダーと認証が消えます"), theme));
    }
    panel = panel.children(keys.into_iter().map(|key| {
        let owned = key.clone();
        let remove = delete_button(format!("agent-mcp-secret-remove-{key}"), label("削除"), theme, cx, move |root, _| {
            if let Some(editor) = &mut root.settings.agent_mcp.editor {
                editor.secrets.set.remove(&owned);
                editor.secrets.remove.insert(owned.clone());
            }
        });
        settings::setting_row(key.clone(), label("設定あり"), remove, theme)
    }));
    panel.child(div().flex().flex_wrap().gap(SP_2)
        .child(button("agent-mcp-secret-set", label("秘密情報を登録"), theme, cx, |root, _| {
            let state = &mut root.settings.agent_mcp;
            if let Some(editor) = &mut state.editor {
                match editor.set_secret() {
                    Ok(()) => { root.last_error = None; state.focused = None; }
                    Err(error) => root.last_error = Some(ui_label(root.fill.prefs.language, error).into()),
                }
            }
        }))
        .child(save_button(label("保存"), theme, cx, |root, cx| {
            let state = &root.settings.agent_mcp;
            let Some(editor) = &state.editor else { return };
            let cwd = state.query.as_ref().and_then(|query| query.1.as_deref());
            match editor.request(cwd) {
                Ok((server, secrets)) => {
                    let id = editor.id.clone();
                    run(root, cx, state.editor_generation(), true, move |home, query| {
                        managed::save(home, &query.0, id.as_deref(), server, secrets).map(|_| ())
                    });
                }
                Err(error) => root.last_error = Some(ui_label(root.fill.prefs.language, error).into()),
            }
        }))
        .child(button("agent-mcp-cancel", label("キャンセル"), theme, cx, |root, _| {
            root.settings.agent_mcp.editor = None;
            root.settings.agent_mcp.focused = None;
        })))
}


#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Styled;

    #[test]
    fn editing_project_mcp_from_subfolder_preserves_original_project_path() {
        let repo = PathBuf::from("/tmp/example-repo");
        let sub = repo.join("sub");
        let summary = Summary {
            id: "srv-1".into(),
            server: Server {
                name: "docs".into(),
                project: Some(repo.clone()),
                claude: true,
                codex: true,
                transport: Transport::Http {
                    url: "https://mcp.example.com".into(),
                    oauth: OAuthSettings::default(),
                },
            },
            secret_keys: BTreeSet::new(),
            auth: AuthState::Unauthenticated,
        };
        let editor = Editor::new(&summary);
        let (saved, _) = editor.request(Some(&sub)).unwrap();
        assert_eq!(saved.project.as_deref(), Some(repo.as_path()));

        let mut fresh = Editor::for_add();
        fresh.name = "fresh".into();
        fresh.command = "npx".into();
        fresh.project = true;
        let (created, _) = fresh.request(Some(&sub)).unwrap();
        assert_eq!(created.project.as_deref(), Some(sub.as_path()));
    }

    #[gpui::test]
    fn mcp_save_uses_accent_and_delete_uses_danger_in_both_themes(cx: &mut gpui::TestAppContext) {
        let root = cx.new(|_| RootView::with_sessions(Vec::new()));
        root.update(cx, |_, cx| {
            for theme in [Theme::DARK, Theme::LIGHT] {
                let mut save = save_button("保存", theme, cx, |_, _| {});
                let mut delete = delete_button("agent-mcp-delete-test".into(), "削除", theme, cx, |_, _| {});
                assert_eq!(save.style().border_color, Some(gpui::rgb(theme.accent).into()));
                assert_eq!(delete.style().border_color, Some(gpui::rgb(theme.danger).into()));
            }
        });
    }
}
