use std::{cell::RefCell, collections::HashMap, sync::Arc};

use gpui::{AnyElement, ClickEvent, Context, InteractiveElement, IntoElement, ParentElement, Styled, div, prelude::*, rgb};
use hisyocode_core::{
    agent::{ApprovalDecision, ApprovalRequest, TurnOptions},
    session::plan_doc::{self, PlanSource, ThreadPlan},
    threads::ThreadKey,
};

use super::{Focus, PanelTab, RootView, text_input::{InputField, input_field}};
use crate::{
    composer::permission_label,
    live::{AgentClient, LivePanel},
    theme::{self, Theme},
    ui::{self, ButtonVariant},
};

#[derive(Default)]
pub(in crate::root) struct PlanPanel {
    pub(in crate::root) key: Option<ThreadKey>,
    pub(in crate::root) draft: String,
    saved: ThreadPlan,
    saved_by_thread: RefCell<HashMap<ThreadKey, Option<ThreadPlan>>>,
    pub(in crate::root) preview: bool,
    pending_update: Option<PlanSource>,
    automatic: Option<PlanSource>,
    // A source key identifies a revision, including text changes within a streaming item.
    observed_source: Option<String>,
    unsaved: HashMap<ThreadKey, (String, Option<PlanSource>)>,
}

impl PlanPanel {
    fn dirty(&self) -> bool {
        self.draft != self.saved.content
    }

    fn edited(&self) -> bool {
        self.automatic.as_ref().map_or(self.dirty() || self.saved.edited, |source| self.draft != source.text)
    }

    fn observe(&mut self, source: Option<PlanSource>) -> bool {
        let Some(source) = source else { return false };
        if self.observed_source.as_ref() == Some(&source.key) {
            return false;
        }
        self.observed_source = Some(source.key.clone());
        if self.saved.source_key.as_ref() == Some(&source.key) {
            self.pending_update = None;
            return false;
        }
        if !source.structured || self.edited() {
            self.pending_update = Some(source);
            return false;
        }
        self.draft.clone_from(&source.text);
        self.automatic = Some(source);
        self.pending_update = None;
        true
    }
}

impl RootView {
    fn plan_key(&self) -> Option<ThreadKey> {
        (!self.displaying_hermes()).then(|| self.displayed_key()).flatten()
    }

    fn plan_actions_enabled(&self) -> bool {
        !self.displaying_hermes() && !self.displaying_web_plugin()
            && (self.plan_key().is_some() || self.new_composer())
    }

    fn selected_plan_approvals(&self) -> impl Iterator<Item = &ApprovalRequest> {
        self.remote_approvals().chain(self.local_approvals()
            .filter(|_| self.remote_selected.is_none()).map(|(_, request)| request))
    }

    fn conversation_plan(&self, key: &ThreadKey, planning: bool) -> Option<PlanSource> {
        plan_doc::extract_plan(
            self.selected_plan_approvals(),
            self.agy_plan_for_panel(),
            self.sidebar_session(key).and_then(|session| session.turns.last()),
            planning,
        )
    }

    fn plan_home(&self) -> std::path::PathBuf {
        self.term_base.clone().unwrap_or_else(|| self.refresh_home())
    }

    fn load_plan_once(&self, key: &ThreadKey) {
        if !self.plan.saved_by_thread.borrow().contains_key(key) {
            let saved = plan_doc::load(&self.plan_home(), key).ok().flatten();
            self.plan.saved_by_thread.borrow_mut().insert(key.clone(), saved);
        }
    }

    pub(in crate::root) fn plan_mode_for_thread(&self, key: &ThreadKey) -> Option<bool> {
        if key.0.starts_with("hermes:") { return Some(false); }
        self.load_plan_once(key);
        self.plan.saved_by_thread.borrow().get(key).and_then(Option::as_ref).map(|plan| plan.planning)
    }

    pub(in crate::root) fn plan_mode(&self) -> bool {
        if self.displaying_hermes() {
            false
        } else if self.new_composer() {
            self.new_thread.plan_mode
        } else {
            self.plan_key().and_then(|key| self.plan_mode_for_thread(&key)).unwrap_or(false)
        }
    }

    pub(in crate::root) fn apply_resolved_exit_plans(&mut self) -> bool {
        let mut keys: Vec<_> = self.live.take_resolved_exit_plans().into_iter().map(|id| {
            let native = self.live.threads.iter().find(|thread| thread.thread_id == id)
                .and_then(|thread| thread.native_session_id.as_deref());
            self.list.sessions.iter().find(|session| session.id.0 == id.0)
                .or_else(|| self.list.sessions.iter().find(|session| Some(session.id.0.as_str()) == native))
                .map(ThreadKey::of)
                .unwrap_or_else(|| ThreadKey(format!("claude/{}", id.0)))
        }).collect();
        for remote in &mut self.remotes {
            keys.extend(remote.panel.take_resolved_exit_plans().iter().map(|id| remote.key(id)));
        }
        if keys.is_empty() {
            return false;
        }
        self.ensure_provider_switch_home();
        for key in keys {
            let anchor = self.provider_switch.store.resolve_anchor(&key);
            if let Err(error) = self.set_thread_plan_mode(&anchor, false) {
                let _ = self.thread_failed(Some(anchor), error);
            }
        }
        true
    }

    pub(in crate::root) fn sync_plan_panel(&mut self) {
        self.apply_resolved_exit_plans();
        let key = self.plan_key();
        if self.plan.key != key {
            let dirty = self.plan.dirty();
            if let Some(previous) = self.plan.key.take().filter(|_| dirty) {
                self.plan.unsaved.insert(previous, (std::mem::take(&mut self.plan.draft), self.plan.automatic.take()));
            }
            self.plan.saved = key.as_ref().map(|key| {
                self.load_plan_once(key);
                self.plan.saved_by_thread.borrow().get(key).cloned().flatten().unwrap_or_default()
            }).unwrap_or_default();
            let (draft, automatic) = key.as_ref().and_then(|key| self.plan.unsaved.remove(key))
                .unwrap_or_else(|| (self.plan.saved.content.clone(), None));
            self.plan.draft = draft;
            self.plan.automatic = automatic;
            self.plan.preview = false;
            self.plan.pending_update = None;
            self.plan.observed_source = self.plan.automatic.as_ref().map(|source| source.key.clone());
            self.plan.key = key.clone();
            self.reset_plan_input();
        }
        let Some(key) = key else { return };
        let source = self.conversation_plan(&key, self.plan.saved.planning);
        if self.plan.observe(source) {
            self.reset_plan_input();
        }
    }

    fn persist_plan(&mut self, key: &ThreadKey, plan: ThreadPlan) -> Result<(), String> {
        plan_doc::save(&self.plan_home(), key, &plan).map_err(|error| {
            hisyocode_core::dlog::err("plan.save", &format!("thread={} {error}", key.0));
            "計画を保存できませんでした".to_owned()
        })?;
        hisyocode_core::dlog::kv("plan.saved", &[
            ("thread", &key.0),
            ("planning", if plan.planning { "true" } else { "false" }),
            ("edited", if plan.edited { "true" } else { "false" }),
            ("bytes", &plan.content.len().to_string()),
        ]);
        if self.plan.key.as_ref() == Some(key) {
            self.plan.saved = plan.clone();
        }
        self.plan.saved_by_thread.get_mut().insert(key.clone(), Some(plan));
        Ok(())
    }

    pub(in crate::root) fn inherit_fresh_plan_mode(&mut self, key: &ThreadKey) -> Result<(), String> {
        self.persist_plan(key, ThreadPlan { planning: true, ..Default::default() })
    }

    pub(in crate::root) fn set_thread_plan_mode(&mut self, key: &ThreadKey, planning: bool) -> Result<(), String> {
        self.load_plan_once(key);
        let saved = self.plan.saved_by_thread.get_mut().get(key).cloned().flatten().unwrap_or_default();
        if saved.planning == planning {
            return Ok(());
        }
        self.persist_plan(key, ThreadPlan { planning, ..saved })
    }

    fn set_plan_mode(&mut self, planning: bool) -> Result<(), String> {
        if self.empty_composer() {
            self.sync_empty_composer();
        }
        if self.new_composer() {
            self.new_thread.plan_mode = planning;
        } else if let Some(key) = self.plan_key() {
            self.sync_plan_panel();
            let entering = planning && !self.plan.saved.planning;
            self.set_thread_plan_mode(&key, planning)?;
            if entering {
                self.plan.observed_source = self.conversation_plan(&key, true).map(|source| source.key);
            }
        }
        Ok(())
    }

    pub(in crate::root) fn toggle_plan_mode(&mut self) -> Result<(), String> {
        if !self.plan_actions_enabled() { return Ok(()); }
        self.set_plan_mode(!self.plan_mode())?;
        self.show_panel_tab(PanelTab::Plan);
        Ok(())
    }

    pub(in crate::root) fn send_plan_slash(&mut self, args: &str) -> Result<(), String> {
        let send = !matches!(args, "" | "off" | "終了");
        let planning = send || (args.is_empty() && !self.plan_mode());
        self.set_plan_mode(planning)?;
        self.show_panel_tab(PanelTab::Plan);
        if send {
            self.composer.set_draft(args);
            self.send_composer()?;
        }
        Ok(())
    }

    pub(in crate::root) fn save_plan_draft(&mut self) -> Result<(), String> {
        self.sync_plan_panel();
        let Some(key) = self.plan.key.clone().filter(|_| self.plan.dirty()) else { return Ok(()) };
        let next = ThreadPlan {
            content: self.plan.draft.clone(),
            saved_at: Some(hisyocode_core::sys::now_ms()),
            edited: self.plan.edited(),
            source_key: self.plan.automatic.as_ref().map(|source| source.key.clone())
                .or_else(|| self.plan.saved.source_key.clone()),
            ..self.plan.saved.clone()
        };
        self.persist_plan(&key, next)?;
        self.plan.automatic = None;
        Ok(())
    }

    fn apply_plan_source(&mut self, key: &ThreadKey, source: PlanSource) -> Result<(), String> {
        let next = ThreadPlan {
            content: source.text.clone(),
            saved_at: Some(hisyocode_core::sys::now_ms()),
            source_key: Some(source.key.clone()),
            edited: false,
            ..self.plan.saved.clone()
        };
        self.persist_plan(key, next)?;
        self.plan.draft = source.text;
        self.plan.automatic = None;
        self.plan.observed_source = Some(source.key);
        self.plan.pending_update = None;
        self.reset_plan_input();
        Ok(())
    }

    fn import_plan(&mut self, pending: bool) -> Result<(), String> {
        self.sync_plan_panel();
        let key = self.plan.key.clone().ok_or("会話を選んでください")?;
        let source = if pending { self.plan.pending_update.clone() }
            else { self.conversation_plan(&key, true) };
        self.apply_plan_source(&key, source.ok_or("会話に計画はありません")?)
    }

    pub(in crate::root) fn start_work_from_plan(&mut self) -> Result<(), String> {
        if !self.plan_actions_enabled() { return Ok(()); }
        self.save_plan_draft()?;
        self.focus_composer();
        let content = &self.plan.saved.content;
        let approval = self.selected_plan_approvals().filter(|request| plan_doc::is_exit_plan(request))
            .last().map(|request| {
                let decision = if content.trim().is_empty()
                    || request.detail.as_deref().map(str::trim) == Some(content.trim())
                {
                    ApprovalDecision::Accept
                } else {
                    ApprovalDecision::Cancel
                };
                (request.id.clone(), decision)
            });
        if self.new_composer() || (content.trim().is_empty() && approval.is_none()) {
            self.set_plan_mode(false)?;
            self.fill.note("作業モードに切り替えました");
            return Ok(());
        }
        let key = self.plan.key.clone().ok_or("会話を選んでください")?;
        let prompt = plan_doc::build_execution_prompt(content);
        let options = TurnOptions {
            plan_mode: Some(false), permission_mode: Some(self.current_permission()),
            ..self.thread_turn_options(&key)
        };
        if let Some((remote, thread)) = self.selected_remote() {
            let client = remote.agent();
            let thread = thread.clone();
            return self.queue_thread_remote(Some(key.clone()), move || {
                execute_plan(approval, |id, decision| client.approve(&thread, id, decision), || {
                    LivePanel::send_input_with_options(&client, &thread, &prompt, &[], &options)
                })?;
                Ok(Box::new(move |root| root.set_thread_plan_mode(&key, false)))
            });
        }
        let thread = self.local_approval_thread();
        let client = self.live.client();
        let target = if approval.as_ref().is_none_or(|(_, decision)| *decision == ApprovalDecision::Cancel) {
            Some(self.local_send_target(&prompt, false)?)
        } else { None };
        let run = move || {
            execute_plan(approval, |id, decision| {
                client.approve(thread.as_ref().ok_or("承認先がありません")?, id, decision)
            }, || {
                target.ok_or("送信先がありません")?.send(client.as_ref(), &prompt, &[], options, None, "plan_start", false).map(|_| ())
            })
        };
        if !self.desktop_services {
            run()?;
            self.finish_provider_switch(&key);
            self.live.refresh();
            return self.set_thread_plan_mode(&key, false);
        }
        self.local_jobs.push(("plan.start", Box::new(move || {
            let result = run();
            Ok(Box::new(move |root| {
                result.and_then(|()| {
                    root.finish_provider_switch(&key);
                    root.set_thread_plan_mode(&key, false)
                })
                    .or_else(|error| root.thread_failed(Some(key), error))
            }))
        })));
        Ok(())
    }

    pub(in crate::root) fn render_plan_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let enabled = self.plan_actions_enabled();
        let planning = self.plan_mode();
        let permission = self.current_permission();
        let provider = self.composer_provider();
        let permission = permission_label(provider.as_ref().map(|id| id.as_str()), &permission);
        let header = div().flex().flex_wrap().items_center().gap(theme::SP_2)
            .child(div().px_2().rounded(theme::R_SM).bg(Theme::tint(theme.accent))
                .child(if planning { "計画中" } else { "作業中" }))
            .child(plan_button("plan-mode-toggle", "計画モード", ButtonVariant::Secondary, planning, enabled, theme, cx,
                |root| root.toggle_plan_mode()))
            .child(format!("開始時: {permission}"));
        let mut pane = div().id("plan-panel").size_full().min_h_0().flex().flex_col().gap(theme::SP_2).p_3()
            .text_size(theme::TEXT_SM).text_color(rgb(theme.fg[0]))
            .child(header);
        if let Some(source) = &self.plan.pending_update {
            pane = pane.child(div().flex().flex_wrap().items_center().gap(theme::SP_2)
                .child(if source.structured { "新しい計画" } else { "会話の返答" })
                .child(plan_button("plan-apply-update", "取り込む", ButtonVariant::Secondary, false, true, theme, cx,
                    |root| root.import_plan(true))));
        }
        if let Some(session) = self.plan.key.as_ref().and_then(|key| self.sidebar_session(key)) {
            let dirty = self.plan.dirty();
            pane = pane.child(div().flex().flex_wrap().items_center().gap_1()
                .child(plan_button("plan-edit", "編集", ButtonVariant::Ghost, !self.plan.preview, true, theme, cx,
                    |root| { root.plan.preview = false; root.focus = Focus::PlanEditor; Ok(()) }))
                .child(plan_button("plan-preview", "プレビュー", ButtonVariant::Ghost, self.plan.preview, true, theme, cx,
                    |root| { root.plan.preview = true; root.focus_composer(); Ok(()) }))
                .child(plan_button("plan-save-button", "保存", ButtonVariant::Secondary, false, dirty, theme, cx,
                    |root| root.save_plan_draft()))
                .child(plan_button("plan-revert", "元に戻す", ButtonVariant::Ghost, false, dirty, theme, cx,
                    |root| {
                        root.plan.draft.clone_from(&root.plan.saved.content);
                        root.plan.automatic = None;
                        root.reset_plan_input();
                        Ok(())
                    }))
                .child(plan_button("plan-import", "会話から取り込む", ButtonVariant::Ghost, false, true, theme, cx,
                    |root| root.import_plan(false)))
                .when(dirty, |row| row.child(div().text_color(rgb(theme.fg[1])).child("未保存の変更"))));
            let body = if self.plan.preview {
                let mut preview = div().id("plan-preview-body").flex_1().min_h_0().overflow_y_scroll();
                if self.plan.draft.trim().is_empty() {
                    preview = preview.child("計画はまだありません");
                } else {
                    let document = crate::transcript::markdown::parse(&self.plan.draft);
                    let view = crate::transcript::view::MarkdownView::new(
                        session, theme, None, theme::font_mono().into(), self.remote_selected.is_none(), None, cx,
                    );
                    let key = (u32::MAX, 0);
                    let selection = view.selection(key, document.plain.clone(), Arc::from(self.plan.draft.as_str()), cx);
                    preview = preview.child(view.render(&document, key, false, &selection, cx));
                }
                preview
            } else {
                ui::input_shell("plan-editor-shell", self.focus == Focus::PlanEditor, false, theme)
                    .flex().flex_col().flex_1().min_h_0()
                    .child(input_field(&self.text_input, InputField::PlanEditor, &self.plan.draft,
                        "計画を入力", cx)
                        .debug_selector(|| "plan-editor".into()))
            };
            pane = pane.child(body);
        } else {
            pane = pane.child(ui::input_shell("plan-editor-shell", false, false, theme)
                .flex_1().min_h_0());
        }
        pane.child(div().flex_shrink_0()
            .child(plan_button("plan-start-work", "作業を始める", ButtonVariant::Primary, false, enabled, theme, cx,
                |root| root.start_work_from_plan()))).into_any_element()
    }
}

fn execute_plan(
    approval: Option<(String, ApprovalDecision)>,
    approve: impl FnOnce(&str, ApprovalDecision) -> Result<(), String>,
    send: impl FnOnce() -> Result<(), String>,
) -> Result<(), String> {
    if let Some((id, decision)) = approval {
        approve(&id, decision)?;
        if decision == ApprovalDecision::Accept { return Ok(()); }
    }
    send()
}

fn plan_button(
    id: &'static str, label: &'static str, variant: ButtonVariant, active: bool, enabled: bool,
    theme: Theme, cx: &mut Context<RootView>, action: fn(&mut RootView) -> Result<(), String>,
) -> gpui::Stateful<gpui::Div> {
    ui::compact_button(id, label, variant, active, enabled, theme)
        .debug_selector(move || id.into())
        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
            if enabled {
                root.last_error = action(root).err();
                root.ensure_focus_for_window(window, cx).focus(window);
                cx.notify();
            }
        }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::{PlanStep, PlanStepStatus, TurnItem, TurnStatus};

    fn plan_step(text: &str) -> TurnItem {
        TurnItem::Plan { steps: vec![PlanStep { text: text.into(), status: PlanStepStatus::Pending }] }
    }

    #[test]
    fn plan_sync_keeps_drafts_and_saved_edits_until_explicit_import() {
        let home = tempfile::tempdir().unwrap();
        let mut first = super::super::test_session("plan-first", "最初", TurnStatus::Completed);
        first.turns[0].items.push(plan_step("最初の案"));
        let second = super::super::test_session("plan-second", "次", TurnStatus::Completed);
        let key = ThreadKey::of(&first);
        let second_key = ThreadKey::of(&second);
        let mut root = RootView::with_sessions(vec![first, second]);
        root.term_base = Some(home.path().into());
        root.select_key(&key);
        root.sync_plan_panel();
        assert_eq!(root.plan.draft, "- [ ] 最初の案");
        assert!(!home.path().join(".hisyocode/plans").exists());

        root.plan.draft = "# 手直し".into();
        root.list.sessions.iter_mut().find(|session| ThreadKey::of(session) == key).unwrap()
            .turns[0].items.push(plan_step("AI の新しい案"));
        root.sync_plan_panel();
        assert_eq!(root.plan.draft, "# 手直し");
        assert!(root.plan.pending_update.is_some());
        root.select_key(&second_key);
        root.sync_plan_panel();
        assert!(root.plan.draft.is_empty());
        root.select_key(&key);
        root.sync_plan_panel();
        assert_eq!(root.plan.draft, "# 手直し");
        root.save_plan_draft().unwrap();
        assert!(plan_doc::load(home.path(), &key).unwrap().unwrap().edited);

        root.select_key(&second_key);
        root.sync_plan_panel();
        root.select_key(&key);
        root.sync_plan_panel();
        assert_eq!(root.plan.draft, "# 手直し");
        root.import_plan(true).unwrap();
        let saved = plan_doc::load(home.path(), &key).unwrap().unwrap();
        assert_eq!(saved.content, "- [ ] AI の新しい案");
        assert!(!saved.edited);
    }

    #[test]
    fn plan_assistant_reply_requires_explicit_import_for_empty_and_existing_plans() {
        let home = tempfile::tempdir().unwrap();
        let mut row = super::super::test_session("plan-reply", "質問への回答", TurnStatus::Running);
        row.turns[0].items.push(TurnItem::AssistantMessage { text: "了解しました".into() });
        let key = ThreadKey::of(&row);
        let mut root = RootView::with_sessions(vec![row]);
        root.term_base = Some(home.path().into());
        root.select_key(&key);
        root.inherit_fresh_plan_mode(&key).unwrap();
        root.sync_plan_panel();
        assert!(root.plan.draft.is_empty());
        assert!(root.plan.pending_update.is_none());

        root.list.selected_session_mut().unwrap().turns[0].status = TurnStatus::Completed;
        root.sync_plan_panel();
        assert!(root.plan.draft.is_empty());
        assert_eq!(root.plan.pending_update.as_ref().unwrap().text, "了解しました");

        root.list.selected_session_mut().unwrap().turns[0].items.push(plan_step("元の計画"));
        root.sync_plan_panel();
        assert_eq!(root.plan.draft, "- [ ] 元の計画");
        assert!(plan_doc::load(home.path(), &key).unwrap().unwrap().content.is_empty());

        let turn = &mut root.list.selected_session_mut().unwrap().turns[0];
        turn.index += 1;
        turn.items = vec![TurnItem::AssistantMessage { text: "了解しました".into() }];
        root.sync_plan_panel();
        assert_eq!(root.plan.draft, "- [ ] 元の計画");
        root.save_plan_draft().unwrap();
        assert!(!plan_doc::load(home.path(), &key).unwrap().unwrap().edited);
        let mut reopened = RootView::with_sessions(root.list.sessions.clone());
        reopened.term_base = Some(home.path().into());
        reopened.select_key(&key);
        reopened.sync_plan_panel();
        assert_eq!(reopened.plan.draft, "- [ ] 元の計画");
        assert_eq!(reopened.plan.pending_update.as_ref().unwrap().text, "了解しました");
        reopened.import_plan(true).unwrap();
        assert_eq!(plan_doc::load(home.path(), &key).unwrap().unwrap().content, "了解しました");
    }

    #[test]
    fn plan_mode_reads_saved_and_missing_threads_once_and_skips_hermes() {
        let home = tempfile::tempdir().unwrap();
        let row = super::super::test_session("plan-cached", "計画", TurnStatus::Completed);
        let key = ThreadKey::of(&row);
        let missing = ThreadKey("codex/missing".into());
        let hermes = super::super::hermes::hermes_key("no-plan");
        let mut root = RootView::with_sessions(vec![row]);
        root.term_base = Some(home.path().into());
        plan_doc::save(home.path(), &key, &ThreadPlan { planning: true, ..Default::default() }).unwrap();
        root.select_key(&key);
        assert!(root.plan_mode());
        assert_eq!(root.thread_turn_options(&missing).plan_mode, None);
        plan_doc::save(home.path(), &key, &ThreadPlan::default()).unwrap();
        plan_doc::save(home.path(), &missing, &ThreadPlan { planning: true, ..Default::default() }).unwrap();
        assert!(root.plan_mode());
        assert_eq!(root.thread_turn_options(&missing).plan_mode, None);

        root.hermes.selected = Some("no-plan".into());
        assert!(!root.plan_mode());
        assert_eq!(root.thread_turn_options(&hermes).plan_mode, Some(false));
        root.fill.note("既存の通知");
        root.toggle_plan_mode().unwrap();
        root.start_work_from_plan().unwrap();
        assert_eq!(root.fill.status.as_deref(), Some("既存の通知"));
        root.sync_plan_panel();
        assert!(plan_doc::load(home.path(), &hermes).unwrap().is_none());
        assert!(!root.plan.saved_by_thread.borrow().contains_key(&hermes));
    }

    #[test]
    fn plan_actions_ignore_web_plugins_and_unselected_live_threads() {
        let mut root = RootView::with_sessions(vec![]);
        let plugin = hisyocode_core::settings::sidebar_plugins::builtins().remove(0);
        root.plugins.config.state_mut(&plugin.id).enabled = true;
        root.plugins.selected = Some(plugin.id.clone());
        root.plugins.descriptors.push(plugin);
        let panel = root.panel_tab();
        assert!(root.displaying_web_plugin());
        root.fill.note("既存の通知");
        root.toggle_plan_mode().unwrap();
        root.start_work_from_plan().unwrap();
        assert_eq!(root.panel_tab(), panel);
        assert_eq!(root.fill.status.as_deref(), Some("既存の通知"));

        root.plugins.selected = None;
        let home = tempfile::tempdir().unwrap();
        root.live = LivePanel::fake(hisyocode_core::agent::FakeScript::new("native-plan"));
        root.live.cwd = home.path().display().to_string();
        root.live.start().unwrap();
        root.live.select_thread(0);
        assert!(!root.new_composer());
        assert!(root.plan_key().is_none());
        root.toggle_plan_mode().unwrap();
        root.start_work_from_plan().unwrap();
        assert_eq!(root.panel_tab(), panel);
        assert_eq!(root.fill.status.as_deref(), Some("既存の通知"));
    }

    fn exit_plan_request(detail: &str) -> ApprovalRequest {
        use hisyocode_core::agent::ApprovalKind;

        ApprovalRequest {
            id: "exit-plan".into(), turn_id: "plan".into(), item_id: None,
            kind: ApprovalKind::Other { summary: "ExitPlanMode".into() },
            detail: Some(detail.into()), reason: None, diff: None,
        }
    }

    #[test]
    fn plan_start_compares_restored_body_and_waits_for_rpc_success() {
        use std::io::{BufRead, BufReader, Read, Write};
        use std::time::Duration;
        use hisyocode_core::agent::ThreadId;

        for (saved, approval_detail, send_error) in [
            ("# K1", "# K2", None),
            ("# K1", "# K2", Some("送信できませんでした")),
            ("# K1", "  # K1\n", None),
            ("", "# K2", None),
        ] {
            let home = tempfile::tempdir().unwrap();
            let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let mut root = RootView::with_sessions(vec![]);
            root.term_base = Some(home.path().into());
            root.set_remotes(vec![hisyocode_core::text::links::Remote {
                id: "peer".into(), name: "Peer".into(), origin, token: String::new(),
                routes: Vec::new(),
            }]);
            let id = ThreadId("h-plan".into());
            let key = root.remotes[0].key(&id);
            plan_doc::save(home.path(), &key, &ThreadPlan {
                planning: true, content: saved.into(), ..Default::default()
            }).unwrap();
            root.remotes[0].panel.pending.push((id.clone(), exit_plan_request(approval_detail)));
            root.select_remote("peer".into(), id.clone());
            root.sync_plan_panel();
            assert_eq!(root.plan.draft, approval_detail);
            root.plan.draft.clone_from(&root.plan.saved.content);
            root.plan.automatic = None;
            assert!(!root.plan.edited());

            let replacing = !saved.is_empty() && saved != approval_detail.trim();
            let server = std::thread::spawn(move || {
                for method in if replacing { &["agent.approve", "agent.sendPrompt"][..] } else { &["agent.approve"][..] } {
                    let (mut stream, _) = listener.accept().unwrap();
                    stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                    let mut reader = BufReader::new(&mut stream);
                    let mut length = None;
                    loop {
                        let mut line = String::new();
                        assert!(reader.read_line(&mut line).unwrap() > 0);
                        if line == "\r\n" { break; }
                        if let Some(value) = line.strip_prefix("Content-Length: ") {
                            length = Some(value.trim().parse().unwrap());
                        }
                    }
                    let mut body = vec![0; length.unwrap()];
                    reader.read_exact(&mut body).unwrap();
                    let request: hisyocode_server::RpcRequest = serde_json::from_slice(&body).unwrap();
                    let error = if *method == "agent.approve" { None } else { send_error };
                    let response = serde_json::json!({"id": "1", "body": null, "error": error}).to_string();
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}", response.len()).unwrap();
                    assert_eq!(&request.method, method);
                    assert_eq!(request.body["threadId"], id.0);
                    if *method == "agent.approve" {
                        assert_eq!(request.body["decision"], if replacing { "cancel" } else { "accept" });
                    } else {
                        assert_eq!(request.body["parts"][0]["text"], plan_doc::build_execution_prompt(saved));
                        assert_eq!(request.body["options"]["planMode"], false);
                    }
                }
            });
            root.start_work_from_plan().unwrap();
            assert!(plan_doc::load(home.path(), &key).unwrap().unwrap().planning);
            let finish = root.take_remote_job().unwrap()().unwrap();
            assert!(plan_doc::load(home.path(), &key).unwrap().unwrap().planning);
            finish(&mut root).unwrap();
            server.join().unwrap();
            let plan = plan_doc::load(home.path(), &key).unwrap().unwrap();
            assert_eq!(plan.content, saved);
            assert_eq!(plan.planning, send_error.is_some());
            assert_eq!(root.shown_error().map(String::as_str), send_error);
        }
    }

    #[test]
    fn plan_resolved_events_from_outside_the_dock_persist_only_acceptance() {
        use std::{sync::mpsc, time::Duration};
        use hisyocode_core::agent::{AgentEvent, FakeRule, FakeScript};

        for decision in [ApprovalDecision::Accept, ApprovalDecision::AcceptForSession,
            ApprovalDecision::Decline, ApprovalDecision::Cancel] {
            let home = tempfile::tempdir().unwrap();
            let request = exit_plan_request("# K1");
            let mut script = FakeScript::new("native-exit-plan");
            script.provider_id = Some("claude".into());
            script.rules.push(FakeRule { text: "plan".into(), events: vec![
                AgentEvent::Approval { request: request.clone() },
                AgentEvent::ApprovalResolved { approval_id: request.id.clone(), decision: Some(decision) },
            ] });
            let mut live = LivePanel::fake(script);
            live.cwd = home.path().display().to_string();
            let supervisor = live.supervisor_handle().unwrap();
            let (send, events) = mpsc::channel();
            let sub = supervisor.subscribe(Arc::new(move |event| {
                if matches!(event.event, AgentEvent::Approval { .. } | AgentEvent::ApprovalResolved { .. }) {
                    let _ = send.send(event.event.clone());
                }
            }));
            let id = live.start().unwrap();
            let mut row = super::super::test_session("native-exit-plan", "計画", TurnStatus::Running);
            row.agent = hisyocode_core::session::AgentKind::Claude;
            let key = ThreadKey::of(&row);
            let other = super::super::test_session("other-plan", "別の会話", TurnStatus::Completed);
            let other_key = ThreadKey::of(&other);
            let mut root = RootView::with_sessions(vec![row, other]);
            root.live = live;
            root.term_base = Some(home.path().into());
            root.set_thread_plan_mode(&key, true).unwrap();
            root.set_thread_plan_mode(&other_key, true).unwrap();
            root.select_key(&other_key);
            root.live.send_to(&id, "plan").unwrap();
            assert!(matches!(events.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::Approval { .. }));
            supervisor.approve(&id, &request.id, decision).unwrap();
            assert!(matches!(events.recv_timeout(Duration::from_secs(5)).unwrap(), AgentEvent::ApprovalResolved { .. }));
            supervisor.unsubscribe(sub);
            root.live.refresh();
            root.sync_plan_panel();
            let planning = !matches!(decision, ApprovalDecision::Accept | ApprovalDecision::AcceptForSession);
            assert_eq!(plan_doc::load(home.path(), &key).unwrap().unwrap().planning, planning);
            assert_eq!(root.plan_mode_for_thread(&key), Some(planning));
            assert!(root.plan_mode());

            root.set_thread_plan_mode(&key, true).unwrap();
            root.sync_plan_panel();
            assert!(plan_doc::load(home.path(), &key).unwrap().unwrap().planning);
        }
    }

    #[test]
    fn plan_slash_starts_a_fresh_planning_thread_and_empty_work_exits() {
        use hisyocode_core::agent::{FakeScript, ProviderId};

        let home = tempfile::tempdir().unwrap();
        let mut root = RootView::with_sessions(vec![]);
        root.term_base = Some(home.path().into());
        let mut script = FakeScript::new("native-plan");
        script.provider_id = Some("codex".into());
        root.live = LivePanel::fake(script);
        root.open_new_thread().unwrap();
        root.new_thread.provider = Some(ProviderId("codex".into()));
        root.new_thread.cwd = home.path().display().to_string();
        root.composer.set_draft("/plan 計画してください");
        root.send_composer().unwrap();
        let key = root.displayed_key().unwrap();
        assert_eq!(root.panel_tab(), Some(PanelTab::Plan));
        assert!(plan_doc::load(home.path(), &key).unwrap().unwrap().planning);
        assert_eq!(root.thread_turn_options(&key).plan_mode, Some(true));
        root.start_work_from_plan().unwrap();
        assert!(!plan_doc::load(home.path(), &key).unwrap().unwrap().planning);
        assert_eq!(root.thread_turn_options(&key).plan_mode, Some(false));
        assert_eq!(root.focus, Focus::Composer);
        assert_eq!(root.fill.status.as_deref(), Some("作業モードに切り替えました"));
    }

    #[gpui::test]
    fn plan_editor_saves_with_keyboard_and_switches_to_markdown_preview(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let mut row = super::super::test_session("plan-editor-test", "計画の編集", TurnStatus::Completed);
        row.turns[0].items.push(plan_step("元の計画"));
        let key = ThreadKey::of(&row);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.term_base = Some(home.path().into());
            root.select_key(&key);
            root.show_panel_tab(PanelTab::Plan);
            root
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("right-panel-tab-plan").is_some());
        let editor = cx.debug_bounds("plan-editor").unwrap();
        assert!(editor.size.height > gpui::px(30.));
        assert!(!home.path().join(".hisyocode/plans").exists());
        cx.simulate_click(editor.center(), gpui::Modifiers::default());
        cx.simulate_keystrokes("ctrl-a");
        cx.simulate_input("# Plan");
        cx.simulate_keystrokes("enter");
        cx.simulate_input("- step");
        cx.simulate_keystrokes("ctrl-s");
        let saved = plan_doc::load(home.path(), &key).unwrap().unwrap();
        assert_eq!(saved.content, "# Plan\n- step");
        assert!(saved.edited);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let preview = cx.debug_bounds("plan-preview").unwrap().center();
        cx.simulate_click(preview, gpui::Modifiers::default());
        view.read_with(cx, |root, _| assert!(root.plan.preview));
        let edit = cx.debug_bounds("plan-edit").unwrap().center();
        cx.simulate_click(edit, gpui::Modifiers::default());
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |root, _| assert_eq!(root.focus, Focus::Composer));
        view.update(cx, |root, _| {
            root.focus = Focus::PlanEditor;
            root.show_panel_tab(PanelTab::Files);
            assert_ne!(root.focus, Focus::PlanEditor);
            root.show_panel_tab(PanelTab::Plan);
            root.focus = Focus::PlanEditor;
            root.toggle_right_panel();
            assert_eq!(root.focus, Focus::Composer);
        });
    }
}
