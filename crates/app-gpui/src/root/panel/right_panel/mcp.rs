//! 選んだセッションの MCP 設定と接続状態。

use std::{path::PathBuf, time::Duration};

use gpui::{div, prelude::*, rgb, AnyElement, ClickEvent, Context, Div, Task};
use hisyocode_core::{
    agent::{location::Location, McpConnection, McpServerStatus, ThreadId},
    mcp_selection::{self, Provider, SessionServer, Source, State},
};

use super::{panel_scroll, PanelTab, RemoteThread, RootView};
use crate::{
    theme::{self, single_line, Theme, TEXT_SM, TEXT_XS},
    ui,
};

/// どの設定の一覧か。
#[derive(Clone, PartialEq, Eq)]
enum McpSource {
    Local {
        provider: Provider,
        location: Location,
        cwd: Option<PathBuf>,
        account: Option<String>,
        selection: Option<String>,
    },
    Remote { provider: Provider, thread: RemoteThread },
    Cli {
        provider: String,
        location: Location,
        cwd: Option<PathBuf>,
        selection: Option<String>,
    },
}

/// 状態を聞く動作中のプロセス。
#[derive(Clone, PartialEq, Eq)]
struct McpLive {
    thread: ThreadId,
    started_at_ms: u64,
}

/// 最後に取れた値と、そのあと取れなかった理由。
struct Fetched<T> {
    last: Option<T>,
    error: Option<String>,
}

impl<T> Default for Fetched<T> {
    fn default() -> Self {
        Self { last: None, error: None }
    }
}

impl<T: PartialEq> Fetched<T> {
    /// 表示が変わるときに true。
    fn apply(&mut self, result: Result<T, String>) -> bool {
        match result {
            Ok(value) => {
                let changed = self.error.take().is_some() || self.last.as_ref() != Some(&value);
                self.last = Some(value);
                changed
            }
            Err(error) => {
                let changed = self.error.as_ref() != Some(&error);
                self.error = Some(error);
                changed
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum McpAction {
    Login,
    Reconnect,
}

#[derive(Default)]
pub(super) struct McpPanel {
    source: Option<McpSource>,
    live: Option<McpLive>,
    rows: Fetched<Vec<SessionServer>>,
    cli: Fetched<Vec<hisyocode_core::providers::provider_status::CliMcpServer>>,
    runtime: Fetched<Vec<McpServerStatus>>,
    reconnecting: Option<(String, McpAction)>,
    /// ログインを始めたサーバー。
    login: Option<String>,
    error: Option<String>,
    loading: bool,
    /// 一覧の読み込み。None なら次の描画で読み直す。
    load: Option<Task<()>>,
    /// 接続状態の取得。None なら次の描画ですぐ取りに行く。
    poll: Option<Task<()>>,
}

impl McpPanel {
    #[cfg(test)]
    pub(super) fn rows(&self) -> &[SessionServer] {
        self.rows.last.as_deref().unwrap_or(&[])
    }

    fn status_interval(&self) -> Duration {
        let settling = self.runtime.error.is_some() || self.runtime.last.iter().flatten().any(|server| {
            server.connection == Some(McpConnection::Pending)
                || server.connection == Some(McpConnection::NeedsAuth) && self.login.as_ref() == Some(&server.name)
        });
        Duration::from_secs(if settling { 3 } else { 30 })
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
    source: Option<String>,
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
            .child(div().flex().items_center().gap(theme::SP_2).min_w_0()
                .child(single_line(name).min_w_0().text_size(TEXT_SM).text_color(rgb(theme.fg[0])))
                .when_some(source, |line, source| line.child(div().debug_selector(|| "mcp-source".into())
                    .flex_shrink_0().text_size(TEXT_XS).text_color(rgb(theme.fg[1])).child(source))))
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
    pub(super) fn set_cli_mcp_for_test(&mut self, servers: Vec<hisyocode_core::providers::provider_status::CliMcpServer>) {
        self.right_panel.mcp = McpPanel { source: self.mcp_target().map(|(source, _)| source), ..Default::default() };
        let state = &mut self.right_panel.mcp;
        state.cli.last = Some(servers);
        state.load = Some(Task::ready(()));
    }

    fn mcp_target(&self) -> Option<(McpSource, Option<McpLive>)> {
        if self.panel_tab() != Some(PanelTab::Mcp) || self.displaying_hermes() {
            return None;
        }
        if let Some(session) = self.panel_session() {
            let id = &session.id.0;
            let kind = session.agent.runtime_name();
            if let Some(remote) = self.panel_remote_thread() {
                return Provider::for_id(kind).map(|provider| (McpSource::Remote { provider, thread: remote }, None));
            }
            let location = self.live.session_location(session);
            let cwd = session.cwd.clone();
            if let Some(provider) = Provider::for_id(kind) {
                let live = self.live.thread_info(id).filter(|thread| !thread.status.is_exited())
                    .map(|thread| McpLive { thread: thread.thread_id.clone(), started_at_ms: thread.started_at_ms });
                return Some((McpSource::Local {
                    provider, location, cwd, account: self.thread_account_profile(session).map(str::to_owned),
                    selection: Some(id.clone()),
                }, live));
            }
            if matches!(kind, "opencode" | "devin" | "cursor" | "agy" | "antigravity" | "grok" | "deepseek") {
                return Some((McpSource::Cli { provider: kind.into(), location, cwd, selection: Some(id.clone()) }, None));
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
                return Some((McpSource::Cli { provider: provider_name.into(), location, cwd, selection: None }, None));
            }
            return None;
        };
        Some((McpSource::Local {
            provider,
            location,
            cwd,
            account: self.new_thread.account_profile.clone(),
            selection: None,
        }, None))
    }

    pub(super) fn sync_session_mcp(&mut self, cx: &mut Context<Self>) {
        let target = self.mcp_target();
        let state = &mut self.right_panel.mcp;
        let Some((source, live)) = target else {
            // 一覧は残し、読み込みだけ止める。
            state.load = None;
            state.loading = false;
            state.poll = None;
            return;
        };
        if state.source.as_ref() != Some(&source) {
            *state = McpPanel { source: Some(source.clone()), ..Default::default() };
        }
        if state.live != live {
            if live.is_none() {
                state.runtime.last = None;
            }
            state.runtime.error = None;
            state.reconnecting = None;
            state.login = None;
            state.error = None;
            state.poll = None;
            state.live = live.clone();
        }
        if state.load.is_none() {
            state.loading = true;
            let load = self.load_session_mcp(source, cx);
            self.right_panel.mcp.load = Some(load);
        }
        if let (Some(live), None) = (live, &self.right_panel.mcp.poll) {
            self.right_panel.mcp.poll = Some(self.poll_mcp_status(live.thread, cx));
        }
    }

    /// 表示中の一覧を残したまま読み直す。
    pub(crate) fn reload_session_mcp(&mut self, cx: &mut Context<Self>) {
        self.right_panel.mcp.load = None;
        self.notify_right_panel(cx);
    }

    fn load_session_mcp(&self, source: McpSource, cx: &mut Context<Self>) -> Task<()> {
        let home = self.refresh_home();
        let remote = match &source {
            McpSource::Remote { thread, .. } => self.panel_remote_agent(thread),
            _ => None,
        };
        cx.spawn(async move |view, cx| {
            let (rows, cli) = cx.background_executor().spawn(async move {
                match source {
                    McpSource::Local { provider, location, cwd, account, .. } => {
                        (Some(mcp_selection::session_servers(&home, &location, cwd.as_deref(), provider, account.as_deref())), None)
                    }
                    McpSource::Remote { thread, .. } => {
                        (Some(remote.ok_or_else(|| "他の PC の MCP を読み込めませんでした".to_owned())
                            .and_then(|agent| agent.session_mcp(&thread.thread))), None)
                    }
                    McpSource::Cli { provider, location, cwd, .. } => {
                        (None, Some(hisyocode_core::providers::provider_status::mcp_list(&location, &provider, cwd.as_deref())))
                    }
                }
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel.mcp;
                state.loading = false;
                if let Some(rows) = rows { state.rows.apply(rows); }
                if let Some(cli) = cli { state.cli.apply(cli); }
                root.notify_right_panel(cx);
            });
        })
    }

    fn poll_mcp_status(&self, thread: ThreadId, cx: &mut Context<Self>) -> Task<()> {
        let client = self.live.client();
        cx.spawn(async move |view, cx| loop {
            let (client, thread) = (client.clone(), thread.clone());
            let result = cx.background_executor().spawn(async move { client.mcp_status(&thread) }).await;
            let Ok(interval) = view.update(cx, |root, cx| {
                if root.right_panel.mcp.runtime.apply(result) {
                    root.notify_right_panel(cx);
                }
                root.right_panel.mcp.status_interval()
            }) else { return };
            cx.background_executor().timer(interval).await;
        })
    }

    fn start_mcp_action(&mut self, name: String, action: McpAction, cx: &mut Context<Self>) {
        let state = &mut self.right_panel.mcp;
        let Some(live) = state.live.clone() else { return };
        if state.reconnecting.is_some() { return; }
        state.reconnecting = Some((name.clone(), action));
        state.login = (action == McpAction::Login).then(|| name.clone());
        state.error = None;
        let source = state.source.clone();
        let thread = live.thread.clone();
        let client = self.live.client();
        cx.spawn(async move |view, cx| {
            let error = cx.background_executor().spawn(async move {
                match action {
                    McpAction::Reconnect => client.reconnect_mcp(&thread, &name)
                        .map_err(|error| format!("MCP を再接続できませんでした（{error}）")),
                    McpAction::Login => client.authenticate_mcp(&thread, &name).and_then(|url| {
                        let Some(url) = url else { return Ok(()) };
                        let url = hisyocode_core::session::thread_details::browser_url(&url)
                            .ok_or("ログイン URL を開けませんでした")?;
                        hisyocode_core::sys::open_url(&url)
                    }).map_err(|error| format!("MCP のログインを始められませんでした（{error}）")),
                }
            }).await.err();
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel.mcp;
                if state.source != source || state.live.as_ref() != Some(&live) { return; }
                state.reconnecting = None;
                state.error = error;
                state.poll = None;
                root.notify_right_panel(cx);
            });
        }).detach();
        self.notify_right_panel(cx);
    }

    pub(super) fn render_mcp_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let empty = |message: &str| ui::empty_message(Some(message.to_owned().into()), theme).into_any_element();
        let state = &self.right_panel.mcp;
        if self.mcp_target().is_none() { return empty("このセッションの MCP は読めません") }
        let (provider, local) = match &state.source {
            Some(McpSource::Local { provider, .. }) => (*provider, true),
            Some(McpSource::Remote { provider, .. }) => (*provider, false),
            Some(McpSource::Cli { .. }) => return self.render_cli_mcp(theme, cx),
            None => return empty("読み込み中…"),
        };
        if state.rows.last.is_none() && state.rows.error.is_none() { return empty("読み込み中…") }
        let prefs = &self.fill.prefs.mcp;
        let mut body = panel_scroll("session-mcp").gap(theme::SP_1);
        if local && provider == Provider::Claude {
            body = body.child(div().flex().items_center().justify_between().gap(theme::SP_2).py_1()
                .text_size(TEXT_SM).child("claude.ai のコネクタ")
                .child(crate::settings::toggle_switch("panel-mcp-connectors", "claude.ai のコネクタ", prefs.claude_ai, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        crate::settings::agent_mcp_settings::save(root, |prefs| prefs.claude_ai = !prefs.claude_ai);
                        cx.notify();
                        root.notify_right_panel(cx);
                    }))));
        }
        if let Some(error) = &state.runtime.error {
            body = body.child(ui::error_banner_shell(theme)
                .child(format!("MCP の接続状態を読み込めませんでした（{error}）")));
        }
        let runtime = state.runtime.last.as_deref().unwrap_or(&[]);
        if let Some(error) = &state.error {
            body = body.child(ui::error_banner_shell(theme).child(error.clone()));
        }
        if state.rows.error.is_some() {
            body = body.child(ui::error_banner_shell(theme).child("MCP の設定を読み込めませんでした"));
        }
        let configured = state.rows.last.as_deref().unwrap_or(&[]);
        let mut remaining: Vec<_> = runtime.iter().collect();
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
                        root.start_mcp_action(name.clone(), action, cx);
                    }))
                });
                controls = Some(controls.unwrap_or_else(|| div().flex().flex_none().items_center().gap(theme::SP_1)).child(button));
            }
            if let Some((provider, server)) = toggle.filter(|(_, server)| server.source != Source::ClaudeAi || prefs.claude_ai) {
                let server = server.clone();
                let toggle = crate::settings::toggle_switch(
                    format!("panel-mcp-{:?}-{}", server.source, server.name), &server.name, prefs.enabled(provider, &server), theme,
                ).on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    crate::settings::agent_mcp_settings::save(root, |prefs| {
                        let on = prefs.enabled(provider, &server);
                        prefs.set_enabled(provider, server.clone(), !on);
                    });
                    cx.notify();
                    root.notify_right_panel(cx);
                }));
                controls = Some(controls.unwrap_or_else(|| div().flex().flex_none().items_center().gap(theme::SP_1)).child(toggle));
            }
            let source = server.map(|server| {
                self.label(match server.source {
                    Source::User => "ユーザー",
                    Source::Project => "フォルダ",
                    Source::Plugin => "プラグイン",
                    Source::ClaudeAi => "claude.ai",
                    Source::Hisyocode => "アプリが追加",
                }).to_owned()
            });
            let detail = [transport, target].into_iter().flatten().collect::<Vec<_>>().join(" · ");
            body = body.child(render_mcp_row(index, name.to_owned(), source, (!detail.is_empty()).then_some(detail), dot, label,
                runtime.and_then(|live| live.error.clone()), controls, theme));
        }
        body.into_any_element()
    }

    fn render_cli_mcp(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.right_panel.mcp;
        let cli = &state.cli;
        if cli.last.is_none() && cli.error.is_none() {
            return ui::empty_message(Some("読み込み中…".into()), theme).into_any_element();
        }
        panel_scroll("session-mcp").gap(theme::SP_1)
            .child(div().flex().flex_shrink_0().justify_end().child(
                ui::compact_button("mcp-refresh", if state.loading { "更新中" } else { "更新" },
                    ui::ButtonVariant::Ghost, false, !state.loading, theme)
                    .debug_selector(|| "mcp-refresh".into())
                    .when(!state.loading, |button| button.on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.reload_session_mcp(cx);
                    })))))
            .when_some(cli.error.clone(), |body, error| body.child(ui::error_banner_shell(theme).child(error)))
            .children(cli.last.iter().flatten().enumerate().map(|(index, server)| {
                let detail = [server.transport.as_deref(), server.target.as_deref()]
                    .into_iter().flatten().filter(|part| !part.is_empty()).collect::<Vec<_>>().join(" · ");
                let connection = server.connection;
                render_mcp_row(
                    index,
                    server.name.clone(),
                    server.source.clone().filter(|source| !source.is_empty()),
                    (!detail.is_empty()).then_some(detail),
                    connection.map(|connection| connection_dot(connection, theme)),
                    server.status.clone().or_else(|| connection.map(|connection| connection_label(connection).to_owned())).unwrap_or_default(),
                    server.error.clone(),
                    None,
                    theme,
                )
            })).into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::tests::session;
    use crate::live::AgentClient as _;
    use hisyocode_core::{
        agent::{Adapter, AgentError, AgentEvent, ApprovalDecision, Availability, Capabilities, FakeAdapter, FakeScript,
            Live, McpConnection, ProviderId, StartParams},
        mcp_selection::{Server, Source},
        session::{AgentKind, PermissionMode, TurnStatus},
    };
    use std::sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex};

    fn runtime(connection: McpConnection) -> Vec<McpServerStatus> {
        vec![McpServerStatus {
            name: "fixture-mcp".into(),
            connection: Some(connection),
            error: None,
            server: Some(Server { source: Source::Project, name: "fixture-mcp".into() }),
        }]
    }

    /// MCP の状態を聞かれた回数を数え、決めた答えを返すエージェント。
    struct StatusAdapter {
        inner: FakeAdapter,
        calls: Arc<AtomicUsize>,
        answer: Arc<Mutex<Result<McpConnection, String>>>,
    }

    impl Adapter for StatusAdapter {
        fn id(&self) -> ProviderId { ProviderId("claude".into()) }
        fn capabilities(&self) -> Capabilities { self.inner.capabilities() }
        fn probe(&self) -> Availability { self.inner.probe() }
        fn start(&self, params: StartParams, events: std::sync::mpsc::Sender<AgentEvent>) -> Result<Box<dyn Live>, AgentError> {
            self.inner.start(params, events).map(|live| {
                Box::new(StatusLive(live, self.calls.clone(), self.answer.clone())) as _
            })
        }
    }

    struct StatusLive(Box<dyn Live>, Arc<AtomicUsize>, Arc<Mutex<Result<McpConnection, String>>>);

    impl Live for StatusLive {
        fn native_session_id(&self) -> Option<String> { self.0.native_session_id() }
        fn send(&self, text: &str) -> Result<(), AgentError> { self.0.send(text) }
        fn steer(&self, text: &str) -> Result<(), AgentError> { self.0.steer(text) }
        fn interrupt(&self) -> Result<(), AgentError> { self.0.interrupt() }
        fn respond(&self, id: &str, decision: ApprovalDecision) -> Result<(), AgentError> { self.0.respond(id, decision) }
        fn stop(&self) -> Result<(), AgentError> { self.0.stop() }
        fn reconnect_mcp(&self, _name: &str) -> Result<(), AgentError> { Ok(()) }
        fn mcp_status(&self) -> Result<Vec<McpServerStatus>, AgentError> {
            self.1.fetch_add(1, Ordering::SeqCst);
            self.2.lock().unwrap().clone().map(runtime).map_err(|message| AgentError::Io { message })
        }
    }

    struct Panel {
        _project: tempfile::TempDir,
        calls: Arc<AtomicUsize>,
        answer: Arc<Mutex<Result<McpConnection, String>>>,
    }

    /// 動作中の会話で MCP タブを開いた画面。
    fn live_root() -> (RootView, Panel) {
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(".mcp.json"), r#"{"mcpServers":{"fixture-mcp":{"command":"fixture-mcp"}}}"#).unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let answer = Arc::new(Mutex::new(Ok(McpConnection::Connected)));
        let agent = crate::live::LocalAgent::new(vec![Arc::new(StatusAdapter {
            inner: FakeAdapter::new(FakeScript::new("native")), calls: calls.clone(), answer: answer.clone(),
        })]);
        let id = agent.start(&ProviderId("claude".into()), StartParams {
            project: None, side_session: false, account_profile: None, cwd: project.path().to_owned(),
            location: Location::Native, additional_folders: Vec::new(), model: None, effort: None,
            permission_mode: PermissionMode::Supervised, initial_prompt: None, resume_native_id: None,
            service_tier: None, fork_from_native_id: None,
        }).unwrap();
        let mut live = session(&id.0, "Live", TurnStatus::Completed);
        let mut other = session("mcp-other", "Other", TurnStatus::Completed);
        for session in [&mut live, &mut other] {
            session.agent = AgentKind::Claude;
            session.cwd = Some(project.path().to_owned());
        }
        let mut root = RootView::with_sessions(vec![live, other]);
        root.live = crate::live::LivePanel::new(Box::new(agent));
        root.list.select(0);
        root.show_panel_tab(PanelTab::Mcp);
        (root, Panel { _project: project, calls, answer })
    }

    fn connection(root: &RootView) -> Option<McpConnection> {
        root.right_panel.mcp.runtime.last.as_ref().and_then(|servers| servers[0].connection)
    }

    #[gpui::test]
    fn mcp_list_and_status_arrive_separately(cx: &mut gpui::TestAppContext) {
        let (root, _panel) = live_root();
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| root.sync_session_mcp(cx));
        let arrived = |cx: &mut gpui::TestAppContext| view.read_with(cx, |root, _| {
            (!root.right_panel.mcp.rows().is_empty(), connection(root).is_some())
        });
        while arrived(cx) == (false, false) {
            assert!(cx.executor().tick(), "nothing was read");
        }
        assert_ne!(arrived(cx), (true, true));
        cx.run_until_parked();
        assert_eq!(arrived(cx), (true, true));
    }

    #[gpui::test]
    fn mcp_status_failure_keeps_the_last_status(cx: &mut gpui::TestAppContext) {
        let (root, panel) = live_root();
        *panel.answer.lock().unwrap() = Ok(McpConnection::NeedsAuth);
        let (view, cx) = cx.add_window_view(|_, _| root);
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(720.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        *panel.answer.lock().unwrap() = Err("temporary".into());
        cx.executor().advance_clock(Duration::from_secs(30));
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.read_with(cx, |root, _| {
            assert_eq!(connection(root), Some(McpConnection::NeedsAuth));
            assert!(root.right_panel.mcp.runtime.error.as_ref().unwrap().contains("temporary"));
        });
        assert!(cx.debug_bounds("mcp-reconnect").is_some());

        *panel.answer.lock().unwrap() = Ok(McpConnection::Connected);
        cx.executor().advance_clock(Duration::from_secs(3));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            assert_eq!(connection(root), Some(McpConnection::Connected));
            assert_eq!(root.right_panel.mcp.runtime.error, None);
        });
    }

    #[gpui::test]
    fn mcp_rows_stay_while_the_conversation_is_the_same(cx: &mut gpui::TestAppContext) {
        let (root, panel) = live_root();
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| root.sync_session_mcp(cx));
        cx.run_until_parked();
        let calls = || panel.calls.load(Ordering::SeqCst);
        assert_eq!(calls(), 1);

        // 起動し直すと、一覧を残して接続状態だけ取り直す。
        view.update(cx, |root, cx| {
            root.live.threads[0].started_at_ms += 1;
            root.sync_session_mcp(cx);
            assert!(!root.right_panel.mcp.rows().is_empty());
        });
        cx.run_until_parked();
        assert_eq!(calls(), 2);

        // 休止中は動作中の状態を出さない。
        let threads = view.update(cx, |root, cx| {
            let threads = std::mem::take(&mut root.live.threads);
            root.sync_session_mcp(cx);
            assert!(!root.right_panel.mcp.rows().is_empty());
            assert_eq!(connection(root), None);
            threads
        });
        view.update(cx, |root, cx| {
            root.live.threads = threads;
            root.sync_session_mcp(cx);
        });
        cx.run_until_parked();
        assert_eq!(calls(), 3);

        // ほかのタブの間は取りに行かず、戻ると前の一覧がすぐ出る。
        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Files);
            root.sync_session_mcp(cx);
        });
        cx.executor().advance_clock(Duration::from_secs(120));
        cx.run_until_parked();
        assert_eq!(calls(), 3);
        view.update(cx, |root, cx| {
            root.show_panel_tab(PanelTab::Mcp);
            root.sync_session_mcp(cx);
            assert!(!root.right_panel.mcp.rows().is_empty());
            assert!(connection(root).is_some());
        });

        view.update(cx, |root, cx| {
            root.list.select(1);
            root.sync_session_mcp(cx);
            assert!(root.right_panel.mcp.rows().is_empty());
            assert_eq!(connection(root), None);
        });
    }

    #[gpui::test]
    fn mcp_status_is_read_less_often_once_settled(cx: &mut gpui::TestAppContext) {
        let (root, panel) = live_root();
        *panel.answer.lock().unwrap() = Ok(McpConnection::Pending);
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| root.sync_session_mcp(cx));
        cx.run_until_parked();
        let calls = || panel.calls.load(Ordering::SeqCst);
        let wait = |cx: &mut gpui::TestAppContext, seconds| {
            cx.executor().advance_clock(Duration::from_secs(seconds));
            cx.run_until_parked();
            calls()
        };
        assert_eq!(calls(), 1);
        *panel.answer.lock().unwrap() = Ok(McpConnection::Failed);
        assert_eq!(wait(cx, 3), 2);
        assert_eq!(wait(cx, 27), 2);
        assert_eq!(wait(cx, 3), 3);

        // 再接続のあとはすぐ読み直す。
        view.update(cx, |root, cx| root.start_mcp_action("fixture-mcp".into(), McpAction::Reconnect, cx));
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert!(root.right_panel.mcp.reconnecting.is_none());
            root.sync_session_mcp(cx);
        });
        assert_eq!(wait(cx, 0), 4);

        // ログインはブラウザで終えるので、認証待ちの間は短い間隔に戻す。
        *panel.answer.lock().unwrap() = Ok(McpConnection::NeedsAuth);
        assert_eq!(wait(cx, 30), 5);
        assert_eq!(wait(cx, 3), 5);
        view.update(cx, |root, _| {
            root.right_panel.mcp.login = Some("fixture-mcp".into());
            assert_eq!(root.right_panel.mcp.status_interval(), Duration::from_secs(3));
        });
    }

    #[gpui::test]
    fn a_saved_mcp_server_appears_in_the_open_mcp_tab(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let project = tempfile::tempdir().unwrap();
        std::fs::write(project.path().join(".mcp.json"), r#"{"mcpServers":{"before":{"command":"before-mcp"}}}"#).unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut claude = session("claude", "Claude", TurnStatus::Completed);
            claude.agent = AgentKind::Claude;
            claude.cwd = Some(project.path().to_owned());
            let mut root = RootView::with_sessions(vec![claude]);
            root.list.select(0);
            root.refresh.home = Some(home.path().to_owned());
            root.settings.agent_mcp.home = Some(home.path().to_owned());
            root.show_panel_tab(PanelTab::Mcp);
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| {
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            cx.run_until_parked();
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        };
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(990.)));
        draw(cx);
        assert!(cx.debug_bounds("panel-mcp-Project-before").is_some());
        assert!(cx.debug_bounds("panel-mcp-User-fixture").is_none());

        view.update(cx, |root, _| assert!(root.dispatch("mcp.add").is_ok()));
        for (field, text) in [("mcp-field-Name", "fixture"), ("mcp-field-Command", "printf")] {
            draw(cx);
            let point = cx.debug_bounds(field).unwrap().center();
            cx.simulate_click(point, gpui::Modifiers::default());
            view.update(cx, |root, _| root.type_text(text));
        }
        draw(cx);
        let save = cx.debug_bounds("agent-mcp-save").unwrap().center();
        cx.simulate_click(save, gpui::Modifiers::default());
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            root.settings.open = false;
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("panel-mcp-User-fixture").is_some());
    }
}
