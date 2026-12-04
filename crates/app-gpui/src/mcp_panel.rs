//! 選んだセッションが読み込む MCP サーバーの一覧。

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui::{div, prelude::*, rgb, AnyElement, Context};
use hisyocode_core::{
    agent::location::Location,
    mcp_selection::{self, Provider, SessionServer, Source, State},
    session::AgentKind,
};

use super::{panel_scroll, prompt_heading, PanelTab, RootView};
use crate::{
    theme::{self, font_mono, single_line, Theme, TEXT_XS},
    ui,
};

#[derive(Clone, PartialEq, Eq)]
pub(super) struct McpSource {
    provider: Provider,
    location: Location,
    cwd: Option<PathBuf>,
}

#[derive(Default)]
pub(super) struct McpPanel {
    source: Option<McpSource>,
    checked_at: Option<Instant>,
    reading: bool,
    rows: Option<Result<Vec<SessionServer>, String>>,
}

impl McpPanel {
    #[cfg(test)]
    pub(super) fn rows(&self) -> &[SessionServer] {
        self.rows.as_ref().and_then(|rows| rows.as_ref().ok()).map_or(&[], Vec::as_slice)
    }
}

fn provider_for(agent: &AgentKind) -> Option<Provider> {
    match agent {
        AgentKind::Claude => Some(Provider::Claude),
        AgentKind::Codex => Some(Provider::Codex),
        _ => None,
    }
}

fn source_label(source: Source) -> &'static str {
    match source {
        Source::User => "ユーザー",
        Source::Project => "プロジェクト",
        Source::Plugin => "プラグイン",
        Source::ClaudeAi => "claude.ai",
        Source::Hisyocode => "hisyocode",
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

impl RootView {
    fn mcp_source(&self) -> Option<McpSource> {
        if self.panel_tab() != Some(PanelTab::Mcp) || self.terminal_remote()
            || self.composer_remote().is_some()
            || self.displaying_hermes()
        {
            return None;
        }
        if let Some(session) = self.panel_session() {
            return Some(McpSource {
                provider: provider_for(&session.agent)?,
                location: self.live.session_location(session),
                cwd: session.cwd.clone(),
            });
        }
        if self.displaying_web_plugin() {
            return None;
        }
        let cwd = self.current_workspace().map(|workspace| workspace.folder.as_str())
            .unwrap_or_else(|| self.new_thread.cwd.trim());
        let provider = match self.composer_provider()?.as_str() {
            "claude" => Provider::Claude,
            "codex" => Provider::Codex,
            _ => return None,
        };
        Some(McpSource {
            provider,
            location: self.composer_location(),
            cwd: (!cwd.is_empty()).then(|| PathBuf::from(cwd)),
        })
    }

    pub(super) fn sync_session_mcp(&mut self, cx: &mut Context<Self>) {
        let source = self.mcp_source();
        let state = &mut self.right_panel.mcp;
        if state.source != source {
            state.source = source.clone();
            state.checked_at = None;
            state.rows = None;
        }
        // Settings changes and edited config files show up on the next check.
        if state.reading || state.checked_at.is_some_and(|at| at.elapsed() < Duration::from_secs(3)) {
            return;
        }
        let Some(source) = source else { return };
        state.reading = true;
        cx.spawn(async move |view, cx| {
            let query = source.clone();
            let rows = cx.background_executor().spawn(async move {
                let home = hisyocode_core::sys::home_dir();
                mcp_selection::session_servers(&home, &query.location, query.cwd.as_deref(), query.provider)
            }).await;
            let _ = view.update(cx, |root, cx| {
                let current = root.mcp_source();
                let state = &mut root.right_panel.mcp;
                state.reading = false;
                if current.as_ref() != Some(&source) {
                    root.sync_session_mcp(cx);
                    return;
                }
                state.checked_at = Some(Instant::now());
                if state.rows.as_ref() != Some(&rows) {
                    state.rows = Some(rows);
                    root.notify_right_panel(cx);
                }
            });
        }).detach();
    }

    pub(super) fn render_mcp_tab(&self, theme: Theme, _cx: &mut Context<Self>) -> AnyElement {
        let empty = |message: &str| ui::empty_message(Some(message.to_owned().into()), theme).into_any_element();
        let state = &self.right_panel.mcp;
        if state.source.is_none() {
            return empty("このセッションの MCP は読めません");
        }
        let rows = match &state.rows {
            None => return empty("読み込み中…"),
            Some(Err(error)) => return empty(error),
            Some(Ok(rows)) if rows.is_empty() => return ui::empty_message(None, theme).into_any_element(),
            Some(Ok(rows)) => rows,
        };
        let mut body = panel_scroll("session-mcp").gap(theme::SP_1);
        let active = rows.iter().filter(|row| row.state == State::On).count();
        body = body.child(prompt_heading("mcp-heading", format!("読み込む MCP {active} / {}", rows.len()), theme));
        for (index, row) in rows.iter().enumerate() {
            let on = row.state == State::On;
            let mut badges = div().flex().flex_wrap().gap(theme::SP_1)
                .child(ui::kbd_badge(source_label(row.server.source), theme));
            if let Some(transport) = &row.transport {
                badges = badges.child(ui::kbd_badge(transport.clone(), theme));
            }
            if let Some(label) = state_label(row.state) {
                badges = badges.child(ui::kbd_badge(label, theme));
            }
            body = body.child(
                div()
                    .id(("mcp-server", index))
                    .debug_selector(|| "mcp-server".into())
                    .flex()
                    .flex_col()
                    .flex_shrink_0()
                    .min_w_0()
                    .gap(theme::SP_1)
                    .px_2()
                    .py_1()
                    .when(!on, |row| row.opacity(0.6))
                    .child(
                        single_line(row.server.name.clone())
                            .font_family(font_mono())
                            .text_size(TEXT_XS)
                            .text_color(rgb(theme.fg[0])),
                    )
                    .when_some(row.target.clone(), |row, target| {
                        row.child(
                            single_line(target)
                                .font_family(font_mono())
                                .text_size(TEXT_XS)
                                .text_color(rgb(theme.fg[1])),
                        )
                    })
                    .child(badges),
            );
        }
        body.into_any_element()
    }
}
