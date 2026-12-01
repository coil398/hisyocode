use std::{sync::mpsc, time::Instant};

use gpui::{div, prelude::*, ClickEvent, Context, IntoElement, SharedString};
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

#[derive(Default)]
pub(super) struct AppUpdate {
    checked: Option<Instant>,
    requested: Option<bool>,
    available: Option<Available>,
    progress: Option<&'static str>,
    phases: Option<mpsc::Receiver<Progress>>,
    error: Option<String>,
    busy: bool,
    installed_source: bool,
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
            return Err("更新なし".into());
        }
        self.app_update.requested = Some(install);
        Ok(())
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
        state.busy = true;
        state.error = None;
        state.progress = Some(if install {
            "更新中…"
        } else {
            "確認中…"
        });
        let (tx, rx) = mpsc::channel();
        state.phases = install.then_some(rx);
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
                            None => Err("更新なし".into()),
                        }
                    } else if source_update_possible() {
                        update::check()
                            .map(|source| source.available.then_some(Available::Source(source)))
                    } else {
                        release_update::check().map(|release| release.map(Available::Release))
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
                        state.available = available;
                        state.installed_source = install;
                    }
                    Err(error) => {
                        if install {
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

    pub(super) fn app_update_available(&self) -> bool {
        self.app_update.available.is_some()
    }

    pub(super) fn sidebar_update(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let update = self.app_update.available.as_ref()?;
        let label = self
            .app_update
            .progress
            .map(SharedString::from)
            .unwrap_or_else(|| format!("更新 {}", update.version()).into());
        Some(control_button("sidebar-update", label, false, theme).when(
            !self.app_update.busy,
            |button| {
                button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    let _ = root.dispatch("update.install");
                    cx.notify();
                }))
            },
        ))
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
        let status = state.progress.or(if !updatable() {
            Some(release_update::UNSUPPORTED)
        } else if state.error.is_some() {
            Some("確認できない")
        } else if state.available.is_some() {
            None
        } else if state.installed_source {
            Some("更新した")
        } else if state.checked.is_some() {
            Some("最新")
        } else {
            Some("確認中")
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
                        "更新",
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
                        "確認",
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
