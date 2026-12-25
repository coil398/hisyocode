use std::{path::PathBuf, sync::Arc};

use gpui::{div, prelude::*, ClickEvent, Context, Window};
use hisyocode_core::{
    agent::location::Location,
    settings::bundles::{self, Ai, Installed, Preview, Scope, Store},
    i18n::ui_label,
};

use crate::{
    root::{input_field, InputField, RootView},
    settings::{self, Page},
    theme::{Theme, CONTROL_H, SP_2, SP_3, SP_4},
    ui::{self, ButtonVariant},
};

pub(crate) const ROW: &str = "ai-bundles";
pub(crate) const COMMAND: &str = "plugins.openBundles";

#[derive(Default)]
pub(crate) struct State {
    pub text: String,
    #[cfg(test)]
    test_home: Option<PathBuf>,
    preview: Option<(String, Arc<Preview>)>,
    target: Option<Ai>,
    project: Option<PathBuf>,
    installed: Vec<Installed>,
    loaded: bool,
    revision: usize,
    preview_loading: bool,
    preview_error: Option<bundles::Error>,
    mutating: bool,
    error: Option<bundles::Error>,
}

impl State {
    fn preview(&self) -> Option<&Arc<Preview>> {
        self.preview
            .as_ref()
            .filter(|(source, _)| source == &self.text)
            .map(|(_, value)| value)
    }

    fn scope(&self) -> Scope {
        self.project.clone().map_or(Scope::Global, Scope::Project)
    }

    fn target(&self, targets: &[Ai]) -> Option<Ai> {
        self.target
            .filter(|target| targets.contains(target))
            .or_else(|| targets.first().copied())
    }
}

fn store(_state: &State) -> Store {
    #[cfg(test)]
    if let Some(home) = &_state.test_home {
        return Store::new(home.clone());
    }
    Store::new(hisyocode_core::sys::home_dir())
}

pub(crate) fn sync(root: &mut RootView, cx: &mut Context<RootView>) {
    if !root.settings.open || root.settings.page() != Page::Plugins {
        root.settings.bundles.loaded = false;
        return;
    }
    if !root.settings.bundles.mutating && !root.settings.bundles.loaded {
        root.settings.bundles.loaded = true;
        let revision = root.settings.bundles.revision;
        let store = store(&root.settings.bundles);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { store.list() })
                .await;
            let _ = this.update(cx, |root, cx| {
                if root.settings.bundles.revision != revision {
                    return;
                }
                match result {
                    Ok(installed) => root.settings.bundles.installed = installed,
                    Err(error) => root.settings.bundles.error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub(crate) fn start_preview(root: &mut RootView, cx: &mut Context<RootView>) {
    let state = &mut root.settings.bundles;
    if state.preview_loading || state.text.trim().is_empty() {
        return;
    }
    let source = state.text.clone();
    state.preview = None;
    state.preview_error = None;
    state.preview_loading = true;
    cx.spawn(async move |this, cx| {
        let input = source.clone();
        let result = cx
            .background_executor()
            .spawn(async move { bundles::preview(&input) })
            .await;
        let _ = this.update(cx, |root, cx| {
            let state = &mut root.settings.bundles;
            state.preview_loading = false;
            if state.text == source {
                match result {
                    Ok(preview) => state.preview = Some((source, Arc::new(preview))),
                    Err(error) => state.preview_error = Some(error),
                }
            }
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

fn mutate(
    root: &mut RootView,
    cx: &mut Context<RootView>,
    notice: &'static str,
    installing: Option<Arc<Preview>>,
    action: impl FnOnce(&Store) -> Result<(), bundles::Error> + Send + 'static,
) {
    if root.settings.bundles.mutating {
        return;
    }
    root.settings.bundles.mutating = true;
    root.settings.bundles.error = None;
    root.settings.bundles.revision += 1;
    let store = store(&root.settings.bundles);
    cx.spawn(async move |this, cx| {
        let result = cx
            .background_executor()
            .spawn(async move {
                action(&store)?;
                store.list()
            })
            .await;
        let _ = this.update(cx, |root, cx| {
            let state = &mut root.settings.bundles;
            state.mutating = false;
            match result {
                Ok(installed) => {
                    state.installed = installed;
                    state.loaded = true;
                    if let Some(installing) = installing {
                        if state
                            .preview
                            .as_ref()
                            .is_some_and(|(_, current)| Arc::ptr_eq(&installing, current))
                        {
                            state.preview = None;
                        }
                    }
                    root.fill.note(ui_label(root.fill.prefs.language, notice));
                    root.refresh_frame(cx);
                }
                Err(error) => state.error = Some(error),
            }
            cx.notify();
        });
    })
    .detach();
    cx.notify();
}

fn focus_source(root: &mut RootView, window: &mut Window, cx: &mut Context<RootView>) {
    root.focus_plugin_settings_input(InputField::BundleSource, None);
    root.ensure_focus(cx).focus(window);
    cx.notify();
}

fn pick_folder(cx: &mut Context<RootView>, project: bool) {
    let paths = cx.prompt_for_paths(gpui::PathPromptOptions {
        directories: true,
        files: false,
        multiple: false,
        prompt: None,
    });
    cx.spawn(async move |this, cx| {
        let selection = match paths.await {
            Ok(Ok(Some(paths))) => paths.into_iter().next().map(Ok),
            Ok(Err(_)) => Some(Err(bundles::Error::Source)),
            _ => None,
        };
        let Some(selection) = selection else { return };
        let _ = this.update(cx, |root, cx| {
            match selection {
                Ok(path) if project => root.settings.bundles.project = Some(path),
                Ok(path) => {
                    root.settings.bundles.text = path.to_string_lossy().into_owned();
                    start_preview(root, cx);
                }
                Err(error) => root.settings.bundles.error = Some(error),
            }
            cx.notify();
        });
    })
    .detach();
}

pub(crate) fn element(
    root: &RootView,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<gpui::Div> {
    let lang = root.fill.prefs.language;
    let t = |text| ui_label(lang, text);
    let state = &root.settings.bundles;
    let project = (root.composer_location() == Location::Native)
        .then(|| root.settings_project_path())
        .flatten();
    let current_scope = state.scope();
    let editing = matches!(
        root.plugins.settings_editing,
        Some((InputField::BundleSource, _))
    );
    let mut section = div()
        .id(ROW)
        .debug_selector(|| "settings-row-ai-bundles".into())
        .flex()
        .flex_col()
        .min_w_0()
        .gap(SP_3)
        .py(SP_4)
        .child(
            div()
                .flex()
                .gap(SP_2)
                .items_center()
                .child(
                    ui::button_shell(
                        "bundle-source-focus",
                        ButtonVariant::Ghost,
                        false,
                        true,
                        theme,
                    )
                    .child(t("取得元"))
                    .on_click(cx.listener(
                        |root, _: &ClickEvent, window, cx| focus_source(root, window, cx),
                    )),
                )
                .child(
                    ui::input_shell("bundle-source-input", editing, true, theme)
                        .debug_selector(|| "bundle-source-input".into())
                        .flex_1()
                        .min_w_0()
                        .h(CONTROL_H)
                        .flex()
                        .items_center()
                        .px(SP_2)
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|root, _, window, cx| {
                                focus_source(root, window, cx);
                            }),
                        )
                        .child(div().flex_1().min_w_0().child(input_field(
                            &root.text_input,
                            InputField::BundleSource,
                            &state.text,
                            t("フォルダ・ファイルのパス、または HTTPS URL"),
                            cx,
                        ))),
                )
                .child(
                    ui::button_shell(
                        "bundle-preview",
                        ButtonVariant::Secondary,
                        false,
                        !state.preview_loading && !state.text.trim().is_empty(),
                        theme,
                    )
                    .debug_selector(|| "bundle-preview".into())
                    .child(t("中身を確認"))
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| start_preview(root, cx))),
                ),
        )
        .child(
            div().flex().child(
                ui::button_shell(
                    "bundle-pick-source",
                    ButtonVariant::Ghost,
                    false,
                    !state.preview_loading,
                    theme,
                )
                .child(t("フォルダを選ぶ"))
                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| pick_folder(cx, false))),
            ),
        );
    if state.preview_loading {
        section = section.child(settings::hint(t("処理中…"), theme));
    }
    if let Some(error) = state.preview_error {
        section = section.child(ui::error_banner_shell(theme).child(t(error.label())));
    }
    if let Some(preview) = state.preview() {
        let targets = preview.targets(&current_scope);
        let target = state.target(&targets);
        let folder = project.clone();
        let scope = current_scope.clone();
        let preview_for_install = Arc::clone(preview);
        let ai_buttons = targets.iter().map(|ai| {
            let ai = *ai;
            ui::button_shell(
                ("bundle-target", ai as usize),
                ButtonVariant::Secondary,
                target == Some(ai),
                !state.mutating,
                theme,
            )
            .child(t(ai.label()))
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.settings.bundles.target = Some(ai);
                cx.notify();
            }))
        });
        section = section
            .child(settings::section_label(preview.name.clone(), theme))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(SP_2)
                    .child(
                        ui::button_shell(
                            "bundle-global",
                            ButtonVariant::Secondary,
                            current_scope == Scope::Global,
                            !state.mutating,
                            theme,
                        )
                        .child(t("すべてのフォルダ"))
                        .on_click(cx.listener(
                            |root, _: &ClickEvent, _, cx| {
                                root.settings.bundles.project = None;
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        ui::button_shell(
                            "bundle-project",
                            ButtonVariant::Secondary,
                            current_scope != Scope::Global,
                            !state.mutating,
                            theme,
                        )
                        .child(t("このフォルダのみ"))
                        .on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                if let Some(folder) = &folder {
                                    root.settings.bundles.project = Some(folder.clone());
                                    cx.notify();
                                } else {
                                    pick_folder(cx, true);
                                }
                            },
                        )),
                    ),
            )
            .when_some(state.project.as_ref(), |section, folder| {
                let folder = hisyocode_core::git::checkpoint::strip_verbatim(folder.clone());
                section.child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap(SP_2)
                        .child(settings::hint(folder.display().to_string(), theme))
                        .child(
                            ui::button_shell(
                                "bundle-pick-project",
                                ButtonVariant::Ghost,
                                false,
                                !state.mutating,
                                theme,
                            )
                            .child(t("フォルダを選ぶ"))
                            .on_click(
                                cx.listener(|_, _: &ClickEvent, _, cx| pick_folder(cx, true)),
                            ),
                        ),
                )
            })
            .child(div().flex().flex_wrap().gap(SP_2).children(ai_buttons))
            .children(preview.items.iter().map(|item| {
                let ais = item
                    .ais
                    .iter()
                    .filter(|ai| item.supports(**ai, &current_scope))
                    .map(|ai| t(ai.label()))
                    .collect::<Vec<_>>()
                    .join(" · ");
                let supported = target.is_some_and(|ai| item.supports(ai, &current_scope));
                let subtitle = if ais.is_empty() {
                    t("この範囲で導入できる AI はありません").to_owned()
                } else if !supported {
                    format!("{} · {ais}", t("選択した AI の対象外"))
                } else {
                    ais
                };
                div()
                    .flex()
                    .flex_col()
                    .gap(SP_2)
                    .child(div().child(format!("{} · {}", t(item.kind.label()), item.name)))
                    .child(settings::hint(subtitle, theme))
                    .child(div().whitespace_normal().child(item.detail.clone()))
            }))
            .when(
                target.is_some_and(|ai| {
                    preview.items.iter().any(|item| {
                        item.supports(ai, &current_scope) && item.runs_commands
                    })
                }),
                |section| {
                    section.child(
                        div().debug_selector(|| "bundle-command-warning".into()).child(settings::hint(
                            t("導入すると、AI がフックや MCP のコマンドを実行できるようになります。"),
                            theme,
                        )),
                    )
                },
            )
            .child(
                div().flex().child(
                    ui::button_shell(
                        "bundle-install",
                        ButtonVariant::Primary,
                        false,
                        target.is_some() && !state.mutating,
                        theme,
                    )
                    .debug_selector(|| "bundle-install".into())
                    .child(t("まとめて導入"))
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            let Some(target) = target else { return };
                            let Some(current) = root.settings.bundles.preview() else {
                                return;
                            };
                            if !Arc::ptr_eq(current, &preview_for_install) {
                                return;
                            }
                            let preview = Arc::clone(current);
                            let scope = scope.clone();
                            mutate(
                                root,
                                cx,
                                "バンドルを導入しました",
                                Some(Arc::clone(&preview)),
                                move |store| store.install(&preview, target, scope),
                            );
                        },
                    )),
                ),
            );
    }

    section
        .child(settings::section_label(t("導入したバンドル"), theme))
        .when(state.mutating, |section| {
            section.child(settings::hint(t("処理中…"), theme))
        })
        .when_some(state.error, |section, error| {
            section.child(ui::error_banner_shell(theme).child(t(error.label())))
        })
        .when(state.installed.is_empty(), |section| {
            section.child(settings::hint(t("導入したバンドルはありません"), theme))
        })
        .children(state.installed.iter().map(|bundle| {
            let toggle_id = bundle.id.clone();
            let remove_id = bundle.id.clone();
            let enabled = bundle.enabled;
            let scope = match &bundle.scope {
                Scope::Global => t("すべてのフォルダ").into(),
                Scope::Project(path) => path.display().to_string(),
            };
            div()
                .flex()
                .flex_wrap()
                .justify_between()
                .items_center()
                .gap(SP_2)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .min_w_0()
                        .child(bundle.name.clone())
                        .child(settings::hint(
                            format!(
                                "{scope} · {} · {}",
                                t(bundle.ai.label()),
                                t(if enabled {
                                    "有効"
                                } else {
                                    "バンドルは無効"
                                })
                            ),
                            theme,
                        )),
                )
                .child(
                    div()
                        .flex()
                        .gap(SP_2)
                        .child(
                            ui::button_shell(
                                gpui::SharedString::from(format!("bundle-toggle-{}", bundle.id)),
                                ButtonVariant::Secondary,
                                false,
                                !state.mutating,
                                theme,
                            )
                            .debug_selector(|| "bundle-toggle".into())
                            .child(t(if enabled {
                                "無効にする"
                            } else {
                                "有効にする"
                            }))
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    let id = toggle_id.clone();
                                    let notice = if enabled {
                                        "バンドルを無効にしました"
                                    } else {
                                        "バンドルを有効にしました"
                                    };
                                    mutate(root, cx, notice, None, move |store| {
                                        store.set_enabled(&id, !enabled)
                                    });
                                },
                            )),
                        )
                        .child(
                            ui::button_shell(
                                gpui::SharedString::from(format!("bundle-delete-{}", bundle.id)),
                                ButtonVariant::Danger,
                                false,
                                !state.mutating,
                                theme,
                            )
                            .debug_selector(|| "bundle-delete".into())
                            .child(t("削除"))
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    let id = remove_id.clone();
                                    mutate(
                                        root,
                                        cx,
                                        "バンドルを削除しました",
                                        None,
                                        move |store| store.remove(&id),
                                    );
                                },
                            )),
                        ),
                )
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{px, Modifiers};

    #[gpui::test]
    fn settings_preview_and_manage_a_real_project_bundle(cx: &mut gpui::TestAppContext) {
        assert!(crate::palette::commands()
            .iter()
            .any(|(id, _)| *id == COMMAND));
        let source = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        let directory = source.path().join("skills/check");
        std::fs::create_dir_all(&directory).unwrap();
        let frontmatter = "---\nname: check\nhooks:\n  Stop: []\n---";
        std::fs::write(
            directory.join("SKILL.md"),
            format!("{frontmatter}\n# Local skill"),
        )
        .unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.dispatch(COMMAND).unwrap();
            root.settings.bundles.text = source.path().display().to_string();
            root.settings.bundles.test_home = Some(home.path().into());
            root.settings.bundles.project = Some(project.path().into());
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(1000.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let input = cx.debug_bounds("bundle-source-input").unwrap();
        cx.simulate_click(input.center(), Modifiers::default());
        view.update(cx, |root, _| {
            root.handle_key("down").unwrap();
            assert_eq!(root.settings.page(), Page::Plugins);
        });
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let preview = root.settings.bundles.preview().unwrap();
            assert_eq!(preview.items[0].detail, frontmatter);
            assert!(root.settings.bundles.installed.is_empty());
        });

        cx.update(|window, cx| window.draw(cx).clear());
        assert!(cx.debug_bounds("bundle-command-warning").is_some());

        cx.simulate_keystrokes("end");
        cx.simulate_input("x");
        assert!(view.read_with(cx, |root, _| root.settings.bundles.preview().is_none()));
        cx.simulate_keystrokes(if cfg!(target_os = "macos") {
            "cmd-z"
        } else {
            "ctrl-z"
        });
        assert!(view.read_with(cx, |root, _| root.settings.bundles.preview().is_some()));

        let click = |cx: &mut gpui::VisualTestContext, selector| {
            cx.update(|window, cx| window.draw(cx).clear());
            let bounds = cx.debug_bounds(selector).unwrap();
            let viewport = cx.debug_bounds("settings-scroll").unwrap();
            if !viewport.contains(&bounds.center()) {
                view.update(cx, |root, cx| {
                    let scroll = root.settings.scroll();
                    let dy = viewport.center().y - bounds.center().y;
                    scroll.set_offset(gpui::point(px(0.), scroll.offset().y + dy));
                    cx.notify();
                });
                cx.update(|window, cx| window.draw(cx).clear());
            }
            let point = cx.debug_bounds(selector).unwrap().center();
            assert!(
                viewport.contains(&point),
                "{selector} is outside the settings scroll area"
            );
            cx.simulate_click(point, Modifiers::default());
            cx.run_until_parked();
        };
        let skill = project.path().join(".claude/skills/check/SKILL.md");
        click(cx, "bundle-install");
        view.read_with(cx, |root, _| {
            let state = &root.settings.bundles;
            assert!(
                skill.exists(),
                "scope={:?}, mutating={}, error={:?}",
                state.scope(),
                state.mutating,
                state.error
            );
            assert!(state.installed[0].enabled);
        });
        view.update(cx, |root, cx| {
            root.settings.bundles.preview_loading = true;
            cx.notify();
        });
        click(cx, "bundle-toggle");
        assert!(!skill.exists());
        assert!(view.read_with(cx, |root, _| root.settings.bundles.preview_loading));
        assert!(!view.read_with(cx, |root, _| root.settings.bundles.installed[0].enabled));
        click(cx, "bundle-toggle");
        assert!(skill.exists());
        click(cx, "bundle-delete");
        assert!(!skill.exists());
        assert!(view.read_with(cx, |root, _| root.settings.bundles.installed.is_empty()));
    }

    #[test]
    fn selecting_a_different_scope_rechecks_target_compatibility() {
        let source = tempfile::tempdir().unwrap();
        std::fs::write(source.path().join("SKILL.md"), "# Skill").unwrap();
        let preview = bundles::preview(source.path().to_str().unwrap()).unwrap();
        let mut state = State {
            target: Some(Ai::Secretary),
            ..Default::default()
        };
        assert_eq!(
            state.target(&preview.targets(&state.scope())),
            Some(Ai::Secretary)
        );
        state.project = Some(source.path().to_owned());
        assert_eq!(
            state.target(&preview.targets(&state.scope())),
            Some(Ai::Claude)
        );
    }
}
