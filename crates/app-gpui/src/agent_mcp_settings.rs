use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{div, ClickEvent, Context};
use hisyocode_core::{
    agent::location::Location,
    mcp_selection::{self, Inventory, Preferences, Provider, Source, managed},
};

use crate::{
    root::RootView,
    settings::{self, Page},
    theme::Theme,
};

#[path = "agent_mcp_editor.rs"]
mod editor;
pub(crate) use editor::Field;

#[derive(Default)]
pub(crate) struct State {
    query: Option<(Location, Option<PathBuf>)>,
    inventory: Inventory,
    managed: Vec<managed::Summary>,
    editor: Option<editor::Editor>,
    generation: u64,
    pub(crate) focused: Option<Field>,
    #[cfg(test)]
    pub(crate) home: Option<PathBuf>,
}

impl State {
    fn home(&self) -> PathBuf {
        #[cfg(test)]
        if let Some(home) = &self.home {
            return home.clone();
        }
        hisyocode_core::sys::home_dir()
    }

    pub(crate) fn editor_generation(&self) -> Option<u64> {
        self.editor.as_ref().map(|_| self.generation)
    }

    fn close_editor(&mut self, generation: Option<u64>) {
        if generation.is_some() && generation == self.editor_generation() {
            self.editor = None;
            self.focused = None;
        }
    }

    pub(crate) fn text(&self, field: Field) -> &str {
        self.editor.as_ref().map_or("", |editor| editor.text(field))
    }

    pub(crate) fn set_text(&mut self, field: Field, text: String) {
        if let Some(editor) = &mut self.editor {
            editor.set_text(field, text);
        }
    }
}

fn open_editor(root: &mut RootView, editor: editor::Editor) {
    let state = &mut root.settings.agent_mcp;
    state.generation += 1;
    state.editor = Some(editor);
    state.focused = None;
    root.reset_mcp_input();
}

pub(crate) fn add(root: &mut RootView) {
    open_editor(root, editor::Editor::for_add());
}

pub(crate) fn sync(root: &mut RootView, cx: &mut Context<RootView>) {
    if !root.settings.open || root.settings.page() != Page::Mcp {
        let state = &mut root.settings.agent_mcp;
        state.query = None;
        state.inventory = Inventory::default();
        state.managed.clear();
        state.editor = None;
        state.focused = None;
        return;
    }
    let remote = root.composer_remote().is_some();
    let location = if remote {
        Location::Native
    } else {
        root.composer_location()
    };
    let cwd = if remote {
        None
    } else {
        root.settings_cwd().map(PathBuf::from)
    };
    let query = (location, cwd);
    if root.settings.agent_mcp.query.as_ref() == Some(&query) {
        return;
    }
    let state = &mut root.settings.agent_mcp;
    if state.query.replace(query.clone()).is_some() {
        state.editor = None;
        state.focused = None;
    }
    state.inventory = Inventory::default();
    state.managed.clear();
    let home = state.home();
    cx.spawn(async move |this, cx| {
        let (loaded, inventory, managed) = cx
            .background_executor()
            .spawn(async move {
                let inventory = mcp_selection::discover(&home, &query.0, query.1.as_deref());
                let managed = managed::list(&home, &query.0, query.1.as_deref());
                (query, inventory, managed)
            })
            .await;
        let _ = this.update(cx, |root, cx| {
            if root.settings.agent_mcp.query.as_ref() == Some(&loaded) {
                match inventory {
                    Ok(inventory) => root.settings.agent_mcp.inventory = inventory,
                    Err(error) => root.last_error = Some(error),
                }
                match managed {
                    Ok(servers) => root.settings.agent_mcp.managed = servers,
                    Err(error) => root.last_error = Some(hisyocode_core::i18n::ui_label(root.fill.prefs.language, error).into()),
                }
                cx.notify();
            }
        });
    })
    .detach();
}

pub(crate) fn element(root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> gpui::Div {
    let settings = &root.settings.agent_mcp;
    let state = &settings.inventory;
    let label = |ja| hisyocode_core::i18n::ui_label(root.fill.prefs.language, ja);
    let prefs = &root.fill.prefs.mcp;
    div().flex().flex_col().child(editor::element(root, theme, cx)).children(
        [
            ("Claude Code", Provider::Claude, &state.claude),
            ("Codex", Provider::Codex, &state.codex),
        ]
        .into_iter()
        .filter(|(_, provider, servers)| *provider == Provider::Claude || !servers.is_empty())
        .map(|(provider_name, provider, servers)| {
            div()
                .flex()
                .flex_col()
                .child(settings::section_label(provider_name, theme))
                .children(
                    [
                        (Source::User, "ユーザー"),
                        (Source::Project, "フォルダ"),
                        (Source::Plugin, "プラグイン"),
                        (Source::ClaudeAi, "claude.ai"),
                    ]
                    .into_iter()
                    .filter_map(|(source, title)| {
                        let account = source == Source::ClaudeAi && provider == Provider::Claude;
                        let rows = servers.iter().filter(|server| server.source == source
                            && !settings.managed.iter().any(|managed| {
                                managed.server.enabled(provider)
                                    && managed.server.name == server.name
                                    && managed.server.project.as_ref().map_or(Source::User, |_| Source::Project) == source
                            }));
                        if !account && rows.clone().next().is_none() {
                            return None;
                        }
                        let group = div()
                            .flex()
                            .flex_col()
                            .when(!account, |group| {
                                group.child(
                                    div()
                                        .pl(crate::theme::SP_4)
                                        .pt(crate::theme::SP_3)
                                        .pb(crate::theme::SP_1)
                                        .text_size(crate::theme::TEXT_MICRO)
                                        .font_weight(gpui::FontWeight::MEDIUM)
                                        .text_color(gpui::rgb(theme.fg[2]))
                                        .child(label(title)),
                                )
                            })
                            .when(account, |group| {
                                group.child(
                                    settings::setting_row(
                                        label("claude.ai のコネクタ"),
                                        "",
                                        settings::toggle_switch(
                                            "mcp-connectors",
                                            label("claude.ai のコネクタ"),
                                            prefs.claude_ai,
                                            theme,
                                        )
                                        .on_click(cx.listener(
                                            |root, _: &ClickEvent, _, cx| {
                                                save(root, |prefs| prefs.claude_ai = !prefs.claude_ai);
                                                cx.notify();
                                            },
                                        )),
                                        theme,
                                    ),
                                )
                            });
                        Some(group.children(rows.cloned().map(|server| {
                            let available = !account || prefs.claude_ai;
                            let label = server.name.clone();
                            let toggle = settings::toggle_switch(
                                format!("agent-mcp-{provider:?}-{source:?}-{label}"),
                                &label,
                                available && prefs.enabled(provider, &server),
                                theme,
                            )
                            .when(available, |toggle| {
                                toggle.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    save(root, |prefs| {
                                        let on = prefs.enabled(provider, &server);
                                        prefs.set_enabled(provider, server.clone(), !on);
                                    });
                                    cx.notify();
                                }))
                            });
                            settings::setting_row(label, "", toggle, theme)
                                .pl(if account {
                                    crate::theme::SP_6
                                } else {
                                    crate::theme::SP_4
                                })
                                .when(!available, |row| row.opacity(0.65))
                        })))
                    }),
                )
        }),
    )
}

pub(crate) fn save(root: &mut RootView, edit: impl FnOnce(&mut Preferences)) {
    let previous = root.fill.prefs.mcp.clone();
    edit(&mut root.fill.prefs.mcp);
    root.last_error = root.save_ui_preferences_before_launch().err();
    if root.last_error.is_some() {
        root.fill.prefs.mcp = previous;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::mcp_selection::Server;

    #[gpui::test]
    fn clicking_mcp_switches_persists_choices(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let user = Server {
            source: Source::User,
            name: "fixture".into(),
        };
        let connector = Server {
            source: Source::ClaudeAi,
            name: "claude.ai Fixture".into(),
        };
        let (_, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.start_state_writer(home.path().to_owned());
            root.settings.open = true;
            root.settings.select_page(Page::Mcp);
            root.settings.agent_mcp = State {
                query: Some((Location::Native, None)),
                inventory: Inventory {
                    claude: vec![user.clone(), connector.clone()],
                    codex: vec![user.clone()],
                },
                ..Default::default()
            };
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        for id in [
            "agent-mcp-Claude-User-fixture",
            "mcp-connectors",
            "agent-mcp-Claude-ClaudeAi-claude.ai Fixture",
        ] {
            let click = cx.debug_bounds(id).unwrap().center();
            cx.simulate_click(click, gpui::Modifiers::default());
            cx.update(|window, cx| window.draw(cx).clear());
        }
        let prefs = hisyocode_core::ui_prefs::load(home.path()).mcp;
        assert!(!prefs.enabled(Provider::Claude, &user));
        assert!(prefs.enabled(Provider::Codex, &user));
        assert!(prefs.claude_ai);
        assert!(!prefs.enabled(Provider::Claude, &connector));
    }
    #[gpui::test]
    fn mcp_input_arrows_and_undo_stay_with_the_open_form(cx: &mut gpui::TestAppContext) {
        let (root, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.dispatch("mcp.add").unwrap();
            root.settings.agent_mcp.focused = Some(Field::Name);
            root
        });
        cx.update(|window, cx| window.draw(cx).clear());
        root.update(cx, |root, _| {
            root.type_text("first");
            assert_eq!(root.settings.agent_mcp.text(Field::Name), "first");
        });
        cx.simulate_keystrokes("up down");
        root.update(cx, |root, cx| {
            assert_eq!(root.settings.page(), Page::Mcp);
            assert_eq!(root.settings.agent_mcp.text(Field::Name), "first");
            let first = root.settings.agent_mcp.editor_generation();

            add(root);
            let state = &mut root.settings.agent_mcp;
            assert_ne!(state.editor_generation(), first);
            state.focused = Some(Field::Name);
            state.close_editor(first);
            assert!(state.editor.is_some());
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear());
        cx.simulate_keystrokes("ctrl-z");
        root.update(cx, |root, _| {
            assert!(root.settings.agent_mcp.text(Field::Name).is_empty());
            root.type_text("second");
        });
        cx.simulate_keystrokes("ctrl-z");
        root.read_with(cx, |root, _| assert!(root.settings.agent_mcp.text(Field::Name).is_empty()));
        cx.simulate_keystrokes("ctrl-shift-z");
        root.read_with(cx, |root, _| assert_eq!(root.settings.agent_mcp.text(Field::Name), "second"));
    }

    #[gpui::test]
    fn agent_mcp_palette_add_edit_mask_and_delete(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let selection = Server { source: Source::User, name: "fixture".into() };
        let mut prefs = hisyocode_core::ui_prefs::load(home.path());
        for provider in [Provider::Claude, Provider::Codex] {
            prefs.mcp.set_enabled(provider, selection.clone(), false);
        }
        hisyocode_core::ui_prefs::save(home.path(), &prefs).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(Vec::new());
            root.fill.prefs.mcp = prefs.mcp.clone();
            root.fill.prefs.language = hisyocode_core::ui_prefs::UiLanguage::En;
            root.settings.agent_mcp.home = Some(home.path().to_owned());
            assert!(root.dispatch("mcp.add").is_ok());
            root
        });
        fn draw(cx: &mut gpui::VisualTestContext) {
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear());
        }
        fn click(cx: &mut gpui::VisualTestContext, id: &str) {
            draw(cx);
            let point = cx.debug_bounds(Box::leak(id.to_owned().into_boxed_str())).unwrap_or_else(|| panic!("missing {id}")).center();
            cx.simulate_click(point, gpui::Modifiers::default());
            draw(cx);
        }
        cx.simulate_resize(gpui::size(gpui::px(1100.), gpui::px(990.)));
        for (field, text) in [
            ("Name", "fixture"),
            ("Command", "printf"),
            ("SecretKey", "API_KEY"),
            ("SecretValue", "fixture-obscured"),
        ] {
            click(cx, &format!("mcp-field-{field}"));
            view.update(cx, |root, cx| {
                root.type_text(text);
                cx.notify();
            });
        }
        click(cx, "agent-mcp-secret-set");
        click(cx, "agent-mcp-save");
        let saved = managed::list(home.path(), &Location::Native, None).unwrap().pop().unwrap();
        view.read_with(cx, |root, _| {
            for provider in [Provider::Claude, Provider::Codex] {
                assert!(root.fill.prefs.mcp.enabled(provider, &selection));
            }
        });
        assert_eq!(saved.server.name, "fixture");
        assert!(saved.secret_keys.contains("API_KEY"));
        click(cx, &format!("agent-mcp-edit-{}", saved.id));
        click(cx, "agent-mcp-use-claude");
        click(cx, "agent-mcp-secret-remove-API_KEY");
        click(cx, "agent-mcp-save");
        let edited = managed::list(home.path(), &Location::Native, None).unwrap().pop().unwrap();
        assert!(!edited.server.claude);
        assert!(edited.server.codex);
        assert!(edited.secret_keys.is_empty());
        click(cx, "agent-mcp-add");
        click(cx, "mcp-field-Name");
        view.update(cx, |root, _| root.type_text("unrelated draft"));
        click(cx, &format!("agent-mcp-delete-{}", saved.id));
        assert!(managed::list(home.path(), &Location::Native, None).unwrap().is_empty());
        view.read_with(cx, |root, _| {
            assert_eq!(root.settings.agent_mcp.text(Field::Name), "unrelated draft");
        });
    }

}
