use super::{button, disclosure_icon, dispatch_icon_button, input_field, Focus, InputField, RootView, Theme};
use crate::ui::{icon_button, ButtonVariant, Icon};
use gpui::prelude::*;
use gpui::{div, px, rgb, AnyElement, ClickEvent, Context, SharedString};
use hisyocode_core::agent::{ApprovalKind, ApprovalRequest};
use hisyocode_core::hermes::{
    self, Action, Capabilities, Client, Config, Detail, SessionRow, Status, Update,
};
use hisyocode_core::session::Session;

#[derive(Default)]
pub(crate) struct HermesPanel {
    config: Config,
    client: Option<Client>,
    status: Option<Status>,
    caps: Capabilities,
    rows: Vec<SessionRow>,
    detail: Option<Detail>,
    transcript: Option<Session>,
    pub(super) selected: Option<String>,
    pub(crate) editing: Option<InputField>,
    pub(super) host: String,
    pub(super) profile: String,
    expanded: bool,
    pub(crate) collapsed: bool,
    sending: bool,
    creating: bool,
    approval: Option<ApprovalRequest>,
    pub(super) approval_answer_pending: bool,
    answers: Vec<String>,
}

impl HermesPanel {
    pub(super) fn new() -> Self {
        Self {
            host: Config::default().host,
            ..Self::default()
        }
    }

    pub(super) fn enabled(&self) -> bool {
        self.config.enabled
    }

    fn configure(&mut self, config: Config) {
        self.client = None;
        self.status = config.enabled.then_some(Status::Connecting);
        self.host = config.host.clone();
        self.profile = config.profile.clone();
        self.client = config.enabled.then(|| Client::start(config.clone()));
        self.config = config;
        self.rows.clear();
        self.selected = None;
        self.clear_detail();
        self.caps = Capabilities::default();
        self.expanded = false;
        self.sending = false;
        self.creating = false;
    }

    pub(super) fn stop(&mut self) {
        self.client = None;
    }

    fn clear_detail(&mut self) {
        self.detail = None;
        self.transcript = None;
        self.approval = None;
        self.approval_answer_pending = false;
        self.answers.clear();
    }

    fn label(&self) -> String {
        self.status
            .as_ref()
            .map_or_else(|| "オフ".into(), Status::label)
    }

    fn row(&self, id: &str) -> Option<&SessionRow> {
        self.rows.iter().find(|row| row.id == id)
    }

    fn action(&self, action: Action) -> Result<(), String> {
        if !matches!(&self.status, Some(Status::Connected(_))) {
            return Err(self.label());
        }
        self.client
            .as_ref()
            .ok_or("Hermes に未接続")?
            .send(action)
    }

    pub(super) fn title(&self, id: &str) -> &str {
        self.row(id).map_or("Hermes", |row| row.title.as_str())
    }

    pub(super) fn transcript(&self) -> Option<&Session> {
        self.transcript.as_ref()
    }

    pub(super) fn can_interrupt(&self) -> bool {
        self.caps.interrupt && matches!(self.status, Some(Status::Connected(_)))
    }

    fn refresh_detail(&mut self) {
        self.transcript = self
            .detail
            .as_ref()
            .map(|detail| detail.session(self.row(&detail.id)));
        self.approval = self
            .detail
            .as_ref()
            .and_then(|detail| detail.prompts.first())
            .map(|prompt| {
                let question = if let Some(question) = prompt.questions.get(self.answers.len()) {
                    let mut text = question.title.clone();
                    if prompt.questions.len() > 1 {
                        text = format!(
                            "{} / {} {text}",
                            self.answers.len() + 1,
                            prompt.questions.len()
                        );
                    }
                    if !question.choices.is_empty() {
                        text.push_str(&format!(
                            "
{}",
                            question.choices.join(" / ")
                        ));
                    }
                    text
                } else {
                    prompt.title.clone()
                };
                ApprovalRequest {
                    id: prompt.id.clone(),
                    turn_id: String::new(),
                    item_id: None,
                    kind: if prompt.clarify {
                        ApprovalKind::UserInput {
                            prompt: question,
                            questions: Vec::new(),
                        }
                    } else {
                        ApprovalKind::Command {
                            command: question,
                            cwd: String::new(),
                        }
                    },
                    detail: prompt.detail.clone(),
                }
            });
    }

    pub(super) fn approval(&self) -> Option<&ApprovalRequest> {
        self.approval
            .as_ref()
            .filter(|_| matches!(self.status, Some(Status::Connected(_))))
    }

    pub(super) fn prompt_choices(&self) -> Option<&[String]> {
        self.detail
            .as_ref()?
            .prompts
            .first()
            .map(|prompt| prompt.choices.as_slice())
    }

    pub(super) fn prompt_count(&self) -> usize {
        self.detail
            .as_ref()
            .map_or(0, |detail| detail.prompts.len())
    }

    pub(super) fn can_compose(&self) -> bool {
        self.caps.submit
            || matches!(
                self.approval().map(|request| &request.kind),
                Some(ApprovalKind::UserInput { .. })
            )
    }
}

impl RootView {
    pub(super) fn start_hermes(&mut self, home: &std::path::Path, cx: &mut Context<Self>) {
        self.hermes.configure(Config::load(home));
        cx.on_app_quit(|root, _| {
            root.hermes.stop();
            async {}
        })
        .detach();
    }

    pub(crate) fn displaying_hermes(&self) -> bool {
        !self.new_thread.open && self.hermes.selected.is_some()
    }

    pub(super) fn toggle_hermes(&mut self) -> Result<(), String> {
        if self.hermes.enabled() {
            let next = Config {
                enabled: false,
                ..self.hermes.config.clone()
            };
            self.apply_hermes_config(next)
        } else {
            self.save_hermes(true)
        }
    }

    pub(super) fn save_hermes(&mut self, enabled: bool) -> Result<(), String> {
        let next = Config {
            enabled,
            host: self.hermes.host.trim().to_owned(),
            profile: self.hermes.profile.trim().to_owned(),
        };
        self.apply_hermes_config(next)
    }

    fn apply_hermes_config(&mut self, next: Config) -> Result<(), String> {
        let home = self
            .term_base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir);
        let enabled = next.enabled;
        next.save(&home)?;
        self.hermes.editing = None;
        self.hermes.configure(next);
        if enabled {
            self.mark_hermes_connected_visible();
        }
        Ok(())
    }

    pub(super) fn leave_hermes(&mut self) {
        if self.hermes.selected.take().is_none() {
            return;
        }
        self.hermes.clear_detail();
        if let Some(client) = &self.hermes.client {
            let _ = client.send(Action::Close);
        }
    }

    fn select_hermes(&mut self, id: String, request: bool) -> Result<(), String> {
        if request {
            // A disconnected listing still identifies which conversation to reopen.
            self.hermes
                .client
                .as_ref()
                .ok_or("Hermes に未接続")?
                .send(Action::Open(id.clone()))?;
        }
        if self.hermes.selected.as_ref() != Some(&id) {
            self.hermes.clear_detail();
        }
        self.cancel_queue_edit();
        self.leave_plugin();
        if self.new_thread.open {
            self.close_new_thread();
        }
        self.hermes.selected = Some(id);
        self.remote_selected = None;
        self.list.selected = None;
        self.live.selected_thread = None;
        self.marked.clear();
        self.find.close();
        self.close_file_view();
        self.composer_menu = None;
        self.thread_actions_open = false;
        self.focus_composer();
        self.reset_tool_expansion_for_thread();
        Ok(())
    }

    pub(super) fn drive_hermes(&mut self, cx: &mut Context<Self>) {
        let updates: Vec<_> = self
            .hermes
            .client
            .as_ref()
            .map_or_else(Vec::new, |client| client.updates().collect());
        if updates.is_empty() {
            return;
        }
        let mut refresh_detail = false;
        for update in updates {
            match update {
                Update::Status(status) => {
                    if matches!(status, Status::Failed(_)) {
                        self.hermes.sending = false;
                        self.hermes.creating = false;
                        self.hermes.approval_answer_pending = false;
                    }
                    self.hermes.status = Some(status);
                }
                Update::Capabilities(caps) => self.hermes.caps = caps,
                Update::Sessions(rows) => {
                    self.hermes.rows = rows;
                    refresh_detail = true;
                }
                Update::Detail(detail) if self.hermes.selected.as_ref() == Some(&detail.id) => {
                    let old = self
                        .hermes
                        .detail
                        .as_ref()
                        .and_then(|d| d.prompts.first())
                        .map(|p| &p.id);
                    if old != detail.prompts.first().map(|p| &p.id) {
                        self.hermes.approval_answer_pending = false;
                        self.hermes.answers.clear();
                    }
                    self.hermes.detail = Some(detail);
                    refresh_detail = true;
                }
                Update::Detail(_) => {}
                Update::Created(id) => {
                    self.hermes.creating = false;
                    self.last_error = self.select_hermes(id, false).err();
                }
                Update::Accepted { session, text } => {
                    self.hermes.sending = false;
                    if self.hermes.selected.as_ref() == Some(&session)
                        && self.composer.prompt_text() == text
                    {
                        self.composer.set_draft("");
                        self.fill.announce(hisyocode_core::announce::sent());
                        self.sync_announce();
                    }
                }
                Update::Error(reason) => {
                    self.hermes.sending = false;
                    self.hermes.creating = false;
                    self.hermes.approval_answer_pending = false;
                    self.last_error = Some(reason);
                }
            }
        }
        if refresh_detail {
            self.hermes.refresh_detail();
        }
        cx.notify();
    }

    pub(super) fn send_hermes(&mut self) -> Result<(), String> {
        let session = self
            .hermes
            .selected
            .clone()
            .ok_or("Hermes のセッションを選ぶ")?;
        if self.hermes.sending || !self.hermes.caps.submit {
            return Err("Hermes に送れない".into());
        }
        if !self.composer.attachments.is_empty() {
            return Err("Hermes はテキストのみ".into());
        }
        let text = self.composer.prompt_text();
        if text.trim().is_empty() {
            return Err("空".into());
        }
        self.hermes.action(Action::Submit { session, text })?;
        self.hermes.sending = true;
        Ok(())
    }

    pub(super) fn interrupt_hermes(&self) -> Result<(), String> {
        let id = self
            .hermes
            .selected
            .clone()
            .filter(|_| self.hermes.caps.interrupt)
            .ok_or("この Hermes では中断できない")?;
        self.hermes.action(Action::Interrupt(id))
    }

    pub(super) fn respond_hermes(&mut self, answer: String) -> Result<(), String> {
        if self.hermes.approval_answer_pending {
            return Ok(());
        }
        let session = self
            .hermes
            .selected
            .clone()
            .ok_or("Hermes のセッションを選ぶ")?;
        let request = self.hermes.approval().ok_or("回答待ちがない")?;
        let id = request.id.clone();
        let clarify = matches!(request.kind, ApprovalKind::UserInput { .. });
        let mut answers = self.hermes.answers.clone();
        answers.push(answer.clone());
        if clarify
            && self
                .hermes
                .detail
                .as_ref()
                .and_then(|detail| detail.prompts.first())
                .is_some_and(|prompt| answers.len() < prompt.questions.len())
        {
            self.hermes.answers = answers;
            if !answer.is_empty() {
                self.composer.set_draft("");
            }
            self.hermes.refresh_detail();
            return Ok(());
        }
        self.hermes.action(Action::Respond {
            session,
            id,
            answers,
        })?;
        if clarify && !answer.is_empty() {
            self.composer.set_draft("");
        }
        self.hermes.approval_answer_pending = true;
        Ok(())
    }

    pub(crate) fn render_hermes_settings(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let editing = self.hermes.editing;
        let input = |field,
                     id: &'static str,
                     label: &'static str,
                     value: &str,
                     placeholder: &'static str,
                     cx: &mut Context<Self>| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .min_w_0()
                .child(
                    div()
                        .text_color(rgb(theme.fg[1]))
                        .text_size(crate::theme::TEXT_XS)
                        .child(label),
                )
                .child(
                    div()
                        .id(id)
                        .debug_selector(move || id.into())
                        .w_full()
                        .min_w_0()
                        .h(crate::theme::CONTROL_H)
                        .flex()
                        .items_center()
                        .px_2()
                        .bg(rgb(theme.card))
                        .rounded(crate::theme::R_SM)
                        .border_1()
                        .cursor_text()
                        .border_color(rgb(if editing == Some(field) {
                            theme.ring
                        } else {
                            theme.line_strong
                        }))
                        .child(div().flex_1().min_w_0().child(input_field(
                            &self.text_input,
                            field,
                            value,
                            placeholder,
                            cx,
                        )))
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(move |root, _, window, cx| {
                                root.settings.search_focused = false;
                                root.settings.focused_filter = None;
                                root.plugins.settings_editing = None;
                                root.hermes.editing = Some(field);
                                root.focus = Focus::Settings;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            }),
                        ),
                )
        };
        let enabled = self.hermes.enabled();
        let dirty = self.hermes.host != self.hermes.config.host
            || self.hermes.profile != self.hermes.config.profile;
        div()
            .id("settings-row-hermes")
            .debug_selector(|| "settings-row-hermes".into())
            .flex()
            .flex_col()
            .gap_2()
            .p_3()
            .my_1()
            .bg(rgb(theme.card))
            .rounded(crate::theme::R_MD)
            .border_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .children(crate::ui::provider_logo("hermes", px(14.)))
                                    .child("Hermes をつなぐ"),
                            )
                            .child(
                                div()
                                    .id("hermes-status")
                                    .debug_selector(|| "hermes-status".into())
                                    .text_size(crate::theme::TEXT_XS)
                                    .child(self.hermes.label()),
                            ),
                    )
                    .child(crate::settings::toggle(
                        cx,
                        "hermes-toggle",
                        "Hermes をつなぐ",
                        enabled,
                        theme,
                        "hermes.toggle",
                    )),
            )
            .child(
                div()
                    .flex()
                    .gap_3()
                    .w_full()
                    .child(div().flex_1().min_w_0().child(input(
                        InputField::HermesHost,
                        "hermes-host",
                        "SSH ホスト",
                        &self.hermes.host,
                        "hermes",
                        cx,
                    )))
                    .child(div().flex_1().min_w_0().child(input(
                        InputField::HermesProfile,
                        "hermes-profile",
                        "プロファイル（任意）",
                        &self.hermes.profile,
                        "SSH 先の既定",
                        cx,
                    ))),
            )
            .when(dirty, |panel| {
                panel.child(div().flex().justify_end().child(button(
                    cx,
                    "hermes-save",
                    "保存",
                    theme.accent,
                    theme.on_accent,
                    "hermes.save",
                )))
            })
            .child({
                let hidden = self.is_plugin_hidden("hermes");
                div()
                    .flex()
                    .flex_wrap()
                    .gap_2()
                    .when(enabled, |row| {
                        row.child(
                            crate::settings::control_button(
                                "plugin-hide-hermes",
                                if hidden { "サイドバーに出す" } else { "サイドバーから隠す" },
                                false,
                                theme,
                            )
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.last_error = root.toggle_plugin_hidden("hermes").err();
                                cx.notify();
                            })),
                        )
                    })
                    .child(
                        crate::settings::control_button(
                            "plugin-mcp-hermes",
                            "MCP 共有",
                            false,
                            theme,
                        )
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.last_error = root.open_plugin_mcp("hermes").err();
                            cx.notify();
                        })),
                    )
            })
            .into_any_element()
    }

    pub(super) fn render_hermes_group(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let (visible, collapsed) = hermes::sidebar_rows(&self.hermes.rows);
        let open = !self.hermes.collapsed;
        div()
            .id("hermes-group")
            .debug_selector(|| "hermes-group".into())
            .flex().flex_col().w_full().flex_shrink_0()
            .child(div().id("hermes-group-header").group("hermes-header")
                .flex().items_center().gap_1().min_w_0().px_1()
                .child(div().id("hermes-group-name").flex().flex_1().min_w_0()
                    .items_center().gap_1().px_1().py_1().cursor_pointer()
                    .rounded(crate::theme::R_SM).hover(|style| style.bg(rgb(theme.bg[2])))
                    .child(disclosure_icon(open, theme))
                    .child("Hermes")
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.last_error = root.toggle_hermes_collapsed().err();
                        cx.notify();
                    })))
                .when(self.hermes.caps.create && !self.hermes.creating, |row| {
                    row.child(icon_button("hermes-new", Icon::Plus, "Hermes で新規スレッド",
                            ButtonVariant::Ghost, false, true, theme)
                        .debug_selector(|| "hermes-new".into()).size(px(22.)).invisible()
                        .group_hover("hermes-header", |style| style.visible())
                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                            root.last_error = root.dispatch("hermes.create").err();
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })))
                })
                .child(div().px_1().text_size(crate::theme::TEXT_MICRO)
                    .text_color(rgb(theme.fg[1])).child(self.hermes.rows.len().to_string())))
            .when(open, |group| group
            .when(
                !matches!(self.hermes.status, Some(Status::Connected(_))),
                |group| {
                    group.child(
                        div()
                            .px_2()
                            .pb_1()
                            .text_size(crate::theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .child(crate::theme::single_line(self.hermes.label())),
                    )
                },
            )
            .when(
                visible.is_empty() && matches!(self.hermes.status, Some(Status::Connected(_))),
                |group| {
                    group.child(
                        div()
                            .px_2()
                            .text_color(rgb(theme.fg[1]))
                            .child("セッションなし"),
                    )
                },
            )
            .children(
                visible
                    .into_iter()
                    .map(|row| self.render_hermes_row(row, theme, cx)),
            )
            .when(!collapsed.is_empty(), |group| {
                group
                    .child(
                        div()
                            .id("hermes-more")
                            .debug_selector(|| "hermes-more".into())
                            .cursor_pointer()
                            .px_2()
                            .py_1()
                            .text_size(crate::theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .hover(|style| style.text_color(rgb(theme.fg[0])))
                            .child(format!(
                                "{} ほか {} 件",
                                if self.hermes.expanded { "▾" } else { "›" },
                                collapsed.len()
                            ))
                            .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                root.hermes.expanded = !root.hermes.expanded;
                                cx.notify();
                            })),
                    )
                    .when(self.hermes.expanded, |group| {
                        group.children(
                            collapsed
                                .into_iter()
                                .map(|row| self.render_hermes_row(row, theme, cx)),
                        )
                    })
            })
            )
            .into_any_element()
    }

    fn render_hermes_row(
        &self,
        row: &SessionRow,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let id = row.id.clone();
        let selected = self.hermes.selected.as_ref() == Some(&id);
        let tone = if row.waiting {
            crate::session_list::RowStatus::pending(1, 0)
                .unwrap_or(crate::session_list::RowStatus::Completed)
        } else if row.running {
            crate::session_list::RowStatus::Running
        } else {
            crate::session_list::RowStatus::Completed
        };
        let activity = self.hermes.transcript().filter(|session| session.id.0 == id)
            .and_then(crate::session_list::session_activity)
            .map(|activity| activity.label(true))
            .or_else(|| row.tool_activity.clone());
        div()
            .id(SharedString::from(format!("hermes-row-{id}")))
            .flex()
            .flex_col()
            .gap_1()
            .w_full()
            .min_w_0()
            .px_2()
            .py_1()
            .rounded(crate::theme::R_SM)
            .cursor_pointer()
            .when(selected, |row| row.bg(rgb(theme.bg[2])))
            .hover(|style| style.bg(rgb(theme.bg[2])))
            .child(crate::theme::single_line(RootView::one_line(
                &row.title, 120,
            )))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .w_full()
                    .min_w_0()
                    .text_size(crate::theme::TEXT_XS)
                    .text_color(rgb(theme.fg[1]))
                    .child(crate::theme::dot(theme.status_bar(tone.tone())))
                    .children(crate::ui::provider_logo("hermes", px(14.)))
                    .child(crate::theme::single_line(activity.unwrap_or_else(|| format!(
                        "{} · {} · {}",
                        row.source_label(),
                        row.status_label(),
                        activity_label(row.activity)
                    )))),
            )
            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                root.last_error = root.select_hermes(id.clone(), true).err();
                cx.notify();
            }))
            .into_any_element()
    }

    pub(super) fn render_hermes_header(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = &self.hermes.selected else {
            return div().into_any_element();
        };
        let row = self.hermes.row(id);
        div()
            .id("hermes-thread-header")
            .h(crate::theme::TOPBAR_H)
            .flex()
            .items_center()
            .w_full()
            .min_w_0()
            .gap_2()
            .px(crate::theme::SP_4)
            .flex_shrink_0()
            .border_b_1()
            .border_color(rgb(theme.line))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(crate::theme::single_line(self.hermes.title(id).to_owned())),
            )
            .child(
                div()
                    .text_color(rgb(theme.fg[1]))
                    .text_size(crate::theme::TEXT_XS)
                    .child(match (&self.hermes.status, row) {
                        (Some(Status::Connected(_)), Some(row)) => {
                            format!("Hermes · {} · {}", row.source_label(), row.status_label())
                        }
                        _ => self.hermes.label(),
                    }),
            )
            .when(
                self.progress_turn().is_none() && self.hermes.can_interrupt()
                    && row.is_some_and(|row| row.running || row.waiting),
                |bar| {
                    bar.child(dispatch_icon_button(
                        cx,
                        "hermes-interrupt",
                        Icon::Square,
                        "中断",
                        "thread.interrupt",
                        theme,
                    ))
                },
            )
            .into_any_element()
    }

    pub(super) fn render_hermes_transcript(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let Some(id) = &self.hermes.selected else {
            return div().into_any_element();
        };
        let Some(session) = &self.hermes.transcript else {
            let label = match &self.hermes.status {
                Some(Status::Connected(_)) if self.hermes.caps.transcript => "読み込み中…".into(),
                Some(Status::Connected(_)) => "この Hermes では履歴を表示できない".into(),
                _ => self.hermes.label(),
            };
            return div()
                .text_color(rgb(theme.fg[1]))
                .child(label)
                .into_any_element();
        };
        let id = id.clone();
        div()
            .flex()
            .flex_col()
            .w_full()
            .min_w_0()
            .gap_3()
            .when(
                self.hermes
                    .detail
                    .as_ref()
                    .is_some_and(|detail| detail.older.is_some())
                    && self.hermes.caps.transcript,
                |body| {
                    body.child(
                        div()
                            .id("hermes-older")
                            .cursor_pointer()
                            .text_color(rgb(theme.accent))
                            .child("前の発言を読む")
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.detail_follow.keep_offset();
                                root.last_error =
                                    root.hermes.action(Action::Older(id.clone())).err();
                                cx.notify();
                            })),
                    )
                },
            )
            .when(session.turns.is_empty(), |body| {
                body.child(div().text_color(rgb(theme.fg[1])).child(
                    if self.hermes.caps.transcript {
                        "発言なし"
                    } else {
                        "この Hermes では履歴を表示できない"
                    },
                ))
            })
            .child(crate::session_list::session_detail(
                session,
                &[],
                self.expand_all_tools,
                None,
                None,
                &self.expanded_tools,
                &self.work_log_expansion,
                &self.expanded_reasoning,
                &self.markdown_cache,
                cx,
            ))
            .into_any_element()
    }

    pub(super) fn render_hermes_composer_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let theme = Theme::current();
        let answering = matches!(
            self.hermes.approval().map(|request| &request.kind),
            Some(ApprovalKind::UserInput { .. })
        );
        div()
            .flex()
            .w_full()
            .justify_end()
            .when(
                !answering && self.hermes.caps.submit && !self.hermes.sending,
                |bar| {
                    bar.child(icon_button("hermes-send", Icon::ArrowUp, "送信",
                        ButtonVariant::Primary, false, true, theme)
                        .debug_selector(|| "hermes-send".into())
                        .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                            let _ = root.dispatch("composer.send");
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        })))
                },
            )
            .when(self.hermes.sending, |bar| {
                bar.child(div().text_color(rgb(theme.fg[1])).child("送信中…"))
            })
            .into_any_element()
    }

    pub(super) fn create_hermes(&mut self) -> Result<(), String> {
        if !self.hermes.caps.create || self.hermes.creating {
            return Ok(());
        }
        self.hermes.action(Action::Create)?;
        self.hermes.creating = true;
        Ok(())
    }
}

fn activity_label(at: u64) -> String {
    if at == 0 {
        return "時刻不明".into();
    }
    let minutes = crate::sidebar::now_ms().saturating_sub(at) / 60_000;
    match minutes {
        0 => "たった今".into(),
        1..=59 => format!("{minutes}分前"),
        60..=1439 => format!("{}時間前", minutes / 60),
        _ => format!("{}日前", minutes / 1440),
    }
}
