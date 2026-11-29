use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{div, rgb, ClickEvent, Context};
use hisyocode_core::{
    agent::location::Location,
    mcp_selection::{self, Inventory, Preferences, Provider, Source},
};

use crate::{
    root::RootView,
    settings::{self, Page},
    theme::Theme,
};

#[derive(Default)]
pub(crate) struct State {
    query: Option<(Location, Option<PathBuf>)>,
    inventory: Inventory,
}

pub(crate) fn sync(root: &mut RootView, cx: &mut Context<RootView>) {
    if !root.settings.open || root.settings.page() != Page::Mcp {
        root.settings.agent_mcp = State::default();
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
    root.settings.agent_mcp = State {
        query: Some(query.clone()),
        ..Default::default()
    };
    cx.spawn(async move |this, cx| {
        let (loaded, inventory) = cx
            .background_executor()
            .spawn(async move {
                let home = hisyocode_core::sys::home_dir();
                let inventory = mcp_selection::discover(&home, &query.0, query.1.as_deref());
                (query, inventory)
            })
            .await;
        let _ = this.update(cx, |root, cx| {
            if root.settings.agent_mcp.query.as_ref() == Some(&loaded) {
                match inventory {
                    Ok(inventory) => root.settings.agent_mcp.inventory = inventory,
                    Err(error) => root.last_error = Some(error),
                }
                cx.notify();
            }
        });
    })
    .detach();
}

pub(crate) fn element(root: &RootView, theme: Theme, cx: &mut Context<RootView>) -> gpui::Div {
    let state = &root.settings.agent_mcp.inventory;
    let prefs = &root.fill.prefs.mcp;
    div().flex().flex_col().gap_4().children(
        [
            ("Claude Code", Provider::Claude, &state.claude),
            ("Codex", Provider::Codex, &state.codex),
        ]
        .into_iter()
        .map(|(label, provider, servers)| {
            div()
                .flex()
                .flex_col()
                .gap_2()
                .pt_3()
                .child(
                    div()
                        .text_size(crate::theme::TEXT_SM)
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(label),
                )
                .children(
                    [
                        (Source::User, "ユーザー"),
                        (Source::Project, "プロジェクト"),
                        (Source::Plugin, "プラグイン"),
                        (Source::ClaudeAi, "claude.ai"),
                    ]
                    .into_iter()
                    .filter_map(|(source, title)| {
                        let account = source == Source::ClaudeAi && provider == Provider::Claude;
                        let rows = servers.iter().filter(|server| server.source == source);
                        if !account && rows.clone().next().is_none() {
                            return None;
                        }
                        let group = div()
                            .flex()
                            .flex_col()
                            .child(
                                div()
                                    .pt_1()
                                    .text_color(rgb(theme.fg[1]))
                                    .text_size(crate::theme::TEXT_XS)
                                    .child(title),
                            )
                            .when(account, |group| {
                                group.child(row(
                                    "すべてのコネクタ".into(),
                                    settings::toggle_switch(
                                        "mcp-connectors",
                                        "すべてのコネクタ",
                                        prefs.claude_ai,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            save(root, |prefs| prefs.claude_ai = !prefs.claude_ai);
                                            cx.notify();
                                        },
                                    )),
                                ))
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
                            row(label, toggle).when(!available, |row| row.opacity(0.5))
                        })))
                    }),
                )
        }),
    )
}

fn row(label: String, toggle: gpui::Stateful<gpui::Div>) -> gpui::Div {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .py_1()
        .text_size(crate::theme::TEXT_SM)
        .child(div().min_w_0().child(label))
        .child(toggle)
}

fn save(root: &mut RootView, edit: impl FnOnce(&mut Preferences)) {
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
}
