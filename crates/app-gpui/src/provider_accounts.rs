use gpui::prelude::*;
use gpui::{div, ClickEvent, Context, SharedString};
use hisyocode_core::account_profiles::{self, AccountHome};
use hisyocode_core::provider_login::{self, AccountAction};
use hisyocode_core::provider_status::{self, AuthState};
use hisyocode_core::claude_token_login::TokenLogin;
use std::sync::Arc;
use hisyocode_core::{dlog, sys};

use super::{Focus, InputField, Location, PendingConfirm, RootView};
use crate::settings::{control_button, Settings};
use crate::theme::Theme;

#[derive(Clone, PartialEq, Eq)]
struct Target {
    provider: String,
    location: Location,
}

#[derive(Clone, PartialEq, Eq)]
pub(crate) struct AccountId {
    target: Target,
    name: String,
}

impl AccountId {
    fn terminal_key(&self) -> String {
        let place = match &self.target.location {
            Location::Native => "native".into(),
            Location::Wsl { distro } => format!("wsl:{distro}"),
        };
        format!(
            "account-login:{}:{place}:{}",
            self.target.provider, self.name
        )
    }
}

pub(crate) struct AccountForm {
    target: Target,
    pub(crate) name: String,
    /// Renaming this account (`Some(None)` is the default one) instead of adding.
    rename: Option<Option<String>>,
}

/// A Claude sign-in running `claude setup-token` behind the settings page.
pub(crate) struct TokenLoginUi {
    account: AccountId,
    login: Arc<TokenLogin>,
    pub(crate) code: String,
    pub(crate) code_focused: bool,
}

pub(crate) struct AccountList {
    target: Target,
    /// Name, sign-in state, and whether it signs in with a token.
    entries: Vec<(String, AuthState, bool)>,
    /// Display names, keyed by folder name; the empty key is the default account.
    labels: std::collections::BTreeMap<String, String>,
    loading: bool,
    refresh: bool,
    working: bool,
    error: Option<String>,
    list_error: Option<String>,
}

impl Settings {
    pub(crate) fn request_accounts(&mut self, provider: &str, location: &Location) {
        let provider = provider.to_ascii_lowercase();
        if !account_profiles::supported(&provider) {
            return;
        }
        let target = Target {
            provider,
            location: location.clone(),
        };
        match self.accounts.iter_mut().find(|row| row.target == target) {
            Some(row) => row.refresh = true,
            None => self.accounts.push(AccountList {
                target,
                entries: Vec::new(),
                labels: Default::default(),
                loading: false,
                refresh: true,
                working: false,
                error: None,
                list_error: None,
            }),
        }
    }

    fn accounts_mut(&mut self, target: &Target) -> &mut AccountList {
        self.accounts
            .iter_mut()
            .find(|row| &row.target == target)
            .expect("provider account list")
    }

    pub(super) fn account_login_finished(&mut self, terminal: usize) -> bool {
        let Some(account) = self.account_logins.remove(&terminal) else {
            return false;
        };
        self.accounts_mut(&account.target).refresh = true;
        true
    }
}

impl RootView {
    pub(super) fn refresh_provider_accounts(&mut self, cx: &mut Context<Self>) {
        for row in self
            .settings
            .accounts
            .iter_mut()
            .filter(|row| row.refresh && !row.loading && !row.working)
        {
            row.refresh = false;
            row.loading = true;
            let target = row.target.clone();
            let worker = target.clone();
            let pending = cx.background_executor().spawn(async move {
                let started = std::time::Instant::now();
                let result = (|| {
                    let home = AccountHome::for_location(&sys::home_dir(), &worker.location)?;
                    let entries = home
                        .names(&worker.provider)?
                        .into_iter()
                        .map(|name| {
                            let profile = home.resolve(&worker.provider, &name).ok();
                            let auth = profile.as_ref().map_or(AuthState::Unknown, |profile| {
                                provider_status::account_status(
                                    &worker.provider,
                                    &worker.location,
                                    profile,
                                )
                            });
                            let token = profile.as_ref().is_some_and(|profile| profile.uses_token());
                            (name, auth, token)
                        })
                        .collect::<Vec<_>>();
                    Ok::<_, String>((entries, home.labels(&worker.provider)))
                })();
                dlog::kv(
                    "provider.accounts.list",
                    &[
                        ("provider", &worker.provider),
                        ("location", &format!("{:?}", worker.location)),
                        ("result", if result.is_ok() { "ok" } else { "error" }),
                        ("count", &result.as_ref().map_or(0, |(entries, _)| entries.len()).to_string()),
                        ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                    ],
                );
                result
            });
            cx.spawn(async move |root, cx| {
                let result = pending.await;
                let _ = root.update(cx, |root, cx| {
                    let row = root.settings.accounts_mut(&target);
                    row.loading = false;
                    match result {
                        Ok((entries, labels)) => {
                            row.entries = entries;
                            row.labels = labels;
                            row.list_error = None;
                        }
                        Err(error) => row.list_error = Some(error),
                    }
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn start_account_form(&mut self, target: Target, rename: Option<Option<String>>) {
        let row = self.settings.accounts_mut(&target);
        row.error = None;
        let name = rename.as_ref().map_or_else(String::new, |name| {
            row.labels.get(name.as_deref().unwrap_or_default()).cloned()
                .or_else(|| name.clone())
                .unwrap_or_default()
        });
        self.settings.account_form = Some(AccountForm {
            target,
            name,
            rename,
        });
        self.settings.focused_filter = None;
        self.settings.search_focused = false;
        self.plugins.settings_editing = None;
        self.hermes.editing = None;
        self.focus = Focus::Settings;
        self.settings.focus_nav = true;
    }

    pub(super) fn add_provider_account(&mut self) -> Result<(), String> {
        let form = self
            .settings
            .account_form
            .as_ref()
            .ok_or("アカウント名を入れてください")?;
        let label = form.name.trim().to_owned();
        if let Some(name) = form.rename.clone() {
            let account = AccountId {
                target: form.target.clone(),
                name: name.clone().unwrap_or_default(),
            };
            let target = form.target.clone();
            return self.change_accounts(
                account,
                "provider.account.rename",
                move |home, account| {
                    // The folder name itself needs no label.
                    let label = if name.as_deref() == Some(label.as_str()) { "" } else { label.as_str() };
                    home.set_label(&account.target.provider, name.as_deref(), label)
                },
                move |root| {
                    if root.settings.account_form.as_ref().is_some_and(|form| form.target == target) {
                        root.settings.account_form = None;
                    }
                    root.picker_accounts_changed();
                    Ok(())
                },
            );
        }
        let folder = AccountHome::for_location(&sys::home_dir(), &form.target.location)?
            .folder_for(&form.target.provider, &label);
        let account = AccountId {
            target: form.target.clone(),
            name: folder,
        };
        let task = account.clone();
        self.change_accounts(
            account,
            "provider.account.create",
            move |home, account| {
                home.create(&account.target.provider, &account.name)?;
                if label != account.name {
                    home.set_label(&account.target.provider, Some(&account.name), &label)?;
                }
                Ok(())
            },
            move |root| {
                root.picker_accounts_changed();
                if root
                    .settings
                    .account_form
                    .as_ref()
                    .is_some_and(|form| form.target == task.target)
                {
                    root.settings.account_form = None;
                }
                root.start_account_login(task)
            },
        )
    }

    fn start_account_login(&mut self, account: AccountId) -> Result<(), String> {
        if account.target.provider == "claude" {
            return self.start_token_login(account);
        }
        let label = format!("{} のログイン", account.name);
        let task = account.clone();
        self.start_login_worker(move || {
            let home = AccountHome::for_location(&sys::home_dir(), &task.target.location)?;
            let profile = home.resolve(&task.target.provider, &task.name)?;
            let command = provider_login::account_launch(
                &task.target.provider,
                &task.target.location,
                &profile,
                AccountAction::Login,
            )?;
            Self::open_login_terminal(
                task.terminal_key(),
                &label,
                command.launch,
                command.remove_env,
                false,
                false,
            )
        })?;
        if let Some(pending) = &self.pending_login {
            self.settings
                .account_logins
                .insert(pending.terminal.id, account);
        }
        self.settings.focus_nav = true;
        Ok(())
    }

    /// Opens the browser sign-in for a Claude account. When it finishes the
    /// token is saved and the account runs with the normal ~/.claude.
    fn start_token_login(&mut self, account: AccountId) -> Result<(), String> {
        if let Some(previous) = self.settings.token_login.take() {
            previous.login.cancel();
        }
        let login = TokenLogin::start(&account.target.location)?;
        self.settings.accounts_mut(&account.target).error = None;
        self.settings.token_login = Some(TokenLoginUi {
            account,
            login: Arc::new(login),
            code: String::new(),
            code_focused: false,
        });
        Ok(())
    }

    fn cancel_token_login(&mut self) {
        if let Some(login) = self.settings.token_login.take() {
            login.login.cancel();
        }
    }

    pub(super) fn send_token_login_code(&mut self) -> Result<(), String> {
        let login = self.settings.token_login.as_mut().ok_or("ログイン中のアカウントがない")?;
        let text = login.code.trim().to_owned();
        login.code.clear();
        if text.starts_with("sk-ant-") {
            // A token made elsewhere (claude setup-token) is used as is.
            login.login.cancel();
            let account = self.settings.token_login.take().expect("token login").account;
            return self.save_account_token(account, text);
        }
        login.login.send_code(&text)
    }

    pub(super) fn poll_token_login(&mut self) {
        let Some(result) = self.settings.token_login.as_ref().and_then(|login| login.login.result()) else {
            return;
        };
        let login = self.settings.token_login.take().expect("token login");
        let account = login.account;
        let token = match result {
            Ok(token) => token,
            Err(error) => {
                if let Some(row) = self.settings.accounts.iter_mut().find(|row| row.target == account.target) {
                    row.error = Some(error);
                    row.refresh = true;
                }
                return;
            }
        };
        if let Err(error) = self.save_account_token(account, token) {
            self.last_error = Some(error);
        }
    }

    fn save_account_token(&mut self, account: AccountId, token: String) -> Result<(), String> {
        let place = account.target.location.clone();
        self.change_accounts(
            account,
            "provider.account.token",
            move |home, account| {
                let had_own_folder = !home.resolve(&account.target.provider, &account.name)?.uses_token();
                let profile = home.save_token(&account.target.provider, &account.name, &token)?;
                if had_own_folder {
                    // Threads made with the account's own folder keep resuming.
                    let shared = hisyocode_core::provider_paths::ProviderPaths::resolve(&sys::home_dir(), &place)
                        .map_err(|err| err.to_string())?;
                    account_profiles::share_claude_history(&profile.host, shared.claude())?;
                }
                Ok(())
            },
            |_| Ok(()),
        )
    }

    fn logout_provider_account(&mut self, account: AccountId) -> Result<(), String> {
        self.change_accounts(
            account,
            "provider.account.logout",
            |home, account| {
                let profile = home.resolve(&account.target.provider, &account.name)?;
                provider_status::account_logout(
                    &account.target.provider,
                    &account.target.location,
                    &profile,
                )
            },
            |_| Ok(()),
        )
    }

    fn request_account_delete(&mut self, account: AccountId) {
        let place = crate::live::location_label(&account.target.location);
        self.pending_confirm = Some(PendingConfirm {
            command: "provider.account.delete".into(),
            title: format!("「{}」を削除", self.settings.accounts.iter()
                .find(|row| row.target == account.target)
                .map_or_else(|| account.name.clone(), |row| account_profiles::display_name(&row.labels, Some(&account.name)))),
            detail: format!(
                "{place} のアカウント用フォルダーと、その中の CLI の会話履歴・設定を削除します。"
            ),
            thread_keys: Vec::new(),
        });
        self.settings.account_delete = Some(account);
    }

    pub(super) fn confirm_account_delete(&mut self) -> Result<(), String> {
        let account = self
            .settings
            .account_delete
            .take()
            .ok_or("削除するアカウントがない")?;
        let AccountId { target, name } = account.clone();
        self.change_accounts(
            account,
            "provider.account.delete",
            |home, account| {
                let provider = &account.target.provider;
                let place = &account.target.location;
                // On macOS the Claude CLI owns a Keychain entry for this directory.
                if cfg!(target_os = "macos") && provider == "claude" && *place == Location::Native {
                    let profile = home.resolve(provider, &account.name)?;
                    if !profile.uses_token()
                        && provider_status::account_status(provider, place, &profile)
                            == AuthState::Authenticated
                    {
                        provider_status::account_logout(provider, place, &profile)?;
                    }
                }
                home.delete(provider, &account.name)
            },
            move |root| {
                if let Some(saved) = &mut root.fill.prefs.new_thread {
                    if saved.remote.is_none()
                        && saved.location == target.location
                        && saved
                            .provider
                            .as_ref()
                            .is_some_and(|id| id.as_str() == target.provider)
                        && saved.account_profile.as_deref() == Some(name.as_str())
                    {
                        saved.account_profile = None;
                        if root.desktop_services {
                            root.save_ui_preferences()?;
                        }
                    }
                }
                if root.new_thread.remote.is_none()
                    && root.composer_location() == target.location
                    && root
                        .new_thread
                        .provider
                        .as_ref()
                        .is_some_and(|id| id.as_str() == target.provider)
                    && root.new_thread.account_profile.as_deref() == Some(name.as_str())
                {
                    root.new_thread.account_profile = None;
                }
                root.picker_accounts_changed();
                Ok(())
            },
        )
    }

    fn change_accounts(
        &mut self,
        account: AccountId,
        operation: &'static str,
        work: impl FnOnce(AccountHome, &AccountId) -> Result<(), String> + Send + 'static,
        complete: impl FnOnce(&mut Self) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self
            .settings
            .account_logins
            .values()
            .any(|login| login == &account)
        {
            return Err("ログイン端末を閉じてください".into());
        }
        let target = account.target.clone();
        let row = self.settings.accounts_mut(&target);
        if row.working || row.loading {
            return Err("アカウントを確認中です".into());
        }
        row.working = true;
        row.error = None;
        self.serial_command(
            operation,
            move || {
                let started = std::time::Instant::now();
                let result = AccountHome::for_location(&sys::home_dir(), &account.target.location)
                    .and_then(|home| work(home, &account));
                dlog::kv(
                    operation,
                    &[
                        ("provider", &account.target.provider),
                        ("location", &format!("{:?}", account.target.location)),
                        ("result", if result.is_ok() { "ok" } else { "error" }),
                        ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                    ],
                );
                result
            },
            move |root, result| {
                let result = result.and_then(|()| complete(root));
                let row = root.settings.accounts_mut(&target);
                row.working = false;
                row.refresh = true;
                row.error = result.err();
                Ok(())
            },
        )
    }

    pub(crate) fn render_provider_accounts(
        &self,
        name: &str,
        location: &Location,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let provider = name.to_ascii_lowercase();
        let row = self
            .settings
            .accounts
            .iter()
            .find(|row| row.target.provider == provider && row.target.location == *location)?;
        let target = row.target.clone();
        let form = self
            .settings
            .account_form
            .as_ref()
            .filter(|form| form.target == target);
        let available = !row.working && !row.loading;
        let accounts = div()
            .id(SharedString::from(format!(
                "{}-accounts",
                super::provider_updates::terminal_key(name, location)
            )))
            .flex()
            .flex_col()
            .when(form.is_none(), |accounts| {
                accounts.child(crate::settings::setting_row(
                    "アカウント",
                    "",
                    control_button(
                        format!("{name}-account-add"),
                        "アカウントを追加",
                        false,
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            root.start_account_form(target.clone(), None);
                            cx.notify();
                        },
                    )),
                    theme,
                ))
            })
            .when(row.loading && row.entries.is_empty(), |accounts| {
                accounts.child(
                    div()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(gpui::rgb(theme.fg[1]))
                        .child("確認中…"),
                )
            })
            .when(!row.entries.is_empty(), |accounts| {
                let target = row.target.clone();
                accounts.child(crate::settings::setting_row(
                    account_profiles::display_name(&row.labels, None),
                    "CLI に元からログインしているアカウント",
                    control_button("account-default-rename", "名前を変える", false, theme)
                        .when(available, |button| {
                            button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.start_account_form(target.clone(), Some(None));
                                cx.notify();
                            }))
                        }),
                    theme,
                ))
            })
            .children(row.entries.iter().map(|(name, auth, token)| {
                let shown = account_profiles::display_name(&row.labels, Some(name));
                let folder = if shown == *name { String::new() } else { format!("フォルダー: {name}") };
                let rename_target = row.target.clone();
                let rename_name = name.clone();
                let account = AccountId {
                    target: row.target.clone(),
                    name: name.clone(),
                };
                let key = account.terminal_key();
                let account_key = key.clone();
                let logging_in = self
                    .settings
                    .account_logins
                    .values()
                    .any(|item| *item == account);
                let login = account.clone();
                let logout = account.clone();
                let switch = account.clone();
                let token = *token;
                let claude = account.target.provider == "claude";
                let browser = self.settings.token_login.as_ref().filter(|login| login.account == account);
                let browser_url = browser.and_then(|login| login.login.url());
                let label = match auth {
                    _ if browser.is_some() => "ブラウザでログインしてください…",
                    _ if logging_in => "ログイン手続き中…",
                    AuthState::Authenticated if token => "ログイン中（共通設定）",
                    AuthState::Authenticated if claude => "ログイン中（専用フォルダー）",
                    AuthState::Authenticated => "ログイン中",
                    AuthState::Unauthenticated => "未ログイン",
                    AuthState::Unknown => "",
                };
                crate::settings::setting_row(
                    shown,
                    &folder,
                    div()
                        .flex()
                        .flex_wrap()
                        .justify_end()
                        .items_center()
                        .gap_2()
                        .when(!label.is_empty(), |row| {
                            row.child(crate::settings::hint(label, theme))
                        })
                        .when(
                            logging_in && self.login_terminals.contains_key(&key),
                            |actions| {
                                actions.child(
                                    control_button("account-terminal", "端末", false, theme)
                                        .on_click(cx.listener(
                                            move |root, _: &ClickEvent, _, cx| {
                                                root.active_login_terminal = Some(key.clone());
                                                root.focus = Focus::LoginTerminal;
                                                cx.notify();
                                            },
                                        )),
                                )
                            },
                        )
                        .when_some(browser_url, |actions, url| {
                            actions.child(
                                control_button("account-open-page", "ページを開く", false, theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error = sys::open_url(&url).err();
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(browser.is_some(), |actions| {
                            actions.child(
                                control_button("account-cancel-login", "やめる", false, theme)
                                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                        root.cancel_token_login();
                                        cx.notify();
                                    })),
                            )
                        })
                        .when(
                            browser.is_none() && claude && !token && !logging_in && *auth == AuthState::Authenticated,
                            |actions| {
                                actions.child(
                                    control_button("account-switch-token", "共通設定に切り替え", false, theme)
                                        .when(available, |button| {
                                            button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                                root.last_error = root.start_token_login(switch.clone()).err();
                                                cx.notify();
                                            }))
                                        }),
                                )
                            },
                        )
                        .when(
                            browser.is_none() && !logging_in && *auth != AuthState::Authenticated,
                            |actions| {
                                actions.child(
                                    control_button("account-login", "ログイン", false, theme).when(
                                        available,
                                        |button| {
                                            button.on_click(cx.listener(
                                                move |root, _: &ClickEvent, _, cx| {
                                                    root.last_error = root
                                                        .start_account_login(login.clone())
                                                        .err();
                                                    cx.notify();
                                                },
                                            ))
                                        },
                                    ),
                                )
                            },
                        )
                        .when(
                            browser.is_none() && !token && !logging_in && *auth == AuthState::Authenticated,
                            |actions| {
                                actions.child(
                                    control_button("account-logout", "ログアウト", false, theme)
                                        .when(available, |button| {
                                            button.on_click(cx.listener(
                                                move |root, _: &ClickEvent, _, cx| {
                                                    root.last_error = root
                                                        .logout_provider_account(logout.clone())
                                                        .err();
                                                    cx.notify();
                                                },
                                            ))
                                        }),
                                )
                            },
                        )
                        .child(control_button("account-rename", "名前を変える", false, theme).when(
                            available && browser.is_none(),
                            |button| {
                                button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.start_account_form(rename_target.clone(), Some(Some(rename_name.clone())));
                                    cx.notify();
                                }))
                            },
                        ))
                        .child(control_button("account-delete", "削除", false, theme).when(
                            available && !logging_in && browser.is_none(),
                            |button| {
                                button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    root.request_account_delete(account.clone());
                                    cx.notify();
                                }))
                            },
                        )),
                    theme,
                )
                .id(SharedString::from(account_key))
            }))
            .when_some(
                self.settings.token_login.as_ref().filter(|login| login.account.target == row.target),
                |accounts, login| {
                    accounts.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                crate::ui::input_shell(
                                    "provider-account-code-shell",
                                    self.input_target() == Some(InputField::ProviderAccountCode),
                                    true,
                                    theme,
                                )
                                .flex_1()
                                .h(crate::theme::CONTROL_H)
                                .flex()
                                .items_center()
                                .px(crate::theme::SP_2)
                                .child(super::input_field(
                                    &self.text_input,
                                    InputField::ProviderAccountCode,
                                    &login.code,
                                    "ブラウザに出たコード、またはトークンを貼る",
                                    cx,
                                )),
                            )
                            .child(
                                control_button("provider-account-code-send", "送る", false, theme)
                                    .h(crate::theme::CONTROL_H)
                                    .when(!login.code.trim().is_empty(), |button| {
                                        button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                            root.last_error = root.send_token_login_code().err();
                                            cx.notify();
                                        }))
                                    }),
                            ),
                    )
                },
            )
            .when_some(form, |accounts, form| {
                accounts.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            crate::ui::input_shell(
                                "provider-account-name-shell",
                                self.input_target() == Some(InputField::ProviderAccountName),
                                true,
                                theme,
                            )
                            .flex_1()
                            .h(crate::theme::CONTROL_H)
                            .flex()
                            .items_center()
                            .px(crate::theme::SP_2)
                            .child(super::input_field(
                                &self.text_input,
                                InputField::ProviderAccountName,
                                &form.name,
                                "名前（例: 仕事用、個人）",
                                cx,
                            )),
                        )
                        .child(
                            control_button(
                                "provider-account-save",
                                match (row.working, form.rename.is_some()) {
                                    (true, false) => "追加中…",
                                    (true, true) => "保存中…",
                                    (false, false) => "追加してログイン",
                                    (false, true) => "名前を保存",
                                },
                                false,
                                theme,
                            )
                            .h(crate::theme::CONTROL_H)
                            .when(
                                available && !form.name.trim().is_empty(),
                                |button| {
                                    button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                        root.last_error = root.add_provider_account().err();
                                        cx.notify();
                                    }))
                                },
                            ),
                        )
                        .child(
                            control_button("provider-account-cancel", "キャンセル", false, theme)
                                .h(crate::theme::CONTROL_H)
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.settings.account_form = None;
                                    cx.notify();
                                })),
                        ),
                )
            })
            .when_some(
                row.error.as_ref().or(row.list_error.as_ref()).cloned(),
                |accounts, error| accounts.child(crate::ui::error_banner_shell(theme).child(error)),
            );
        Some(accounts.into_any_element())
    }
}
