//! 選んだセッションの MCP 設定と接続状態。

use std::{path::PathBuf, time::Duration};

use gpui::{div, prelude::*, rgb, AnyElement, ClickEvent, Context, Div};
use hisyocode_core::{
    agent::{location::Location, McpConnection, McpServerStatus, ThreadId},
    mcp_selection::{self, Provider, SessionServer, Source, State},
};

use super::{panel_scroll, PanelTab, RemoteThread, RootView};
use crate::{
    theme::{self, single_line, Theme, TEXT_SM, TEXT_XS},
    ui,
};

#[derive(Clone, PartialEq, Eq)]
enum McpSource {
    Local {
        provider: Provider,
        location: Location,
        cwd: Option<PathBuf>,
        selection: Option<String>,
        live: Option<ThreadId>,
        live_started_at_ms: Option<u64>,
    },
    Remote { provider: Provider, thread: RemoteThread },
    Cli {
        provider: String,
        location: Location,
        cwd: Option<PathBuf>,
        selection: Option<String>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpAction {
    Login,
    Reconnect,
}

#[derive(Default)]
pub(super) struct McpPanel {
    source: Option<McpSource>,
    generation: u64,
    rows: Option<Result<Vec<SessionServer>, String>>,
    runtime: Vec<McpServerStatus>,
    runtime_confirmed: bool,
    status_error: bool,
    cli: Option<Result<Vec<hisyocode_core::provider_status::CliMcpServer>, String>>,
    reconnecting: Option<(String, McpAction)>,
    error: Option<String>,
}

impl McpPanel {
    #[cfg(test)]
    pub(super) fn rows(&self) -> &[SessionServer] {
        self.rows.as_ref().and_then(|rows| rows.as_ref().ok()).map_or(&[], Vec::as_slice)
    }

}

fn state_label(state: State) -> Option<&'static str> {
    match state {
        State::On => None,
        State::Off => Some("設定でオフ"),
        State::Disabled => Some("エージェント側で無効"),
        State::ConnectorsOff => Some("コネクタがオフ"),
        State::Shadowed => Some("同名の定義が優先"),
    }
}

fn connection_label(state: McpConnection) -> &'static str {
    match state {
        McpConnection::Pending => "接続中",
        McpConnection::Connected => "接続しました",
        McpConnection::Failed => "接続できませんでした",
        McpConnection::NeedsAuth => "認証が必要",
        McpConnection::Disabled => "無効",
    }
}

fn connection_dot(connection: McpConnection, theme: Theme) -> u32 {
    match connection {
        McpConnection::Pending => theme.info,
        McpConnection::Connected => theme.success,
        McpConnection::Failed => theme.danger,
        McpConnection::NeedsAuth => theme.warn,
        McpConnection::Disabled => theme.idle,
    }
}

fn mcp_action(connection: Option<McpConnection>) -> Option<McpAction> {
    match connection {
        Some(McpConnection::NeedsAuth) => Some(McpAction::Login),
        Some(McpConnection::Failed) => Some(McpAction::Reconnect),
        _ => None,
    }
}

fn render_mcp_row(
    index: usize,
    name: String,
    detail: Option<String>,
    dot: Option<u32>,
    label: String,
    error: Option<String>,
    controls: Option<Div>,
    theme: Theme,
) -> gpui::Stateful<Div> {
    div()
        .id(("mcp-server", index)).debug_selector(|| "mcp-server".into())
        .when_some(detail, |row, detail| row.tooltip(theme::tooltip(detail)))
        .flex().items_center().justify_between().flex_shrink_0().gap(theme::SP_2).py_1()
        .child(div().flex().flex_col().flex_1().min_w_0()
            .child(single_line(name).text_size(TEXT_SM).text_color(rgb(theme.fg[0])))
            .when(!label.is_empty(), |row| {
                row.child(div().id(("mcp-status", index)).debug_selector(|| "mcp-status".into())
                    .flex().items_center().gap(theme::SP_1)
                    .text_size(TEXT_XS).text_color(rgb(theme.fg[1]))
                    .when_some(dot, |status, color| status.child(div().flex_shrink_0()
                        .size(theme::SP_1_5).rounded(theme::R_FULL).bg(rgb(color))))
                    .child(label)
                    .when_some(error, |label, error| label.tooltip(theme::tooltip(error))))
            }))
        .when_some(controls, |row, controls| row.child(controls))
}

impl RootView {
    #[cfg(test)]
    pub(super) fn set_cli_mcp_for_test(&mut self, servers: Vec<hisyocode_core::provider_status::CliMcpServer>) {
        self.right_panel.mcp.source = self.mcp_source();
        self.right_panel.mcp.generation = self.right_panel.mcp.generation.wrapping_add(1);
        self.right_panel.mcp.cli = Some(Ok(servers));
    }

    #[cfg(test)]
    fn set_local_mcp_for_test(
        &mut self,
        runtime: Vec<McpServerStatus>,
        rows: Vec<SessionServer>,
    ) {
        self.right_panel.mcp.source = self.mcp_source();
        self.right_panel.mcp.generation = self.right_panel.mcp.generation.wrapping_add(1);
        self.right_panel.mcp.runtime = runtime;
        self.right_panel.mcp.runtime_confirmed = true;
        self.right_panel.mcp.rows = Some(Ok(rows));
    }

    fn apply_live_mcp_status(
        &mut self,
        source: &McpSource,
        generation: u64,
        result: Result<Vec<McpServerStatus>, String>,
        cx: &mut Context<Self>,
    ) {
        if self.right_panel.mcp.generation != generation
            || self.right_panel.mcp.source.as_ref() != Some(source)
            || self.mcp_source() != self.right_panel.mcp.source
        {
            return;
        }
        let state = &mut self.right_panel.mcp;
        let changed = match result {
            Ok(runtime) => {
                let changed = state.runtime != runtime || !state.runtime_confirmed || state.status_error;
                state.runtime = runtime;
                state.runtime_confirmed = true;
                state.status_error = false;
                changed
            }
            Err(_) => {
                let changed = state.runtime_confirmed || !state.status_error;
                state.runtime_confirmed = false;
                state.status_error = true;
                changed
            }
        };
        if changed {
            self.notify_right_panel(cx);
        }
    }

    fn mcp_source(&self) -> Option<McpSource> {
        if self.panel_tab() != Some(PanelTab::Mcp) || self.displaying_hermes() {
            return None;
        }
        if let Some(session) = self.panel_session() {
            let id = &session.id.0;
            let kind = session.agent.runtime_name();
            if let Some(remote) = self.panel_remote_thread() {
                return Provider::for_id(kind).map(|provider| McpSource::Remote { provider, thread: remote });
            }
            let location = self.live.session_location(session);
            let cwd = session.cwd.clone();
            if let Some(provider) = Provider::for_id(kind) {
                let live_info = self.live.thread_info(id).filter(|thread| !thread.status.is_exited());
                let live_started_at_ms = live_info.as_ref().map(|thread| thread.started_at_ms);
                let live = live_info.map(|thread| thread.thread_id.clone());
                return Some(McpSource::Local {
                    provider, location, cwd, selection: Some(id.clone()), live, live_started_at_ms,
                });
            }
            if matches!(kind, "opencode" | "devin" | "cursor" | "agy" | "antigravity" | "grok" | "deepseek") {
                return Some(McpSource::Cli { provider: kind.into(), location, cwd, selection: Some(id.clone()) });
            }
            return None;
        }
        if self.displaying_web_plugin() || self.composer_remote().is_some() || self.terminal_remote() {
            return None;
        }
        let cwd = self.current_workspace().map(|workspace| workspace.folder.as_str())
            .unwrap_or_else(|| self.new_thread.cwd.trim());
        let provider_id = self.composer_provider()?;
        let provider_name = provider_id.as_str();
        let location = self.composer_location();
        let cwd = (!cwd.is_empty()).then(|| PathBuf::from(cwd));
        let Some(provider) = Provider::for_id(provider_name) else {
            if matches!(provider_name, "opencode" | "devin" | "cursor" | "agy" | "antigravity" | "grok" | "deepseek") {
                return Some(McpSource::Cli { provider: provider_name.into(), location, cwd, selection: None });
            }
            return None;
        };
        Some(McpSource::Local {
            provider,
            location,
            cwd,
            selection: None,
            live: None,
            live_started_at_ms: None,
        })
    }

    pub(super) fn sync_session_mcp(&mut self, cx: &mut Context<Self>) {
        let source = self.mcp_source();
        if self.right_panel.mcp.source == source {
            return;
        }
        let generation = self.right_panel.mcp.generation.wrapping_add(1);
        self.right_panel.mcp = McpPanel { source: source.clone(), generation, ..Default::default() };
        let Some(source) = source else { return };
        let expected_source = source.clone();
        let client = self.live.client();
        let initial_client = client.clone();
        let home = self.refresh_home();
        let local_live = match &source {
            McpSource::Local { live: Some(thread), .. } => Some(thread.clone()),
            _ => None,
        };
        let remote = match &source {
            McpSource::Remote { thread, .. } => self.panel_remote_agent(thread),
            _ => None,
        };
        cx.spawn(async move |view, cx| {
            let (rows, runtime, cli) = cx.background_executor().spawn(async move {
                match source {
                    McpSource::Local { provider, location, cwd, live, .. } => {
                        let rows = mcp_selection::session_servers(&home, &location, cwd.as_deref(), provider);
                        let runtime = live.map(|thread| initial_client.mcp_status(&thread));
                        (Some(rows), runtime, None)
                    }
                    McpSource::Remote { thread, .. } => {
                        let rows = remote.ok_or_else(|| "他の PC の MCP を読み込めませんでした".to_owned())
                            .and_then(|agent| agent.session_mcp(&thread.thread));
                        (Some(rows), None, None)
                    }
                    McpSource::Cli { provider, location, cwd, .. } => {
                        (None, None, Some(hisyocode_core::provider_status::mcp_list(&location, &provider, cwd.as_deref())))
                    }
                }
            }).await;
            let _ = view.update(cx, |root, cx| {
                if root.right_panel.mcp.generation != generation || root.mcp_source() != root.right_panel.mcp.source {
                    return;
                }
                let state = &mut root.right_panel.mcp;
                state.rows = rows;
                state.cli = cli;
                if let Some(runtime) = runtime {
                    match runtime {
                        Ok(runtime) => {
                            state.runtime = runtime;
                            state.runtime_confirmed = true;
                        }
                        Err(_) => state.status_error = true,
                    }
                }
                root.notify_right_panel(cx);
            });
            let Some(thread) = local_live else { return };
            loop {
                cx.background_executor().timer(Duration::from_secs(3)).await;
                let active = view.update(cx, |root, _| {
                    root.right_panel.mcp.generation == generation
                        && root.right_panel.mcp.source.as_ref() == Some(&expected_source)
                        && root.mcp_source() == root.right_panel.mcp.source
                }).unwrap_or(false);
                if !active { return; }

                let status_client = client.clone();
                let status_thread = thread.clone();
                let runtime = cx.background_executor().spawn(async move {
                    status_client.mcp_status(&status_thread)
                }).await;
                let _ = view.update(cx, |root, cx| {
                    root.apply_live_mcp_status(&expected_source, generation, runtime, cx);
                });
            }
        }).detach();
    }

    fn reconnect_session_mcp(&mut self, name: String, cx: &mut Context<Self>) {
        let state = &mut self.right_panel.mcp;
        let Some(McpSource::Local { live: Some(thread), .. }) = &state.source else { return };
        if state.reconnecting.is_some() { return; }
        state.reconnecting = Some((name.clone(), McpAction::Reconnect));
        state.error = None;
        let generation = state.generation;
        let thread = thread.clone();
        let client = self.live.client();
        cx.spawn(async move |view, cx| {
            let reconnect = cx.background_executor().spawn(async move {
                client.reconnect_mcp(&thread, &name)
            }).await;
            let _ = view.update(cx, |root, cx| {
                if root.right_panel.mcp.generation != generation || root.mcp_source() != root.right_panel.mcp.source {
                    return;
                }
                let state = &mut root.right_panel.mcp;
                state.reconnecting = None;
                state.error = if let Err(error) = reconnect {
                    Some(format!("MCP を再接続できませんでした（{error}）"))
                } else {
                    None
                };
                root.notify_right_panel(cx);
            });
        }).detach();
        self.notify_right_panel(cx);
    }

    fn login_session_mcp(&mut self, name: String, cx: &mut Context<Self>) {
        let state = &mut self.right_panel.mcp;
        let Some(McpSource::Local { live: Some(thread), .. }) = &state.source else { return };
        if state.reconnecting.is_some() { return; }
        state.reconnecting = Some((name.clone(), McpAction::Login));
        state.error = None;
        let generation = state.generation;
        let thread = thread.clone();
        let client = self.live.client();
        let login_client = client.clone();
        let login_name = name.clone();
        cx.spawn(async move |view, cx| {
            let login = cx.background_executor().spawn(async move {
                login_client.authenticate_mcp(&thread, &login_name)
            }).await;
            let login_error = match login {
                Err(error) => Some(format!("MCP のログインを始められませんでした（{error}）")),
                Ok(Some(url)) => match hisyocode_core::thread_details::browser_url(&url) {
                    Some(url) => hisyocode_core::sys::open_url(&url).err()
                        .map(|error| format!("MCP のログインを始められませんでした（{error}）")),
                    None => Some("MCP のログインを始められませんでした（ログイン URL を開けませんでした）".into()),
                },
                Ok(None) => None,
            };
            let Some(error) = login_error else {
                let current = view.update(cx, |root, cx| {
                    if root.right_panel.mcp.generation != generation
                        || root.mcp_source() != root.right_panel.mcp.source
                    {
                        return false;
                    }
                    root.right_panel.mcp.reconnecting = None;
                    root.notify_right_panel(cx);
                    true
                }).unwrap_or(false);
                if !current { return; }
                return;
            };
            let _ = view.update(cx, |root, cx| {
                if root.right_panel.mcp.generation != generation || root.mcp_source() != root.right_panel.mcp.source {
                    return;
                }
                root.right_panel.mcp.reconnecting = None;
                root.right_panel.mcp.error = Some(error);
                root.notify_right_panel(cx);
            });
        }).detach();
        self.notify_right_panel(cx);
    }

    pub(super) fn render_mcp_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let empty = |message: &str| ui::empty_message(Some(message.to_owned().into()), theme).into_any_element();
        let state = &self.right_panel.mcp;
        let Some(source) = &state.source else { return empty("このセッションの MCP は読めません") };
        if let Some(cli) = &state.cli {
            return match cli {
                Ok(servers) if servers.is_empty() => ui::empty_message(None, theme).into_any_element(),
                Ok(servers) => panel_scroll("session-mcp").gap(theme::SP_1)
                    .children(servers.iter().enumerate().map(|(index, server)| {
                        let detail = [server.source.as_deref(), server.transport.as_deref(), server.target.as_deref()]
                            .into_iter().flatten().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ");
                        let connection = server.connection;
                        render_mcp_row(
                            index,
                            server.name.clone(),
                            (!detail.is_empty()).then_some(detail),
                            connection.map(|connection| connection_dot(connection, theme)),
                            server.status.clone().or_else(|| connection.map(|connection| connection_label(connection).to_owned())).unwrap_or_default(),
                            server.error.clone(),
                            None,
                            theme,
                        )
                    })).into_any_element(),
                Err(error) => empty(error),
            };
        }
        let Some(rows) = &state.rows else { return empty("読み込み中…") };
        let prefs = &self.fill.prefs.mcp;
        let (provider, local) = match source {
            McpSource::Local { provider, .. } => (*provider, true),
            McpSource::Remote { provider, .. } => (*provider, false),
            McpSource::Cli { .. } => return empty("読み込み中…"),
        };
        let mut body = panel_scroll("session-mcp").gap(theme::SP_1);
        if local && provider == Provider::Claude {
            body = body.child(div().flex().items_center().justify_between().gap(theme::SP_2).py_1()
                .text_size(TEXT_SM).child("claude.ai のコネクタ")
                .child(crate::settings::toggle_switch("panel-mcp-connectors", "claude.ai のコネクタ", prefs.claude_ai, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        crate::agent_mcp_settings::save(root, |prefs| prefs.claude_ai = !prefs.claude_ai);
                        cx.notify();
                        root.notify_right_panel(cx);
                    }))));
        }
        if state.status_error {
            body = body.child(ui::error_banner_shell(theme).child("MCP の接続状態を読み込めませんでした"));
        }
        if let Some(error) = &state.error {
            body = body.child(ui::error_banner_shell(theme).child(error.clone()));
        }
        let configured = match rows {
            Ok(rows) => rows.as_slice(),
            Err(_) => {
                body = body.child(ui::error_banner_shell(theme).child("MCP の設定を読み込めませんでした"));
                &[]
            }
        };
        let mut remaining: Vec<_> = if state.runtime_confirmed { state.runtime.iter().collect() } else { Vec::new() };
        let mut display = Vec::new();
        for row in configured {
            let name = row.server.display_name(provider);
            let runtime = if row.state == State::Shadowed {
                None
            } else {
                remaining.iter().position(|live| match &live.server {
                    Some(server) => *server == row.server,
                    None => live.name == name && row.server.source != Source::Plugin
                        && !(provider == Provider::Codex && row.server.source == Source::User
                            && configured.iter().any(|other| other.server.source == Source::Project
                                && other.server.name == name)),
                }).map(|index| remaining.remove(index))
            };
            display.push((Some(&row.server), name, row.state, runtime, row.transport.as_deref(), row.target.as_deref()));
        }
        for live in remaining {
            display.push((live.server.as_ref(), live.name.as_str(), State::On, Some(live), None, None));
        }
        for (index, (server, name, configured_state, runtime, transport, target)) in display.into_iter().enumerate() {
            let toggle = server.filter(|server| local && server.source != Source::Hisyocode)
                .map(|server| (provider, server));
            let row_state = if let Some((provider, server)) = toggle {
                if server.source == Source::ClaudeAi && !prefs.claude_ai {
                    State::ConnectorsOff
                } else if !prefs.enabled(provider, server) {
                    State::Off
                } else if matches!(configured_state, State::Off | State::ConnectorsOff) {
                    State::On
                } else {
                    configured_state
                }
            } else {
                configured_state
            };
            let connection = runtime.and_then(|live| live.connection);
            let label = [state_label(row_state), connection.map(connection_label)]
                .into_iter().flatten().collect::<Vec<_>>().join(" · ");
            let dot = connection.map(|connection| connection_dot(connection, theme));
            let mut controls: Option<Div> = None;
            let action = state.reconnecting.as_ref().filter(|(action_name, _)| action_name == name)
                .map(|(_, action)| *action).or_else(|| mcp_action(connection));
            if let Some(action) = action {
                let name = name.to_owned();
                let button = ui::compact_button(("mcp-reconnect", index),
                    if state.reconnecting.as_ref().is_some_and(|(action_name, _)| action_name == &name) {
                        match action { McpAction::Login => "ログイン中", McpAction::Reconnect => "再接続中" }
                    } else {
                        match action { McpAction::Login => "ログイン", McpAction::Reconnect => "再接続" }
                    },
                    ui::ButtonVariant::Secondary, false, state.reconnecting.is_none(), theme)
                    .debug_selector(|| "mcp-reconnect".into());
                let button = button.when(state.reconnecting.is_none(), |button| {
                    button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        match action {
                            McpAction::Login => root.login_session_mcp(name.clone(), cx),
                            McpAction::Reconnect => root.reconnect_session_mcp(name.clone(), cx),
                        }
                    }))
                });
                controls = Some(controls.unwrap_or_else(|| div().flex().flex_none().items_center().gap(theme::SP_1)).child(button));
            }
            if let Some((provider, server)) = toggle.filter(|(_, server)| server.source != Source::ClaudeAi || prefs.claude_ai) {
                let server = server.clone();
                let toggle = crate::settings::toggle_switch(
                    format!("panel-mcp-{:?}-{}", server.source, server.name), &server.name, prefs.enabled(provider, &server), theme,
                ).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    crate::agent_mcp_settings::save(root, |prefs| {
                        let on = prefs.enabled(provider, &server);
                        prefs.set_enabled(provider, server.clone(), !on);
                    });
                    cx.notify();
                    root.notify_right_panel(cx);
                }));
                controls = Some(controls.unwrap_or_else(|| div().flex().flex_none().items_center().gap(theme::SP_1)).child(toggle));
            }
            let detail = server.map(|server| {
                let source = match server.source {
                    Source::User => "ユーザー",
                    Source::Project => "フォルダ",
                    Source::Plugin => "プラグイン",
                    Source::ClaudeAi => "claude.ai",
                    Source::Hisyocode => "hisyocode",
                };
                [Some(self.label(source)), transport, target].into_iter().flatten().collect::<Vec<_>>().join(" · ")
            });
            body = body.child(render_mcp_row(index, name.to_owned(), detail, dot, label,
                runtime.and_then(|live| live.error.clone()), controls, theme));
        }
        body.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::tests::session;
    use hisyocode_core::{
        agent::McpConnection,
        mcp_selection::{Server, Source, State},
        session::{AgentKind, TurnStatus},
    };

    fn runtime(connection: McpConnection) -> Vec<McpServerStatus> {
        vec![McpServerStatus {
            name: "fixture-mcp".into(),
            connection: Some(connection),
            error: None,
            server: Some(Server { source: Source::Project, name: "fixture-mcp".into() }),
        }]
    }

    fn rows() -> Vec<SessionServer> {
        vec![SessionServer {
            server: Server { source: Source::Project, name: "fixture-mcp".into() },
            state: State::On,
            transport: Some("stdio".into()),
            target: Some("fixture-mcp".into()),
        }]
    }

    #[gpui::test]
    fn mcp_tab_applies_status_updates_only_to_matching_source(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut first = session("mcp-first", "First", TurnStatus::Completed);
            first.agent = AgentKind::Claude;
            let mut second = session("mcp-second", "Second", TurnStatus::Completed);
            second.agent = AgentKind::Claude;
            let mut root = RootView::with_sessions(vec![first, second]);
            root.list.select(0);
            root.show_panel_tab(PanelTab::Mcp);
            root.set_local_mcp_for_test(runtime(McpConnection::NeedsAuth), rows());
            root
        });
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("mcp-reconnect").is_some());

        let (first_source, first_generation) = view.read_with(cx, |root, _| {
            (
                root.right_panel.mcp.source.clone().unwrap(),
                root.right_panel.mcp.generation,
            )
        });
        view.update(cx, |root, cx| {
            root.apply_live_mcp_status(&first_source, first_generation, Err("temporary".into()), cx);
            assert!(!root.right_panel.mcp.runtime_confirmed);
            assert!(root.right_panel.mcp.status_error);
            root.apply_live_mcp_status(
                &first_source,
                first_generation,
                Ok(runtime(McpConnection::Connected)),
                cx,
            );
            assert_eq!(connection_label(root.right_panel.mcp.runtime[0].connection.unwrap()), "接続しました");
            assert!(!root.right_panel.mcp.status_error);
        });

        view.update(cx, |root, cx| {
            root.list.select(1);
            root.sync_session_mcp(cx);
            root.set_local_mcp_for_test(runtime(McpConnection::NeedsAuth), rows());
            root.apply_live_mcp_status(
                &first_source,
                first_generation,
                Ok(runtime(McpConnection::Connected)),
                cx,
            );
            assert_eq!(root.right_panel.mcp.runtime[0].connection, Some(McpConnection::NeedsAuth));
        });
    }
}
