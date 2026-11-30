use gpui::prelude::*;
use gpui::{div, px, ClickEvent, Context, SharedString};
use hisyocode_core::account_profiles::{self, AccountHome};
use hisyocode_core::provider_login::{self, AccountAction};
use hisyocode_core::provider_status::{self, AuthState};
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
}

pub(crate) struct AccountList {
    target: Target,
    entries: Vec<(String, AuthState)>,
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
                            let auth = home.resolve(&worker.provider, &name).map_or(
                                AuthState::Unknown,
                                |profile| {
                                    provider_status::account_status(
                                        &worker.provider,
                                        &worker.location,
                                        &profile,
                                    )
                                },
                            );
                            (name, auth)
                        })
                        .collect::<Vec<_>>();
                    Ok::<_, String>(entries)
                })();
                dlog::kv(
                    "provider.accounts.list",
                    &[
                        ("provider", &worker.provider),
                        ("location", &format!("{:?}", worker.location)),
                        ("result", if result.is_ok() { "ok" } else { "error" }),
                        ("count", &result.as_ref().map_or(0, Vec::len).to_string()),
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
                        Ok(entries) => {
                            row.entries = entries;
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

    fn start_account_form(&mut self, target: Target) {
        self.settings.accounts_mut(&target).error = None;
        self.settings.account_form = Some(AccountForm {
            target,
            name: String::new(),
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
        let account = AccountId {
            target: form.target.clone(),
            name: form.name.trim().to_owned(),
        };
        let task = account.clone();
        self.change_accounts(
            account,
            "provider.account.create",
            move |home, account| {
                home.create(&account.target.provider, &account.name)?;
                Ok(())
            },
            move |root| {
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
            title: format!("「{}」を削除", account.name),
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
                    if provider_status::account_status(provider, place, &profile)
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
            .pl(crate::theme::SP_4)
            .pr(crate::theme::SP_2)
            .py(crate::theme::SP_2)
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().text_size(crate::theme::TEXT_SM).child("アカウント"))
                    .when(form.is_none(), |header| {
                        header.child(
                            control_button(
                                format!("{name}-account-add"),
                                "アカウントを追加",
                                false,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    root.start_account_form(target.clone());
                                    cx.notify();
                                },
                            )),
                        )
                    }),
            )
            .when(row.loading && row.entries.is_empty(), |accounts| {
                accounts.child(
                    div()
                        .text_size(crate::theme::TEXT_XS)
                        .text_color(gpui::rgb(theme.fg[1]))
                        .child("確認中…"),
                )
            })
            .children(row.entries.iter().map(|(name, auth)| {
                let account = AccountId {
                    target: row.target.clone(),
                    name: name.clone(),
                };
                let key = account.terminal_key();
                let logging_in = self
                    .settings
                    .account_logins
                    .values()
                    .any(|item| *item == account);
                let login = account.clone();
                let logout = account.clone();
                let label = match auth {
                    _ if logging_in => "ログイン手続き中…",
                    AuthState::Authenticated => "ログイン中",
                    AuthState::Unauthenticated => "未ログイン",
                    AuthState::Unknown => "状態不明",
                };
                div()
                    .id(SharedString::from(key.clone()))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(div().min_w_0().truncate().child(name.clone()))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .justify_end()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_size(crate::theme::TEXT_XS)
                                    .text_color(gpui::rgb(theme.fg[1]))
                                    .child(label),
                            )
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
                            .when(
                                !logging_in && *auth != AuthState::Authenticated,
                                |actions| {
                                    actions.child(
                                        control_button("account-login", "ログイン", false, theme)
                                            .when(available, |button| {
                                                button.on_click(cx.listener(
                                                    move |root, _: &ClickEvent, _, cx| {
                                                        root.last_error = root
                                                            .start_account_login(login.clone())
                                                            .err();
                                                        cx.notify();
                                                    },
                                                ))
                                            }),
                                    )
                                },
                            )
                            .when(
                                !logging_in && *auth == AuthState::Authenticated,
                                |actions| {
                                    actions.child(
                                        control_button(
                                            "account-logout",
                                            "ログアウト",
                                            false,
                                            theme,
                                        )
                                        .when(
                                            available,
                                            |button| {
                                                button.on_click(cx.listener(
                                                    move |root, _: &ClickEvent, _, cx| {
                                                        root.last_error = root
                                                            .logout_provider_account(logout.clone())
                                                            .err();
                                                        cx.notify();
                                                    },
                                                ))
                                            },
                                        ),
                                    )
                                },
                            )
                            .child(control_button("account-delete", "削除", false, theme).when(
                                available && !logging_in,
                                |button| {
                                    button.on_click(cx.listener(
                                        move |root, _: &ClickEvent, _, cx| {
                                            root.request_account_delete(account.clone());
                                            cx.notify();
                                        },
                                    ))
                                },
                            )),
                    )
            }))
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
                            .h(px(30.))
                            .px(crate::theme::SP_2)
                            .child(super::input_field(
                                &self.text_input,
                                InputField::ProviderAccountName,
                                &form.name,
                                "アカウント名",
                                cx,
                            )),
                        )
                        .child(
                            control_button(
                                "provider-account-save",
                                if row.working {
                                    "追加中…"
                                } else {
                                    "追加してログイン"
                                },
                                false,
                                theme,
                            )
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
