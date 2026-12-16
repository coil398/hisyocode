use std::{sync::mpsc, time::Instant};

use gpui::{div, prelude::*, ClickEvent, Context, IntoElement};
use hisyocode_core::{
    dlog,
    release_update::{self, Progress, Release},
    update,
};

use super::RootView;
use crate::{settings::control_button, theme::Theme};

#[derive(Clone, Debug)]
enum Available {
    Release(Release),
    Source(update::UpdateResult),
}

impl Available {
    fn version(&self) -> &str {
        match self {
            Self::Release(release) => release.version(),
            Self::Source(source) => &source.remote,
        }
    }
}

pub(super) struct AppUpdate {
    prefs: release_update::Prefs,
    checked: Option<Instant>,
    requested: Option<bool>,
    available: Option<Available>,
    progress: Option<&'static str>,
    phases: Option<mpsc::Receiver<Progress>>,
    error: Option<String>,
    busy: bool,
    installed_source: bool,
}

impl Default for AppUpdate {
    fn default() -> Self {
        Self {
            prefs: release_update::load_prefs(&hisyocode_core::sys::home_dir()),
            checked: None,
            requested: None,
            available: None,
            progress: None,
            phases: None,
            error: None,
            busy: false,
            installed_source: false,
        }
    }
}

impl AppUpdate {
    pub(super) fn prefs(&self) -> release_update::Prefs {
        self.prefs
    }

    /// 設定を保存し、新しい配信先で確認し直す。
    pub(super) fn set_prefs(&mut self, prefs: release_update::Prefs) -> Result<(), String> {
        release_update::save_prefs(&hisyocode_core::sys::home_dir(), prefs)?;
        if prefs.channel != self.prefs.channel {
            self.checked = None;
            self.available = None;
        }
        self.prefs = prefs;
        Ok(())
    }
}

/// 開発ビルドはソースから更新する。macOS はこの経路を使わない。
fn source_update_possible() -> bool {
    !cfg!(target_os = "macos") && release_update::development()
}

/// アプリ内で配布版かソースのどちらかに更新できるか。
fn updatable() -> bool {
    release_update::supported() || source_update_possible()
}

impl RootView {
    pub(crate) fn request_app_update(&mut self, install: bool) -> Result<(), String> {
        if self.app_update.busy {
            return Err("更新を処理中".into());
        }
        if install && self.app_update.available.is_none() {
            return Err("利用できる更新はありません".into());
        }
        self.app_update.requested = Some(install);
        Ok(())
    }

    pub(crate) fn app_update_prefs(&self) -> release_update::Prefs {
        self.app_update.prefs()
    }

    pub(crate) fn set_app_update_prefs(&mut self, prefs: release_update::Prefs) -> Result<(), String> {
        self.app_update.set_prefs(prefs)
    }

    /// つないだ PC の hisyocode を更新する。入れ替えと再起動は接続先が行い、再接続でバージョンが変わる。
    pub(crate) fn update_remote(&mut self, remote_id: String, cx: &mut Context<Self>) {
        let Some(panel) = self.remotes.iter_mut().find(|panel| panel.remote.id == remote_id) else { return };
        if panel.is_updating() {
            return;
        }
        panel.updating = Some(Instant::now());
        let agent = panel.agent();
        self.cancel_watches_for_remote(&remote_id);
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move { agent.app_update() }).await;
            let _ = this.update(cx, |root, cx| {
                if !matches!(result, Ok(Some(_))) {
                    if let Some(panel) = root.remotes.iter_mut().find(|panel| panel.remote.id == remote_id) {
                        panel.updating = None;
                    }
                }
                match result {
                    Ok(None) => root.last_error = Some("接続先に新しい版はありませんでした".into()),
                    Err(error) => {
                        dlog::err("remote.update", &error);
                        root.last_error = Some(error);
                    }
                    Ok(Some(_)) => {}
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn drive_app_update(&mut self, cx: &mut Context<Self>) {
        let state = &mut self.app_update;
        if let Some(phase) = state.phases.as_ref().and_then(|rx| rx.try_iter().last()) {
            state.progress = Some(match phase {
                Progress::Downloading => "ダウンロード中…",
                Progress::Verifying => "SHA-256 を確認中…",
                Progress::Extracting => "展開中…",
                Progress::Installing => "入れ替えて再起動中…",
            });
            cx.notify();
        }
        if state.busy {
            return;
        }
        let install = match state.requested.take() {
            Some(install) => install,
            None if self.desktop_services
                && updatable()
                && state
                    .checked
                    .is_none_or(|at| at.elapsed() >= release_update::INTERVAL) =>
            {
                false
            }
            None => return,
        };
        let target = state.available.clone();
        let channel = state.prefs.channel;
        state.busy = true;
        state.error = None;
        state.progress = Some(if install {
            "更新中…"
        } else {
            "確認中…"
        });
        let (tx, rx) = mpsc::channel();
        state.phases = install.then_some(rx);
        let home = hisyocode_core::sys::home_dir();
        if install {
            hisyocode_core::links::clear_background_view(&home);
            if let Some((_, thread)) = self.remote_selected.as_ref()
                .filter(|(id, _)| id == hisyocode_core::links::BACKGROUND_REMOTE_ID)
            {
                if let Err(error) = hisyocode_core::links::save_background_view(&home, &thread.0) {
                    dlog::err("app.update.background_view", &error);
                }
            }
            self.persist_thread_drafts();
        }
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if install {
                        match target {
                            Some(Available::Release(release)) => {
                                release_update::install(&release, |phase| {
                                    let _ = tx.send(phase);
                                })
                                .map(|()| None)
                            }
                            Some(Available::Source(_)) => update::install().map(|_| None),
                            None => Err("利用できる更新はありません".into()),
                        }
                    } else if source_update_possible() {
                        update::check()
                            .map(|source| source.available.then_some(Available::Source(source)))
                    } else {
                        release_update::check(channel).map(|release| release.map(Available::Release))
                    }
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                let state = &mut root.app_update;
                state.busy = false;
                state.progress = None;
                state.phases = None;
                state.checked = Some(Instant::now());
                match result {
                    Ok(available) => {
                        let auto = !install
                            && state.prefs.apply == release_update::Apply::Auto
                            && matches!(available, Some(Available::Release(_)));
                        state.available = available;
                        state.installed_source = install;
                        if auto {
                            state.requested = Some(true);
                        }
                    }
                    Err(error) => {
                        if install {
                            hisyocode_core::links::clear_background_view(&home);
                            root.last_error = Some(error.clone());
                        }
                        dlog::err("app.update", &error);
                        if !install {
                            state.available = None;
                        }
                        state.error = Some(error);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub(super) fn sidebar_update(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        self.app_update.available.as_ref()?;
        let label = self.label("アップデート");
        Some(crate::ui::compact_button(
            "sidebar-update", label, crate::ui::ButtonVariant::Ghost,
            false, true, theme,
        )
            .rounded(crate::theme::R_FULL)
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.activate_from_button("settings.open", window, cx);
                root.settings.select_page(crate::settings::Page::About);
                cx.notify();
            })))
    }

    pub(crate) fn app_update_buttons(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let state = &self.app_update;
        let url = match &state.available {
            Some(Available::Release(release)) => Some(release.html_url.clone()),
            _ => None,
        };
        let managed = release_update::managed().map(|name| format!("{name} で更新"));
        let status = state.progress.map(str::to_owned).or(if !updatable() {
            Some(managed.unwrap_or_else(|| release_update::UNSUPPORTED.to_owned()))
        } else if state.error.is_some() {
            Some("確認できません".to_owned())
        } else if state.available.is_some() {
            None
        } else if state.installed_source {
            Some("更新しました".to_owned())
        } else if state.checked.is_some() {
            Some("最新バージョン".to_owned())
        } else {
            Some("確認中".to_owned())
        });
        div()
            .flex()
            .items_center()
            .gap(crate::theme::SP_2)
            .when_some(status, |row, status| {
                row.child(
                    crate::settings::hint(status, theme)
                        .id("app-update-status")
                        .when_some(state.error.clone(), |label, error| {
                            label.tooltip(crate::theme::tooltip(error))
                        }),
                )
            })
            .when_some(url, |row, url| {
                row.child(
                    control_button("update-notes", "リリースノート", false, theme)
                        .on_click(move |_, _, cx| cx.open_url(&url)),
                )
            })
            .when_some(state.available.as_ref(), |row, available| {
                row.child(
                    crate::ui::compact_button(
                        "update-install",
                        "今すぐ更新",
                        crate::ui::ButtonVariant::Primary,
                        false,
                        !state.busy,
                        theme,
                    )
                    .tooltip(crate::theme::tooltip(format!(
                        "更新 {}",
                        available.version()
                    )))
                    .when(!state.busy, |button| {
                        button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            let _ = root.dispatch("update.install");
                            cx.notify();
                        }))
                    },
                ))
            })
            .when(state.available.is_none() && updatable(), |row| {
                row.child(
                    crate::ui::compact_button(
                        "update-check",
                        "更新を確認",
                        crate::ui::ButtonVariant::Secondary,
                        false,
                        !state.busy,
                        theme,
                    )
                    .when(!state.busy, |button| {
                        button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            let _ = root.dispatch("update.check");
                            cx.notify();
                        }))
                    }),
                )
            })
    }
}
