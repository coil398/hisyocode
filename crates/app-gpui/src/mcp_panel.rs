//! 選んだセッションの MCP 設定と接続状態。

use std::{path::PathBuf, time::{Duration, Instant}};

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
    },
    Remote { provider: Provider, thread: RemoteThread },
    Cli {
        provider: String,
        location: Location,
        cwd: Option<PathBuf>,
        selection: Option<String>,
    },
}

#[derive(Default)]
pub(super) struct McpPanel {
    source: Option<McpSource>,
    generation: u64,
    rows: Option<Result<Vec<SessionServer>, String>>,
    runtime: Vec<McpServerStatus>,
    cli: Option<Result<Vec<hisyocode_core::provider_status::CliMcpServer>, String>>,
    reconnecting: Option<String>,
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
                let live = self.live.thread_info(id).filter(|thread| !thread.status.is_exited())
                    .map(|thread| thread.thread_id.clone());
                return Some(McpSource::Local { provider, location, cwd, selection: Some(id.clone()), live });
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
        let client = self.live.client();
        let home = self.refresh_home();
        let remote = match &source {
            McpSource::Remote { thread, .. } => self.panel_remote_agent(thread),
            _ => None,
        };
        cx.spawn(async move |view, cx| {
            let (rows, runtime, cli) = cx.background_executor().spawn(async move {
                match source {
                    McpSource::Local { provider, location, cwd, live, .. } => {
                        let rows = mcp_selection::session_servers(&home, &location, cwd.as_deref(), provider);
                        let runtime = live.map(|thread| client.mcp_status(&thread));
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
                        Ok(runtime) => state.runtime = runtime,
                        Err(_) => state.error = Some("MCP の接続状態を読み込めませんでした".into()),
                    }
                }
                root.notify_right_panel(cx);
            });
        }).detach();
    }

    fn reconnect_session_mcp(&mut self, name: String, cx: &mut Context<Self>) {
        let state = &mut self.right_panel.mcp;
        let Some(McpSource::Local { live: Some(thread), .. }) = &state.source else { return };
        if state.reconnecting.is_some() { return; }
        state.reconnecting = Some(name.clone());
        state.error = None;
        let generation = state.generation;
        let thread = thread.clone();
        let client = self.live.client();
        cx.spawn(async move |view, cx| {
            let (reconnect, runtime) = cx.background_executor().spawn(async move {
                let reconnect = client.reconnect_mcp(&thread, &name);
                let runtime = client.mcp_status(&thread);
                (reconnect, runtime)
            }).await;
            let _ = view.update(cx, |root, cx| {
                if root.right_panel.mcp.generation != generation || root.mcp_source() != root.right_panel.mcp.source {
                    return;
                }
                let state = &mut root.right_panel.mcp;
                state.reconnecting = None;
                state.error = if let Err(error) = reconnect {
                    Some(format!("MCP を再接続できませんでした（{error}）"))
                } else if runtime.is_err() {
                    Some("MCP の接続状態を読み込めませんでした".into())
                } else {
                    None
                };
                if let Ok(runtime) = runtime { state.runtime = runtime; }
                root.notify_right_panel(cx);
            });
        }).detach();
        self.notify_right_panel(cx);
    }

    fn login_session_mcp(&mut self, name: String, cx: &mut Context<Self>) {
        let state = &mut self.right_panel.mcp;
        let Some(McpSource::Local { live: Some(thread), .. }) = &state.source else { return };
        if state.reconnecting.is_some() { return; }
        state.reconnecting = Some(name.clone());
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

                let started = Instant::now();
                loop {
                    if started.elapsed() >= Duration::from_secs(300) { break; }
                    cx.background_executor().timer(Duration::from_secs(2)).await;
                    let active = view.update(cx, |root, _| {
                        root.right_panel.mcp.generation == generation
                            && root.mcp_source() == root.right_panel.mcp.source
                    }).unwrap_or(false);
                    if !active { return; }
                    let status_client = client.clone();
                    let status_thread = match view.update(cx, |root, _| {
                        match &root.right_panel.mcp.source {
                            Some(McpSource::Local { live: Some(thread), .. }) => Some(thread.clone()),
                            _ => None,
                        }
                    }) {
                        Ok(Some(thread)) => thread,
                        _ => return,
                    };
                    let runtime = cx.background_executor().spawn(async move {
                        status_client.mcp_status(&status_thread)
                    }).await;
                    let Ok(runtime) = runtime else { continue };
                    let done = view.update(cx, |root, cx| {
                        if root.right_panel.mcp.generation != generation
                            || root.mcp_source() != root.right_panel.mcp.source
                        {
                            return true;
                        }
                        let done = runtime.iter().find(|server| server.name == name)
                            .and_then(|server| server.connection)
                            .is_some_and(|connection| !matches!(connection, McpConnection::NeedsAuth | McpConnection::Pending));
                        root.right_panel.mcp.runtime = runtime;
                        root.notify_right_panel(cx);
                        done
                    });
                    if !matches!(done, Ok(false)) { return; }
                }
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
        let mut remaining: Vec<_> = state.runtime.iter().collect();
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
            if matches!(connection, Some(McpConnection::Failed | McpConnection::NeedsAuth)) {
                let name = name.to_owned();
                let reconnecting = state.reconnecting.as_ref() == Some(&name);
                let needs_auth = connection == Some(McpConnection::NeedsAuth);
                let button = ui::compact_button(("mcp-reconnect", index),
                    if reconnecting { if needs_auth { "ログイン中" } else { "再接続中" } }
                    else if needs_auth { "ログイン" } else { "再接続" },
                    ui::ButtonVariant::Secondary, false, state.reconnecting.is_none(), theme);
                let button = button.when(state.reconnecting.is_none(), |button| {
                    button.on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        if needs_auth { root.login_session_mcp(name.clone(), cx); }
                        else { root.reconnect_session_mcp(name.clone(), cx); }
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
