use super::*;

pub(in crate::root) mod questions;

impl RootView {
    pub(super) fn has_open_approval(&self) -> bool {
        if self.new_thread.open {
            return false;
        }
        if self.displaying_web_plugin() { return false; }
        if self.displaying_hermes() { return self.hermes.approval().is_some(); }
        if self.remote_selected.is_some() {
            return self.remote_approvals().next().is_some();
        }
        self.local_approvals().next().is_some()
    }

    pub(super) fn local_approval_thread(&self) -> Option<ThreadId> {
        self.list.selected_session().and_then(|session| self.live.find_thread(self.active_switch_thread_id(session)))
    }

    pub(super) fn local_approvals(&self) -> impl Iterator<Item = &(ThreadId, ApprovalRequest)> {
        let thread = self.local_approval_thread();
        self.live.pending.iter().filter(move |(owner, request)| {
            Some(owner) == thread.as_ref() && !self.approval_hidden(&ThreadKey(owner.0.clone()), &request.id)
        })
    }

    pub(super) fn decide_current_approval(&mut self, action: &str) -> Result<(), String> {
        let _span = ui_diagnostics::span("approval.answer");
        if self.displaying_web_plugin() {
            return Err("承認の要求がありません".into());
        }
        if action == "deny" && self.composer_secret() {
            self.clear_secret_input();
        }
        if self.displaying_hermes() {
            if matches!(self.hermes.approval().map(|request| &request.kind), Some(ApprovalKind::UserInput { .. })) {
                return if action == "deny" { self.respond_hermes(String::new()) } else { self.answer_user_input() };
            }
            return self.respond_hermes(if action == "allow" { "once" } else { action }.into());
        }
        let decision = match action {
            "allow" | "once" => ApprovalDecision::Accept,
            "always" => ApprovalDecision::AcceptForSession,
            _ => ApprovalDecision::Decline,
        };
        let accepted = matches!(decision, ApprovalDecision::Accept | ApprovalDecision::AcceptForSession);
        if let Some((remote, thread)) = self.selected_remote() {
            let approval = self.remote_approvals().next().ok_or("承認の要求がありません")?;
            if matches!(&approval.kind, ApprovalKind::UserInput { .. }) && action != "deny" {
                return self.answer_user_input();
            }
            let approval_id = approval.id.clone();
            let agent = remote.agent();
            let thread = thread.clone();
            let key = remote.key(&thread);
            let end_plan = (accepted && hisyocode_core::session::plan_doc::is_exit_plan(approval)).then(|| key.clone());
            return self.submit_approval(key, approval_id, None, end_plan, None, move |id| agent.approve(&thread, id, decision));
        }
        if !self.desktop_services {
            self.live.refresh();
        }
        let pending = self.local_approvals().next().cloned();
        if let Some((thread_id, request)) = pending {
            if matches!(&request.kind, hisyocode_core::agent::ApprovalKind::UserInput { .. })
                && action != "deny"
            {
                return self.answer_user_input();
            }
            let end_plan = if accepted && hisyocode_core::session::plan_doc::is_exit_plan(&request) {
                self.selected_key()
            } else { None };
            if self.desktop_services {
                let client = self.live.client();
                return self.submit_approval(ThreadKey(thread_id.0.clone()), request.id, None, end_plan, None, move |id| {
                    client.approve(&thread_id, id, decision)
                });
            }
            self.live.approve(&thread_id, &request.id, decision)?;
            if let Some(key) = end_plan {
                self.set_thread_plan_mode(&key, false)?;
            }
            return Ok(());
        }
        if self.list.selected.is_none() {
            return Err("未選択".into());
        }
        Err("承認の要求ではありません".into())
    }

    pub(super) fn remote_approvals(&self) -> impl Iterator<Item = &ApprovalRequest> {
        self.selected_remote().into_iter().flat_map(move |(remote, selected)| {
            let key = remote.key(selected);
            remote.panel.pending.iter().filter_map(move |(thread, request)| {
                (thread == selected && !self.approval_hidden(&key, &request.id)).then_some(request)
            })
        })
    }

    pub(super) fn approval_hidden(&self, key: &ThreadKey, id: &str) -> bool {
        self.approval_answers.contains_key(&(key.clone(), id.to_owned()))
    }

    pub(super) fn submit_approval(
        &mut self, key: ThreadKey, id: String, sent: Option<(String, bool)>,
        end_plan: Option<ThreadKey>, notify_key: Option<ThreadKey>,
        answer: impl FnOnce(&str) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let selected = self.displayed_key();
        let approval = (key, id);
        self.approval_answers.insert(approval.clone(), false);
        self.local_jobs.push(("approval.submit", Box::new(move || {
            let result = answer(&approval.1);
            Ok(Box::new(move |root| {
                if let Err(error) = result {
                    root.approval_answers.remove(&approval);
                    return root.thread_failed(notify_key.or(Some(approval.0)), error);
                }
                root.input_answers.remove(&approval);
                root.input_choices.remove(&approval);
                root.approval_answers.insert(approval, true);
                if let Some((draft, typed)) = sent {
                    if root.displayed_key() == selected && root.composer.draft == draft {
                        root.clear_answered_input(typed);
                    } else if typed && root.displayed_key() != selected {
                        if let Some(key) = selected { root.clear_conversation_draft(&key, &draft, None); }
                    }
                }
                if let Some(key) = end_plan {
                    if let Err(error) = root.set_thread_plan_mode(&key, false) {
                        return root.thread_failed(notify_key.or(Some(key)), error);
                    }
                }
                Ok(())
            }))
        })));
        Ok(())
    }

    pub(super) fn prune_approval_answers(&mut self) {
        let mut answers = std::mem::take(&mut self.input_answers);
        let mut choices = std::mem::take(&mut self.input_choices);
        let open = |(key, id): &(ThreadKey, String)| {
            self.live.pending.iter().any(|(thread, request)| thread.0 == key.0 && request.id == *id)
                || self.remotes.iter().any(|remote| remote.panel.pending.iter()
                    .any(|(thread, request)| remote.key(thread) == *key && request.id == *id))
        };
        answers.retain(|target, _| open(target));
        choices.retain(|target, _| open(target));
        self.input_answers = answers;
        self.input_choices = choices;
        self.approval_answers.retain(|(key, id), completed| {
            !*completed || self.live.pending.iter().any(|(thread, request)| thread.0 == key.0 && request.id == *id)
                || self.remotes.iter().any(|remote| remote.panel.pending.iter()
                    .any(|(thread, request)| remote.key(thread) == *key && request.id == *id))
        });
    }
}

pub(super) fn action_summary(out: &hisyocode_core::project::project_actions::ActionOutput) -> String {
    let first = out
        .stdout
        .lines()
        .chain(out.stderr.lines())
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let state = if out.status == 0 { "成功" } else { "失敗" };
    if first.is_empty() {
        format!("アクション {}: {state}（終了 {}）", out.id, out.status)
    } else {
        format!("アクション {}: {state}（終了 {}） {first}", out.id, out.status)
    }
}

impl RootView {
    pub(super) fn approval_review_thread(&self) -> Option<&str> {
        if self.remote_selected.is_some() || self.pending_provider_switch().is_some() {
            return None;
        }
        let session = self.active_switch_session(self.list.selected_session()?);
        (session.agent == hisyocode_core::session::AgentKind::Codex).then(|| {
            self.live.thread_info(&session.id.0).and_then(|info| info.native_session_id.as_deref())
                .unwrap_or(&session.id.0)
        })
    }

    pub(crate) fn retry_approval_review(
        &mut self, review: hisyocode_core::session::ApprovalReview,
    ) -> Result<(), String> {
        if !review.can_retry() || self.approval_review_thread() != Some(review.thread_id.as_str()) {
            return Err("この操作の再審査を頼めませんでした".into());
        }
        let session = self.list.selected_session().ok_or("スレッドを選んでください")?;
        let running = self.local_thread_state(Some(session))
            .filter(|(_, status)| !status.is_exited()).map(|(thread, _)| thread);
        let session = self.active_switch_session(session);
        let permission = self.session_permission(session);
        let session = session_list::session_metadata(session);
        let home = self.refresh_home();
        let options = self.composer_turn_options();
        let client = self.live.client();
        self.serial_command("approval.retryReview", move || {
            let thread = match running {
                Some(thread) => thread,
                None => LivePanel::resume_session_in(client.as_ref(), &home, &session, &options, permission)?,
            };
            client.retry_approval_review(&thread, &review)
                .map_err(|error| format!("再審査を頼めませんでした（{error}）"))
        }, |root, result| {
            result?;
            root.fill.note(hisyocode_core::i18n::ui_label(root.fill.prefs.language, "再審査を頼みました"));
            if !root.desktop_services { root.live.refresh(); }
            Ok(())
        })
    }

    pub(super) fn localized_approval_button_label(&self, label: &str) -> String {
        let (caption, shortcut) = split_button_shortcut(label);
        let caption = match caption {
            "今回だけ許可" => self.label("今回だけ許可"),
            "このセッションで許可" => self.label("このセッションで許可"),
            "拒否" => self.label("拒否"),
            _ => caption,
        };
        shortcut.map_or_else(|| caption.to_string(), |key| format!("{caption}  {key}"))
    }

    pub(super) fn render_approval_dock(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        let (request, count) = if self.displaying_hermes() {
            (self.hermes.approval(), self.hermes.prompt_count())
        } else if self.remote_selected.is_some() {
            (self.remote_approvals().next(), self.remote_approvals().count())
        } else {
            (self.local_approvals().next().map(|(_, request)| request), self.local_approvals().count())
        };
        let full_command = request.and_then(|request| match &request.kind {
            ApprovalKind::Command { command, .. } => Some(command.as_str()),
            _ => None,
        });
        // 今の質問の選択肢。（依頼 ID, 質問の番号, 複数選択, 選んだ番号, 選択肢）。
        let mut question_options = None;
        let live = request.map(|request| {
            let kind = match &request.kind {
                hisyocode_core::agent::ApprovalKind::Command { command, .. } => {
                    format!("{}  {}", self.label("実行コマンド"), approval_command_label(command))
                },
                hisyocode_core::agent::ApprovalKind::FileChange { summary, .. } => format!("{}  {summary}", self.label("ファイル")),
                hisyocode_core::agent::ApprovalKind::Permissions { summary } => format!("{}  {summary}", self.label("権限")),
                ApprovalKind::UserInput { prompt, .. } if self.displaying_hermes() => format!("{}  {prompt}", self.label("入力")),
                ApprovalKind::UserInput { questions, prompt } => {
                    let key = self.selected_remote().map(|(remote, thread)| remote.key(thread))
                        .or_else(|| self.local_approvals().next().map(|(owner, _)| ThreadKey(owner.0.clone())));
                    let target = key.map(|key| (key, request.id.clone()));
                    let index = target.as_ref().and_then(|target| self.input_answers.get(target)).map_or(0, BTreeMap::len);
                    if let Some(question) = questions.get(index) {
                        let chosen = target.as_ref().and_then(|target| self.input_choices.get(target))
                            .filter(|(at, _)| *at == index).map(|(_, chosen)| chosen.clone()).unwrap_or_default();
                        question_options = (!question.options.is_empty()).then(|| (
                            request.id.clone(), index, question.multi_select, chosen, &question.options[..],
                        ));
                        let progress = if questions.len() > 1 { format!("{}/{}  ", index + 1, questions.len()) } else { String::new() };
                        format!("{progress}{}  {}", question.header, question.question)
                    } else { prompt.clone() }
                }
                hisyocode_core::agent::ApprovalKind::Other { summary } => summary.clone(),
            };
            (kind, matches!(request.kind, ApprovalKind::UserInput { .. }), count)
        });
        let Some((body, is_input, total)) = live else {
            return div().id("approval-dock-empty").into_any();
        };
        let rest = total.saturating_sub(1);
        let mut dock = div()
            .id("approval-dock")
            .debug_selector(|| "approval-dock".into())
            .mb_2()
            .flex()
            .flex_col()
            .gap_2()
            .w_full().min_w_0().flex_shrink_0()
            .px(crate::theme::SP_3)
            .py(crate::theme::SP_3)
            .rounded(crate::theme::R_LG)
            .bg(rgb(theme.card))
            .border_1()
            .border_color(rgb(theme.warn))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .text_color(rgb(theme.fg[0]))
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child(icon(Icon::ShieldAlert, crate::theme::SP_4, theme.warn))
                    .child(if is_input { self.label("質問").to_owned() } else if rest > 0 {
                        i18n::approval_remaining(self.fill.prefs.language, rest)
                    } else { self.label("承認").to_owned() }),
            )
            .child(
                div().id("approval-body").min_w_0().w_full().max_h(px(88.))
                    .overflow_y_scroll().px_3().py_2().rounded(crate::theme::R_SM)
                    .border_1().border_color(rgb(theme.line))
                    .bg(rgb(theme.log))
                    .font_family(crate::theme::font_mono())
                    .text_size(crate::theme::TEXT_XS)
                    .when_some(full_command, |body, command| body.tooltip(crate::theme::tooltip(command.to_owned())))
                    .child(session_list::stacked_text(&body, theme, None)),
            );
        let reason = request.and_then(|request| request.reason.as_deref());
        let diff = request.and_then(|request| request.diff.as_deref());
        if let Some(reason) = reason {
            dock = dock.child(div().id("approval-reason").min_w_0().w_full().px_1()
                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                .child(SharedString::from(reason.to_owned())));
        }
        if let Some(diff) = diff {
            dock = dock.child(div().id("approval-diff").debug_selector(|| "approval-diff".into())
                .min_w_0().w_full().max_h(px(220.)).overflow_y_scroll().rounded(crate::theme::R_SM)
                .border_1().border_color(rgb(theme.line)).bg(rgb(theme.log))
                .font_family(crate::theme::font_mono()).text_size(crate::theme::TEXT_XS)
                .child(crate::ui::HorizontalScroll::new("approval-diff-lines", theme).content(
                    div().flex().flex_col().children(diff.lines().map(|line| {
                    let mark = line.chars().next();
                    div().px_2().whitespace_nowrap()
                        .when(mark == Some('+'), |row| row.bg(Theme::mix(theme.success, theme.card, 13)))
                        .when(mark == Some('-'), |row| row.bg(Theme::mix(theme.danger, theme.card, 13)))
                        .when(line.starts_with("@@"), |row| row.text_color(rgb(theme.fg[1])))
                        .child(SharedString::from(line.to_owned()))
                })))));
        }
        if let Some((approval_id, question, _, chosen, options)) = question_options {
            dock = dock.child(div().flex().flex_col()
                .children(options.iter().enumerate().map(|(index, option)| {
                    let approval_id = approval_id.clone();
                    crate::ui::choice_row(("question-option", index), option.label.clone(), option.description.clone(),
                        chosen.contains(&index), theme)
                        .debug_selector(move || format!("question-option-{index}"))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.last_error = root.choose_input_option(&approval_id, question, index).err();
                            cx.notify();
                        }))
                })));
        }
        let approval_target = self.conversation_approval_target();
        let mut approval_button = |id, label: &str, fill, text, command| {
            approval_action_button(cx, id, label, fill, text, command, approval_target.clone())
        };
        let actions = div().flex().flex_wrap().flex_shrink_0().justify_end().gap_1();
        let hermes_choices = self.displaying_hermes().then(|| self.hermes.prompt_choices()).flatten();
        let choice = |name: &str| hermes_choices.is_none_or(|choices| choices.iter().any(|choice| choice == name));
        dock = dock.child(if self.displaying_hermes() && self.hermes.approval_answer_pending {
            actions
        } else if is_input {
            actions
                .child(approval_button("approval-skip", self.label("スキップ"), 0, theme.danger, "approval.deny"))
                .child(approval_button("approval-send", self.label("送信"), theme.accent, theme.on_accent, "approval.answer"))
        } else {
            let always_label = if self.displaying_hermes() && choice("session") {
                self.label("常に許可").to_string()
            } else {
                self.localized_approval_button_label(&keys::approval_always_label())
            };
            actions
                .when(choice("deny"), |actions| actions.child(approval_button("approval-deny", &self.localized_approval_button_label(&keys::approval_deny_label()), 0, theme.danger, "approval.deny")))
                .when(self.displaying_hermes() && choice("session"), |actions| actions.child(
                    approval_button("hermes-approval-session", self.label("このセッションで許可"), 0, theme.fg[0], "hermes.approvalSession")))
                .when(choice("always"), |actions| actions.child(approval_button("approval-always",
                    &always_label, 0, theme.fg[0], "approval.always")))
                .when(choice("once"), |actions| actions.child(approval_button("approval-allow",
                    &self.localized_approval_button_label(&keys::approval_allow_label()), theme.accent, theme.on_accent, "approval.allow")))
        });
        crate::ui::surface_motion("approval-dock-motion", dock,
            crate::theme::MOTION_BASE, crate::theme::MOTION_SHIFT).into_any_element()
    }

    pub(super) fn one_line(text: &str, max: usize) -> String {
        let flat: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
        let chars: Vec<char> = flat.chars().collect();
        if chars.len() <= max {
            return flat;
        }
        let mut out: String = chars[..max].iter().collect();
        out.push('…');
        out
    }
}

pub(super) fn approval_action_button(
    cx: &mut Context<RootView>,
    id: &'static str,
    label: &str,
    fill: u32,
    text: u32,
    command: &'static str,
    target: Option<conversation_windows::ApprovalTarget>,
) -> impl IntoElement {
    let theme = Theme::current();
    let (caption, shortcut) = split_button_shortcut(label);
    let bg_color = if fill != 0 { fill } else { theme.card };
    let border_color = if fill != 0 {
        fill
    } else if text == theme.danger {
        crate::theme::mix_u32(theme.danger, theme.line, 55)
    } else {
        theme.line
    };
    let hover_fill = if fill == 0 {
        theme.bg[2]
    } else {
        crate::theme::mix_u32(text, fill, 14)
    };
    div()
        .id(id)
        .debug_selector(|| id.into())
        .h(crate::theme::CONTROL_H)
        .px(crate::theme::SP_3)
        .rounded(crate::theme::R_SM)
        .border_1()
        .border_color(rgb(border_color))
        .bg(rgb(bg_color))
        .flex()
        .flex_shrink_0()
        .items_center()
        .gap_2()
        .cursor_pointer()
        .hover(move |style| style.bg(rgb(hover_fill)))
        .text_size(crate::theme::TEXT_XS)
        .when(fill != 0, |el| el.font_weight(gpui::FontWeight::SEMIBOLD))
        .text_color(rgb(text))
        .child(SharedString::from(caption.to_owned()))
        .when_some(shortcut, |el, key| {
            if fill != 0 {
                el.child(
                    div()
                        .px_1p5()
                        .py(px(1.))
                        .rounded(crate::theme::R_XS)
                        .border_1()
                        .border_color(Theme::mix(text, fill, 35))
                        .bg(Theme::mix(text, fill, 14))
                        .font_family(crate::theme::font_mono())
                        .text_size(crate::theme::TEXT_MICRO)
                        .text_color(rgb(text))
                        .whitespace_nowrap()
                        .child(SharedString::from(key.to_owned())),
                )
            } else {
                el.child(crate::ui::kbd_badge(key.to_owned(), theme))
            }
        })
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            if target.is_none() || !this.dispatch_companion_approval(command, target.clone()) {
                let _ = this.dispatch(command);
            }
            cx.notify();
        }))
}

pub(super) fn approval_command_label(command: &str) -> String {
    let trimmed = command.trim();
    let shell_and_args = if let Some(quoted) = trimmed.strip_prefix('"') {
        quoted.split_once('"').filter(|(_, rest)| rest.starts_with(char::is_whitespace))
    } else {
        trimmed.split_once(char::is_whitespace)
    };
    let Some((shell, rest)) = shell_and_args else { return command.to_owned(); };
    let shell = shell.rsplit(['/', '\\']).next().unwrap_or(shell);
    if !matches!(shell.trim_end_matches(".exe"), "sh" | "bash" | "zsh" | "dash" | "fish" | "ksh") {
        return command.to_owned();
    }
    let Some((flag, arg)) = rest.trim_start().split_once(char::is_whitespace) else {
        return command.to_owned();
    };
    if !matches!(flag, "-c" | "-lc") {
        return command.to_owned();
    }
    let arg = arg.trim();
    if let Some(inner) = arg.strip_prefix('\'').and_then(|arg| arg.strip_suffix('\'')) {
        // Single-quoted shell arguments may escape a quote by closing and reopening the quote.
        let inner = inner.replace("'\\''", "\u{0}");
        if !inner.contains('\'') {
            return inner.replace('\0', "'");
        }
    }
    if let Some(inner) = arg.strip_prefix('"').and_then(|arg| arg.strip_suffix('"')) {
        let mut text = String::new();
        let mut chars = inner.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '"' => return command.to_owned(),
                '\\' if chars.peek().is_some_and(|ch| matches!(ch, '"' | '\\' | '$' | '`')) => {
                    text.extend(chars.next());
                }
                _ => text.push(ch),
            }
        }
        return text;
    }
    // 引用符なしの 1 語（`zsh -lc pwd`）はそのまま中身。
    if !arg.is_empty() && !arg.contains(char::is_whitespace) && !arg.contains(['\'', '"']) {
        return arg.to_owned();
    }
    command.to_owned()
}
