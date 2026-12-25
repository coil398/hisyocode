//! 会話の右に並ぶサイドセッションの列。好きな AI で本物のスレッドを立てて話す。

use hisyocode_core::agent::prompt::{side_input, CONTEXT_CLOSE, CONTEXT_OPEN, DIFF_CONTEXT_CLOSE, DIFF_CONTEXT_OPEN};
use hisyocode_core::agent::{Availability, StartParams};
use hisyocode_core::providers::model_catalog::{Model, ModelState};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::path::PathBuf;
use std::{collections::HashMap, sync::{Arc, atomic::{AtomicBool, Ordering}}};

use hisyocode_core::session::PermissionMode;

use super::*;

/// 会話の右に並べる列の幅。
pub(in crate::root) const SIDE_W: f32 = 360.;
/// サイドセッション列の最小幅。
pub(in crate::root) const SIDE_MIN_W: f32 = SIDE_W * 0.8;
/// 一度に添える会話の上限。新しい発言から数える。
const WATCH_BUDGET: usize = 24 * 1024;
const SIDE_DISCARDED: &str = "サイドセッションの履歴を残さず閉じました";

/// 思考量の表示。共通の段階は日本語、プロバイダー固有の値はモデルの表示名。
fn side_effort_label(model: &Model, id: &str) -> String {
    model.effort_label(id).to_owned()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SideMenu {
    Provider,
    Model,
    Effort,
    Permission,
}

struct SideValues {
    model_id: Option<String>,
    model: Option<Model>,
    effort: Option<String>,
    permission: PermissionMode,
}

#[derive(Default)]
pub(crate) struct SideSession {
    pub(in crate::root) owner: Option<ThreadKey>,
    parked: HashMap<Option<ThreadKey>, SideSession>,
    pub(crate) open: bool,
    pub(crate) provider: Option<ProviderId>,
    pub(crate) draft: String,
    pub(in crate::root) thread: Option<ThreadId>,
    key: Option<ThreadKey>,
    meta: Option<hisyocode_core::event_replay::ThreadMeta>,
    session: Option<Session>,
    last_seq: u64,
    history_job: Option<super::refresh::ThreadJob<Option<(u64, Session)>>>,
    sent: Vec<(usize, String)>,
    starting: bool,
    pending_permission: Option<PermissionMode>,
    error: Option<String>,
    scroll: gpui::ScrollHandle,
    menu: Option<SideMenu>,
    /// このサイドスレッドへ添え終えた会話。(会話, 終わったターンの発言数)
    shared: Arc<std::sync::Mutex<Option<(ThreadKey, usize)>>>,
    shared_diff: Option<(Option<ThreadKey>, u64)>,
    pending_diff: Option<(String, String)>,
    discarded: Arc<AtomicBool>,
    drag: Option<(gpui::Pixels, f32)>,
}

impl SideSession {
    pub(crate) fn key(&self) -> Option<ThreadKey> {
        self.key.clone()
    }

    fn busy(&self) -> bool {
        self.starting || self.session.as_ref().and_then(|session| session.turns.last())
            .is_some_and(|turn| turn.status == TurnStatus::Running)
    }

    fn waiting_approval(&self) -> bool {
        self.session.as_ref().and_then(|session| session.turns.last())
            .is_some_and(|turn| turn.status == TurnStatus::WaitingApproval)
    }

    fn reset(&mut self) {
        self.thread = None;
        self.key = None;
        self.meta = None;
        self.session = None;
        self.last_seq = 0;
        self.history_job = None;
        self.sent.clear();
        self.starting = false;
        self.pending_permission = None;
        self.error = None;
        self.menu = None;
        self.shared = Arc::default();
        self.shared_diff = None;
        self.pending_diff = None;
        self.discarded.store(true, Ordering::SeqCst);
        self.discarded = Arc::default();
    }
}

fn diff_context_block(title: &str, text: &str) -> String {
    let title = title.replace('&', "&amp;").replace('"', "&quot;").replace('<', "&lt;").replace('>', "&gt;").replace(['\n', '\r'], " ");
    format!("{DIFF_CONTEXT_OPEN} title=\"{title}\">\n{text}\n{DIFF_CONTEXT_CLOSE}\n\n")
}

/// 発言だけを古い順に並べる。2 つ目は終わったターンに入っている発言の数。
fn session_messages(session: &Session) -> (Vec<(&'static str, String)>, usize) {
    let mut messages = Vec::new();
    let mut settled = 0;
    for turn in &session.turns {
        for item in &turn.items {
            match item {
                TurnItem::UserMessage { text } if !text.trim().is_empty() => messages.push(("ユーザー", text.clone())),
                TurnItem::AssistantMessage { text } if !text.trim().is_empty() => messages.push(("エージェント", text.clone())),
                _ => {}
            }
        }
        if !matches!(turn.status, TurnStatus::Running | TurnStatus::WaitingApproval) {
            settled = messages.len();
        }
    }
    (messages, settled)
}

/// まだ添えていない発言を、新しい方から予算に収まるだけ選んで文にする。
fn context_block(title: &str, cwd: Option<&std::path::Path>, messages: &[(&'static str, String)], continued: bool) -> String {
    let mut picked = Vec::new();
    let mut bytes = 0;
    for (role, text) in messages.iter().rev() {
        let size = role.len() + text.len() + 4;
        if bytes + size > WATCH_BUDGET && !picked.is_empty() { break; }
        let text = if size > WATCH_BUDGET {
            let mut start = text.len().saturating_sub(WATCH_BUDGET - role.len() - 8);
            while !text.is_char_boundary(start) { start += 1; }
            format!("…{}", &text[start..])
        } else { text.clone() };
        bytes += size.min(WATCH_BUDGET);
        picked.push((role, text));
    }
    let skipped = picked.len() < messages.len();
    picked.reverse();
    let mut out = format!("{CONTEXT_OPEN} title=\"{}\">\n", title.replace('"', "&quot;"));
    out.push_str(if continued {
        "ユーザーが今開いているセッションの続きです。前に渡した会話のあとに増えた発言だけを載せています。\n"
    } else {
        "ユーザーが今開いているセッションの会話です。質問はこの会話を前提にしています。あなたはこのセッションの当事者ではなく、横から見ている立場で答えてください。\n"
    });
    out.push_str(&format!("セッション名: {title}\n"));
    if let Some(cwd) = cwd { out.push_str(&format!("作業フォルダ: {}\n", cwd.display())); }
    if skipped { out.push_str("（長いので古い発言は省いています）\n"); }
    for (role, text) in picked {
        out.push_str(&format!("\n{role}:\n{text}\n"));
    }
    out.push_str(CONTEXT_CLOSE);
    out.push_str("\n\n");
    out
}

fn quoted(text: &str) -> String {
    text.lines().map(|line| format!("> {line}")).collect::<Vec<_>>().join("\n")
}

impl RootView {
    pub(crate) fn carry_side_owner_to_displayed_thread(&mut self) {
        self.side.owner = self.displayed_key();
    }

    /// 表示中のメインスレッドに対応するサイドセッションを選ぶ。
    pub(crate) fn sync_side_owner(&mut self) {
        if self.fill.prefs.side.carry_over { return; }
        let shown = self.displayed_key();
        if shown.as_ref().is_some_and(|key| self.side.key.as_ref() == Some(key)
            || self.side.parked.values().any(|side| side.key.as_ref() == Some(key)))
        {
            return;
        }
        if shown == self.side.owner { return; }

        let mut parked = std::mem::take(&mut self.side.parked);
        let previous_owner = self.side.owner.clone();
        let mut previous = std::mem::take(&mut self.side);
        previous.parked.clear();
        let mut next = parked.remove(&shown).unwrap_or_default();
        next.owner = shown;
        next.parked = parked;
        next.open = previous.open;
        next.drag = previous.drag;
        next.menu = None;
        previous.open = next.open;
        previous.drag = next.drag;
        previous.menu = None;
        if previous.thread.is_some() || previous.starting || !previous.draft.is_empty()
            || previous.pending_diff.is_some() || !previous.sent.is_empty() || previous.error.is_some()
        {
            previous.owner = previous_owner.clone();
            next.parked.insert(previous_owner, previous);
        }
        self.side = next;
        if self.side.provider.as_ref().is_none_or(|id| !self.side_providers().contains(id)) {
            self.side.provider = self.fill.prefs.side.provider.as_ref()
                .filter(|id| self.side_providers().contains(id)).cloned()
                .or_else(|| self.side_default_provider());
        }
        if self.side.thread.is_some() {
            self.side.last_seq = 0;
            self.drive_side_session();
            self.side.scroll.scroll_to_bottom();
        }
    }

    fn with_side_slot<R>(&mut self, token: &Arc<AtomicBool>, f: impl FnOnce(&mut Self) -> R) -> Option<R> {
        if Arc::ptr_eq(&self.side.discarded, token) {
            return Some(f(self));
        }
        let owner = self.side.parked.iter()
            .find(|(_, side)| Arc::ptr_eq(&side.discarded, token))
            .map(|(owner, _)| owner.clone())?;
        let target = self.side.parked.remove(&owner)?;
        let current = std::mem::replace(&mut self.side, target);
        let result = f(self);
        let target = std::mem::replace(&mut self.side, current);
        self.side.parked.insert(owner, target);
        Some(result)
    }

    pub(crate) fn side_providers(&self) -> Vec<ProviderId> {
        self.live.providers.iter()
            .filter(|provider| matches!(provider.availability, Availability::Ready { .. }))
            .map(|provider| provider.id.clone())
            .collect()
    }

    fn side_default_provider(&self) -> Option<ProviderId> {
        let providers = self.side_providers();
        let main = self.thread_provider_location().map(|(provider, _)| provider);
        // 別の AI に聞くための窓なので、今のスレッドと違う AI を先に選ぶ。
        providers.iter().find(|id| Some(*id) != main.as_ref()).or(providers.first()).cloned()
    }

    pub(crate) fn open_side_session(&mut self) {
        self.sync_side_owner();
        self.side.open = true;
        if self.side.provider.as_ref().is_none_or(|id| !self.side_providers().contains(id)) {
            self.side.provider = self.fill.prefs.side.provider.as_ref()
                .filter(|id| self.side_providers().contains(id)).cloned()
                .or_else(|| self.side_default_provider());
        }
        self.focus = Focus::Side;
    }

    pub(crate) fn close_side_session(&mut self) {
        self.side.open = false;
        self.side.last_seq = 0;
        self.side.menu = None;
        if self.focus == Focus::Side {
            self.focus_composer();
        }
    }

    pub(crate) fn toggle_side_session(&mut self) {
        self.sync_side_owner();
        if self.side.open { self.close_side_session() } else { self.open_side_session() }
    }

    pub(crate) fn choose_side_provider(&mut self, provider: ProviderId) {
        self.sync_side_owner();
        if self.side.provider.as_ref() != Some(&provider) {
            self.side.provider = Some(provider);
            self.side.reset();
        }
        self.fill.prefs.side.provider = self.side.provider.clone();
        self.save_side_prefs();
        self.focus = Focus::Side;
    }

    pub(crate) fn toggle_side_watch(&mut self) {
        self.fill.prefs.side.watch = !self.fill.prefs.side.watch;
        self.save_side_prefs();
        self.focus = Focus::Side;
    }

    /// サイドに見せる、メインで開いている会話。サイド自身のスレッドは除く。
    fn side_watched_key(&self) -> Option<ThreadKey> {
        let key = self.displayed_key()?;
        (self.side.key.as_ref() != Some(&key) && self.sidebar_session(&key).is_some()).then_some(key)
    }

    /// 送る文の頭に添える会話。添えた分は返り値の 2 つ目で覚える。
    fn side_watch_context(&self) -> Option<impl FnOnce() -> Option<String> + Send + 'static + use<>> {
        if !self.fill.prefs.side.watch { return None; }
        let key = self.side_watched_key()?;
        let summary = self.sidebar_session(&key)?;
        let read = self.read_owned_history(summary);
        let title = self.presented_title(summary).to_owned();
        let shared = Arc::clone(&self.side.shared);
        Some(move || {
            let session = read();
            let (messages, settled) = session_messages(&session);
            let mut shared = shared.lock().unwrap();
            let already = shared.as_ref().filter(|(previous, _)| previous == &key).map(|(_, count)| *count);
            let fresh = &messages[already.unwrap_or(0).min(messages.len())..];
            if fresh.is_empty() { return None; }
            *shared = Some((key, settled));
            drop(shared);
            Some(context_block(&title, session.cwd.as_deref(), fresh, already.is_some()))
        })
    }

    pub(crate) fn new_side_session(&mut self) {
        self.sync_side_owner();
        self.side.reset();
        self.focus = Focus::Side;
    }

    /// メインの発言をサイドセッションの入力欄へ引用で渡す。
    pub(crate) fn pass_to_side_session(&mut self, text: &str) {
        self.sync_side_owner();
        self.open_side_session();
        let quote = quoted(&hisyocode_core::scan::decode_message_entities(text));
        if quote.is_empty() { return; }
        let draft = &mut self.side.draft;
        if !draft.is_empty() && !draft.ends_with('\n') { draft.push('\n'); }
        draft.push_str(&quote);
        draft.push_str("\n\n");
    }

    /// メインの入力欄の文をサイドセッションで送る。
    pub(crate) fn send_draft_to_side_session(&mut self) -> Result<(), String> {
        self.sync_side_owner();
        let text = self.composer.prompt_text();
        if text.trim().is_empty() {
            self.open_side_session();
            return Ok(());
        }
        self.open_side_session();
        self.side.draft = text;
        self.send_side_session()?;
        self.composer.set_draft("");
        self.composer.attachments.clear();
        Ok(())
    }

    pub(in crate::root) fn send_question_to_side_session(&mut self, question: &str) -> Result<(), String> {
        self.sync_side_owner();
        self.open_side_session();
        let draft = std::mem::replace(&mut self.side.draft, question.to_owned());
        self.composer.set_draft("");
        let result = self.send_side_prompt(true);
        self.restore_side_draft(draft);
        result
    }

    fn restore_side_draft(&mut self, text: String) {
        if text.is_empty() { return; }
        if self.side.draft.is_empty() {
            self.side.draft = text;
        } else {
            self.side.draft.insert_str(0, "\n\n");
            self.side.draft.insert_str(0, &text);
        }
    }

    pub(in crate::root) fn pass_diff_to_side_session(&mut self, title: String, diff_text: String) {
        self.sync_side_owner();
        self.open_side_session();
        self.side.pending_diff = Some((title, diff_text));
    }

    fn toggle_side_diff_watch(&mut self) {
        self.fill.prefs.side.watch_diff = !self.fill.prefs.side.watch_diff;
        self.save_side_prefs();
        self.focus = Focus::Side;
    }

    pub(in crate::root) fn side_watches_diff(&self) -> bool {
        self.side.open && self.fill.prefs.side.watch_diff
    }

    fn hide_discarded_side_thread(&mut self, key: ThreadKey) {
        let toast = self.sidebar.toast.take();
        let undos = std::mem::take(&mut self.sidebar.last_undos);
        self.sidebar.delete_many(&[key]);
        self.sidebar.toast = toast;
        self.sidebar.last_undos = undos;
    }

    fn stop_discarded_side_thread(&mut self, thread: ThreadId, notify: bool, discarded: Arc<AtomicBool>) -> Result<(), String> {
        let client = self.live.client();
        self.run_side_job("side.discard", move || {
            let stopped = client.list().and_then(|live| {
                if live.iter().any(|info| info.thread_id == thread && !info.status.is_exited()) {
                    client.stop(&thread)?;
                }
                Ok(())
            });
            Ok(Box::new(move |root| {
                if notify && stopped.is_ok() { root.fill.note(SIDE_DISCARDED); }
                if let Err(error) = stopped {
                    root.with_side_slot(&discarded, |root| {
                        root.side.error = Some(format!("サイドセッションを停止できませんでした: {error}"));
                    });
                }
                Ok(())
            }))
        })
    }

    pub(in crate::root) fn discard_side_session(&mut self) -> Result<(), String> {
        self.sync_side_owner();
        if self.side.key.as_ref().is_some_and(|key| self.displayed_key().as_ref() == Some(key)) {
            self.side.reset();
            self.side.draft.clear();
            self.close_side_session();
            return Ok(());
        }
        let thread = self.side.thread.clone();
        let discarded = Arc::clone(&self.side.discarded);
        if let Some(key) = self.side.key() {
            self.hide_discarded_side_thread(key);
        }
        self.side.reset();
        self.side.draft.clear();
        self.close_side_session();
        if self.focus != Focus::Composer { self.focus_composer(); }
        if let Some(thread) = thread {
            return self.stop_discarded_side_thread(thread, true, discarded);
        }
        self.fill.note(SIDE_DISCARDED);
        Ok(())
    }

    pub(crate) fn maximize_side_session(&mut self) -> Result<(), String> {
        self.sync_side_owner();
        let key = self.side.key().ok_or("まだ始まっていません")?;
        self.refresh_provisional_owned();
        self.side.open = false;
        self.side.last_seq = 0;
        self.mark_side_thread(key.clone(), false);
        self.select_key(&key);
        self.focus_composer();
        Ok(())
    }

    fn side_start_params(&self) -> Result<(ProviderId, StartParams), String> {
        let provider = self.side.provider.clone().ok_or("使える AI がありません")?;
        let (cwd, location) = self.side_place();
        let values = self.side_values(&provider, &location);
        let defaults = self.frame_data().defaults.provider(provider.as_str(), &self.models);
        let params = StartParams {
            project: None,
            side_session: true,
            account_profile: if provider.as_str() == "claude" {
                hisyocode_core::providers::account_profiles::last_claude(&hisyocode_core::sys::home_dir(), &location)
            } else {
                defaults.account.filter(|account| {
                    !account.is_empty() && location == Location::Native
                        && hisyocode_core::providers::account_profiles::supported(provider.as_str())
                })
            },
            cwd,
            additional_folders: Vec::new(),
            model: values.model_id,
            permission_mode: values.permission,
            initial_prompt: None,
            resume_native_id: None,
            service_tier: None,
            fork_from_native_id: None,
            effort: values.effort,
            location,
        };
        Ok((provider, params))
    }

    fn side_place(&self) -> (PathBuf, Location) {
        let selected = self.list.selected_session().filter(|_| self.remote_selected.is_none());
        match selected.and_then(|session| Some((session.cwd.clone()?, self.live.session_location(session)))) {
            Some(place) => place,
            None => match self.fill.prefs.last_folder.as_ref().filter(|last| last.remote.is_none() && !last.cwd.trim().is_empty()) {
                Some(last) => (PathBuf::from(&last.cwd), last.location.clone()),
                None => (hisyocode_core::sys::home_dir(), Location::Native),
            },
        }
    }

    fn side_values(&self, provider: &ProviderId, location: &Location) -> SideValues {
        let saved = self.fill.prefs.side.providers.get(provider.as_str());
        let defaults = self.frame_data().defaults.provider(provider.as_str(), &self.models);
        let list = self.models.get(provider.as_str(), location);
        let saved_id = saved.and_then(|choice| choice.model.clone());
        let model_id = match (list, saved_id.as_ref()) {
            (Some(list), Some(id)) if list.models.iter().any(|model| model.matches_id(id)) => Some(id.clone()),
            (Some(list), _) if list.state != ModelState::Loading => None,
            _ => saved_id,
        }.or_else(|| defaults.model.filter(|id| !id.is_empty()));
        let model = list.and_then(|list| match model_id.as_deref() {
            Some(id) => list.models.iter().find(|model| model.matches_id(id)),
            None => list.models.iter().find(|model| model.is_default),
        }).cloned();
        let base_effort = saved.and_then(|choice| choice.effort.clone())
            .or_else(|| defaults.effort.filter(|v| !v.is_empty()));
        let effort = model.as_ref()
            .and_then(|model| model.effort_or_default(base_effort.as_deref()).map(str::to_owned))
            .or(base_effort);
        let allowed = hisyocode_core::providers::mode_filter::allowed(
            hisyocode_core::providers::mode_filter::declared_for(provider.as_str()).as_deref(),
        );
        let permission = if let Some(key) = &self.side.key {
            self.thread_turn_options(key).permission_mode
        } else {
            self.side.pending_permission.clone().or_else(|| {
                self.displayed_key()
                    .map(|_| self.current_permission())
                    .filter(|mode| allowed.contains(mode))
            })
        };
        let permission = permission
            .or_else(|| saved.and_then(|choice| choice.permission.clone()).filter(|mode| allowed.contains(mode)))
            .or_else(|| self.fill.prefs.last_permission(provider.as_str()))
            .or_else(|| self.frame_data().default_permission.clone().filter(|mode| allowed.contains(mode)))
            .or_else(|| allowed.first().cloned())
            .unwrap_or(PermissionMode::Supervised);
        SideValues { model_id, model, effort, permission }
    }

    fn save_side_prefs(&mut self) {
        if self.desktop_services {
            if let Err(error) = self.save_ui_preferences() {
                self.last_error = Some(error);
            }
        }
    }

    pub(in crate::root) fn begin_side_session_drag(&mut self, position: gpui::Pixels, width: f32) {
        self.side.drag = Some((position, width));
    }

    pub(in crate::root) fn drag_side_session(&mut self, event: &gpui::MouseMoveEvent, window: &gpui::Window) -> bool {
        let Some((start, width)) = self.side.drag else {
            return false;
        };
        if !event.dragging() {
            self.finish_side_session_drag();
            return false;
        }
        let widths = self.window_widths(window);
        let max_width = (widths.available - widths.sidebar
            - if widths.panel_overlay { 0. } else { widths.panel }
            - f32::from(crate::theme::SIDE_FLOW_MIN_W)).max(SIDE_MIN_W);
        let next = width + f32::from(start - event.position.x);
        self.fill.prefs.side.width = Some(next.clamp(SIDE_MIN_W, max_width).round() as u32);
        true
    }

    pub(in crate::root) fn finish_side_session_drag(&mut self) {
        let Some((_, start_width)) = self.side.drag.take() else {
            return;
        };
        if self.fill.prefs.side.width != Some(start_width.round() as u32) {
            self.save_side_prefs();
        }
    }

    fn update_side_choice(&mut self, update: impl FnOnce(&mut hisyocode_core::ui_prefs::SideProviderChoice)) {
        let Some(provider) = self.side.provider.as_ref() else { return; };
        update(self.fill.prefs.side.providers.entry(provider.as_str().to_owned()).or_default());
        self.save_side_prefs();
    }

    fn set_side_model(&mut self, model: Option<String>) {
        let Some(provider) = self.side.provider.clone() else { return; };
        let (_, location) = self.side_place();
        let current_effort = self.side_values(&provider, &location).effort;
        let model_info = self.models.get(provider.as_str(), &location)
            .and_then(|list| match model.as_deref() {
                Some(id) => list.models.iter().find(|item| item.matches_id(id)),
                None => list.models.iter().find(|item| item.is_default),
            }).cloned();
        let effort = model_info.as_ref()
            .and_then(|info| info.effort_or_default(current_effort.as_deref()).map(str::to_owned))
            .or(current_effort);
        self.update_side_choice(|choice| {
            choice.model = model.clone();
            choice.effort = effort.clone();
        });
        if let Some(key) = self.side.key.clone() {
            if composer_controls::live_model_options(provider.as_str()) {
                self.save_thread_model_effort(key.clone(), model.clone(), effort.clone());
                let options = self.turn_options.entry(key).or_default();
                options.model = model;
                options.effort = effort;
            }
        }
    }

    fn set_side_effort(&mut self, effort: String) {
        self.update_side_choice(|choice| choice.effort = Some(effort.clone()));
        if let Some(key) = self.side.key.clone() {
            if self.side.provider.as_ref().is_some_and(|provider| composer_controls::live_model_options(provider.as_str())) {
                let model = self.thread_turn_options(&key).model;
                self.save_thread_model_effort(key.clone(), model.clone(), Some(effort.clone()));
                let options = self.turn_options.entry(key).or_default();
                options.model = model;
                options.effort = Some(effort);
            }
        }
    }

    fn set_side_permission(&mut self, mode: PermissionMode) {
        self.update_side_choice(|choice| choice.permission = Some(mode.clone()));
        if let Some(key) = self.side.key.clone() {
            self.save_thread_permission(key, mode);
        } else {
            self.side.pending_permission = Some(mode);
        }
    }

    pub(crate) fn send_side_session(&mut self) -> Result<(), String> {
        self.sync_side_owner();
        self.send_side_prompt(false)
    }

    fn send_side_prompt(&mut self, literal: bool) -> Result<(), String> {
        let typed = self.side.draft.trim().to_owned();
        if typed.is_empty() {
            return Ok(());
        }
        let start = if self.side.thread.is_none() {
            Some(self.side_start_params().map_err(|error| format!("サイドセッションを始められませんでした: {error}"))?)
        } else {
            None
        };
        let attached = self.side.pending_diff.take();
        let watch_context = self.side_watch_context();
        let watch_diff = self.fill.prefs.side.watch_diff && attached.is_none();
        let cached_diff = watch_diff.then(|| self.working_diff_excerpt()).flatten();
        let diff_project = (watch_diff && cached_diff.is_none()).then(|| self.project_target().ok()).flatten();
        let diff_key = self.displayed_key();
        let prev_shared_diff = self.side.shared_diff.clone();
        let attached_context = attached.as_ref().map(|(title, diff)| diff_context_block(title, diff));
        let client = self.live.client();
        let send = move |client: &dyn AgentClient, thread: &ThreadId, discarded: &AtomicBool, typed: &str,
                         options: &hisyocode_core::agent::TurnOptions| -> Result<_, String> {
            if discarded.load(Ordering::SeqCst) { return Ok(None); }
            let mut text = String::new();
            if let Some(block) = watch_context.and_then(|read| read()) {
                text.push_str(&block);
            }
            if let Some(block) = attached_context {
                text.push_str(&block);
            }
            let diff = match (cached_diff, diff_project) {
                (Some(diff), _) => diff,
                (None, Some(project)) => project_git::load_side_working_diff(project)
                    .map_err(|error| format!("作業ツリーの差分を読み込めませんでした: {error}"))?,
                (None, None) => String::new(),
            };
            if discarded.load(Ordering::SeqCst) { return Ok(None); }
            let shared_diff = (!diff.is_empty()).then(|| {
                let mut hasher = DefaultHasher::new();
                diff.hash(&mut hasher);
                (diff_key, hasher.finish())
            }).filter(|shared| prev_shared_diff.as_ref() != Some(shared));
            if shared_diff.is_some() {
                text.push_str(&diff_context_block("作業ツリーの差分", &diff));
            }
            text.push_str(typed);
            if literal {
                client.send_prompt_with_options(thread, &LivePanel::prompt_parts(&text, &[]), options)?;
            } else {
                LivePanel::send_input_with_options(client, thread, &text, &[], options)?;
            }
            Ok(shared_diff)
        };
        let discarded = Arc::clone(&self.side.discarded);
        if literal || hisyocode_core::agent::parse_slash(&typed).is_none() {
            let baseline = self.side.session.as_ref().map_or(0, |session| {
                session.turns.iter().flat_map(|turn| &turn.items)
                    .filter(|item| matches!(item, TurnItem::UserMessage { .. })).count()
            }) + self.side.sent.len();
            self.side.sent.push((baseline, typed.clone()));
        }
        self.side.draft.clear();
        self.side.error = None;
        if let Some(thread) = self.side.thread.clone() {
            let options = self.side.key.as_ref().map(|key| self.thread_turn_options(key)).unwrap_or_default();
            let job = move || -> Result<RemoteCompletion, String> {
                let sent = send(client.as_ref(), &thread, &discarded, &typed, &options);
                Ok(Box::new(move |root| {
                    if let Some(result) = root.with_side_slot(&discarded, |root| {
                        if root.side.thread.as_ref() != Some(&thread) { return Ok(()); }
                        if let Some(shared) = sent.map_err(|error| root.restore_failed_side_send(typed, attached, error))? {
                            root.side.shared_diff = Some(shared);
                        }
                        Ok::<(), String>(())
                    }) {
                        result?;
                    }
                    Ok(())
                }))
            };
            return self.run_side_job("side.send", job);
        }
        let (provider, params) = start.expect("start parameters for a new side thread");
        self.side.starting = true;
        let job = move || -> Result<RemoteCompletion, String> {
            if discarded.load(Ordering::SeqCst) {
                return Ok(Box::new(|_| Ok(())));
            }
            let started = client.start(&provider, params.clone()).map(|thread| {
                let sent = send(client.as_ref(), &thread, &discarded, &typed, &Default::default());
                (thread, sent)
            });
            Ok(Box::new(move |root| {
                let mut started = Some(started);
                let applied_params = params.clone();
                let applied = root.with_side_slot(&discarded, |root| {
                    root.side.starting = false;
                    match started.take().expect("side start result") {
                        Ok((thread, sent)) => {
                            let meta = Self::fresh_thread_meta(&thread, &provider, &applied_params);
                            let preview = hisyocode_core::event_replay::session_from_events(&thread.0, Some(&meta), &[]);
                            let key = ThreadKey::of(&preview);
                            let permission = root.side.pending_permission.take().unwrap_or(applied_params.permission_mode);
                            root.save_thread_permission(key.clone(), permission);
                            root.mark_side_thread(key.clone(), true);
                            root.side.key = Some(key);
                            root.provisional_owned.insert(thread.0.clone(), meta.clone());
                            root.side.meta = Some(meta);
                            root.side.thread = Some(thread);
                            root.refresh_provisional_owned();
                            if let Some(shared) = sent.map_err(|error| root.restore_failed_side_send(typed, attached, error))? {
                                root.side.shared_diff = Some(shared);
                            }
                        }
                        Err(error) => return Err(root.restore_failed_side_send(typed, attached, error)),
                    }
                    Ok::<(), String>(())
                });
                if let Some(result) = applied {
                    result?;
                } else if let Some(Ok((thread, _))) = started.take() {
                    if discarded.load(Ordering::SeqCst) {
                        let meta = Self::fresh_thread_meta(&thread, &provider, &params);
                        let preview = hisyocode_core::event_replay::session_from_events(&thread.0, Some(&meta), &[]);
                        root.hide_discarded_side_thread(ThreadKey::of(&preview));
                        root.stop_discarded_side_thread(thread, false, Arc::clone(&discarded))?;
                    }
                }
                Ok(())
            }))
        };
        self.run_side_job("side.send", job)
    }

    fn restore_failed_side_send(&mut self, text: String, diff: Option<(String, String)>, error: String) -> String {
        self.side.sent.retain(|(_, sent)| sent != &text);
        *self.side.shared.lock().unwrap() = None;
        if self.side.pending_diff.is_none() { self.side.pending_diff = diff; }
        self.restore_side_draft(text);
        let error = format!("サイドセッションに送信できませんでした: {error}");
        self.side.error = Some(error.clone());
        error
    }

    fn run_side_job(&mut self, name: &'static str, job: impl FnOnce() -> Result<RemoteCompletion, String> + Send + 'static) -> Result<(), String> {
        if self.desktop_services {
            self.local_jobs.push((name, Box::new(job)));
            Ok(())
        } else {
            job()?(self)
        }
    }

    /// 新着イベントが届いたときにサイドの会話を組み直す。
    pub(crate) fn drive_side_session(&mut self) -> bool {
        if !self.side.open {
            return false;
        }
        if let Some(job) = &self.side.history_job {
            let Some(result) = job.poll() else { return false };
            self.side.history_job = None;
            return result.ok().flatten().is_some_and(|(seq, session)| self.apply_side_history(seq, session));
        }
        let (Some(thread), Some(meta)) = (self.side.thread.clone(), self.side.meta.clone()) else { return false };
        let since = self.side.last_seq;
        let loaded = self.side.session.is_some();
        let client = self.live.client();
        let fetch = move || {
            let window = client.events_since(&thread, since).ok()?;
            if window.events.is_empty() && loaded {
                return None;
            }
            let window = if since == 0 { window } else { client.events_since(&thread, 0).ok()? };
            let seq = window.events.last().map_or(0, |event| event.seq);
            let mut session = hisyocode_core::event_replay::session_from_events(&thread.0, Some(&meta), &window.events);
            session.id.0 = thread.0;
            Some((seq, session))
        };
        if !self.desktop_services {
            return fetch().is_some_and(|(seq, session)| self.apply_side_history(seq, session));
        }
        match super::refresh::ThreadJob::spawn_notifying("side.history", self.refresh.agent_job_wakeup(), move || Ok(fetch())) {
            Ok(job) => self.side.history_job = Some(job),
            Err(error) => self.side.error = Some(error),
        }
        false
    }

    fn apply_side_history(&mut self, seq: u64, session: Session) -> bool {
        self.side.last_seq = seq;
        let user_messages = session.turns.iter().flat_map(|turn| &turn.items)
            .filter(|item| matches!(item, TurnItem::UserMessage { .. })).count();
        self.side.sent.retain(|(baseline, _)| *baseline >= user_messages);
        self.side.session = Some(session);
        self.side.scroll.scroll_to_bottom();
        true
    }

    pub(in crate::root) fn side_session_key(&mut self, key: &str) -> Option<Result<(), String>> {
        if !self.side.open || self.focus != Focus::Side || self.palette.open || self.pending_confirm.is_some() {
            return None;
        }
        match key {
            "escape" if self.side.menu.is_some() => {
                self.side.menu = None;
                Some(Ok(()))
            }
            "enter" | "cmd-enter" | "ctrl-enter" if self.side.menu.is_some() => Some(Ok(())),
            "enter" | "cmd-enter" | "ctrl-enter" => Some(self.send_side_session()),
            "shift-enter" => {
                self.type_text("\n");
                Some(Ok(()))
            }
            "escape" => {
                self.close_side_session();
                Some(Ok(()))
            }
            _ => None,
        }
    }

    /// 列として出すのは設定・使用量の画面を除く。
    pub(in crate::root) fn side_session_shown(&self) -> bool {
        self.side.open && !self.settings.open && !self.usage_page.open
    }

    pub(in crate::root) fn render_side_toggle(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let theme = Theme::current();
        let open = self.side.open;
        icon_button("side-session-launcher", Icon::MessageCircle,
            self.label(if open { "サイドセッションをしまう" } else { "サイドセッション" }),
            ButtonVariant::Ghost, open, true, theme)
            .debug_selector(|| "side-session-launcher".into())
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.toggle_side_session();
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }))
            .into_any_element()
    }

    pub(in crate::root) fn render_side_panel(&self, width: f32, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let theme = Theme::current();
        let has_thread = self.side.thread.is_some();
        let place = self.side_place().0;
        let folder = place.file_name().and_then(|part| part.to_str()).unwrap_or_default().to_owned();
        let header = div().flex().items_center().flex_shrink_0().h(crate::theme::TOPBAR_H)
            .gap(crate::theme::SP_1).px(crate::theme::SP_3)
            .border_b_1().border_color(rgb(theme.line))
            .child(crate::theme::single_line("サイドセッション").flex_1().min_w_0()
                .text_size(crate::theme::TEXT_SM).font_weight(gpui::FontWeight::MEDIUM))
            .child(crate::theme::single_line(folder).id("side-session-folder")
                .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                .tooltip(crate::theme::tooltip(place.display().to_string())))
            .child(icon_button("side-session-new", Icon::Plus, "新しいスレッド", ButtonVariant::Ghost, false, has_thread || self.side.starting, theme)
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.new_side_session();
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            .child(icon_button("side-session-maximize", Icon::Maximize2, "最大化", ButtonVariant::Ghost, false, has_thread, theme)
                .debug_selector(|| "side-session-maximize".into())
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.last_error = root.maximize_side_session().err();
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            .child(icon_button("side-session-discard", Icon::X, "履歴を残さず閉じる", ButtonVariant::Ghost, false,
                has_thread || self.side.starting || self.side.pending_diff.is_some() || !self.side.draft.trim().is_empty(), theme)
                .debug_selector(|| "side-session-discard".into())
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.last_error = root.discard_side_session().err();
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })))
            .child(icon_button("side-session-close", Icon::Minus, "しまう", ButtonVariant::Ghost, false, true, theme)
                .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                    root.close_side_session();
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })));
        let providers = self.side_providers();
        let provider_button = if providers.is_empty() {
            div().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1]))
                .child("使える AI がありません").into_any_element()
        } else {
            let selected = self.side.provider.as_ref();
            let label = selected.map(|id| crate::live::provider_label(id.as_str()).to_owned());
            let mut button = crate::ui::button_shell("side-provider-button", ButtonVariant::Secondary,
                self.side.menu == Some(SideMenu::Provider), true, theme)
                .h(crate::theme::CONTROL_SM_H).px(crate::theme::SP_1_5).gap(crate::theme::SP_1);
            if let Some(label) = label.as_ref() {
                button = button.tooltip(crate::theme::tooltip(label.clone()));
            }
            if let Some(logo) = selected.and_then(|id| crate::ui::provider_logo(id.as_str(), px(14.))) {
                button = button.child(logo);
            } else if let Some(label) = label {
                button = button.child(crate::theme::single_line(label).text_size(crate::theme::TEXT_XS));
            }
            let button = button.child(icon(Icon::ChevronDown, px(14.), theme.fg[1]))
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.side.menu = if root.side.menu == Some(SideMenu::Provider) { None } else { Some(SideMenu::Provider) };
                    cx.notify();
                }));
            button.when(self.side.menu == Some(SideMenu::Provider), |button| {
                let rows = providers.iter().enumerate().map(|(index, provider)| {
                    let id = provider.0.clone();
                    let provider = provider.clone();
                    let selected = self.side.provider.as_ref() == Some(&provider);
                    crate::ui::menu_row_shell(("side-provider", index), true, theme)
                        .children(crate::ui::provider_logo(&id, px(16.)))
                        .child(crate::theme::single_line(crate::live::provider_label(&id).to_owned()).flex_1().min_w_0())
                        .children(selected.then(|| icon(Icon::Check, px(16.), theme.fg[0])))
                        .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                            root.choose_side_provider(provider.clone());
                            root.side.menu = None;
                            root.ensure_focus(cx).focus(window);
                            cx.notify();
                        }))
                }).collect::<Vec<_>>();
                button.child(crate::ui::trigger_popover(
                    gpui::Corner::BottomLeft,
                    crate::ui::popover_surface(theme).id("side-provider-menu").w(crate::theme::MENU_W_MIN)
                        .p(crate::theme::SP_1).flex().flex_col()
                        .on_mouse_down_out(cx.listener(|root, _: &gpui::MouseDownEvent, _, cx| {
                            root.side.menu = None;
                            cx.notify();
                        }))
                        .children(rows),
                    None,
                ))
            }).into_any_element()
        };
        let focused = self.focus == Focus::Side;
        let controls = self.render_side_controls(theme, cx);
        let input = div().p(crate::theme::SP_2).border_t_1().border_color(rgb(theme.line)).child(
            crate::ui::input_shell("side-session-field", focused, false, theme)
                .flex().flex_col().gap(crate::theme::SP_1).px(crate::theme::SP_2).py(crate::theme::SP_1_5)
                .child(div().w_full().min_w_0().max_h(px(120.)).overflow_hidden()
                    .child(input_field(&self.text_input, InputField::Side,
                        &self.side.draft, "指示を入力", cx)))
                .children(self.side.pending_diff.as_ref().map(|(title, _)| {
                    div().flex().items_center().gap(crate::theme::SP_1)
                        .child(crate::theme::single_line(format!("差分を添付 · {title}")).min_w_0()
                            .text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1])))
                        .child(icon_button("side-pending-diff-clear", Icon::X, "添付した差分を外す", ButtonVariant::Ghost, false, true, theme)
                            .debug_selector(|| "side-pending-diff-clear".into())
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.side.pending_diff = None;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })))
                }))
                .child(div().w_full().flex().items_center().gap(crate::theme::SP_1)
                    .child(self.render_side_watch(theme, cx))
                    .child(self.render_side_diff_watch(theme, cx))
                    .child(div().flex_1().min_w_0())
                    .child(div().flex().items_center().gap(crate::theme::SP_1).min_w_0()
                        .child(provider_button)
                        .child(controls)
                        .child(icon_button("side-session-send", Icon::Send, "送信", ButtonVariant::Primary, false,
                            !self.side.draft.trim().is_empty() && self.side.provider.is_some(), theme)
                            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                                root.last_error = root.send_side_session().err();
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })))))
                .on_mouse_down(gpui::MouseButton::Left, cx.listener(|root, _: &gpui::MouseDownEvent, window, cx| {
                    root.focus = Focus::Side;
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                })),
        );
        div().id("side-session-panel").debug_selector(|| "side-session-panel".into())
            .relative().w(px(width)).h_full().min_h_0().flex_shrink_0().flex().flex_col()
            .bg(rgb(theme.bg[0])).text_color(rgb(theme.fg[0])).occlude()
            .on_mouse_move(cx.listener(|root, event: &gpui::MouseMoveEvent, window, cx| {
                if root.drag_side_session(event, window) { cx.notify(); }
            }))
            .on_mouse_up(gpui::MouseButton::Left, cx.listener(|root, _, _, cx| {
                root.finish_side_session_drag();
                cx.notify();
            }))
            .child(div().absolute().left_0().top_0().bottom_0().w(px(1.)).bg(rgb(theme.line)))
            .child(
                div()
                    .id("side-session-resize")
                    .debug_selector(|| "side-session-resize".into())
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left_0()
                    .w(crate::theme::SP_1)
                    .cursor(gpui::CursorStyle::ResizeLeftRight)
                    .hover(|edge| edge.bg(rgb(theme.line_strong)))
                    .on_mouse_down(
                        gpui::MouseButton::Left,
                        cx.listener(move |root, event: &gpui::MouseDownEvent, _, _| {
                            root.begin_side_session_drag(event.position.x, width)
                        }),
                    ),
            )
            .child(header)
            .child(div().id("side-session-body").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.side.scroll)
                .px(crate::theme::SP_3).py(crate::theme::SP_2)
                .child(self.render_side_transcript(width, theme, cx)))
            .child(input)
    }

    fn render_side_watch(&self, theme: Theme, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let on = self.fill.prefs.side.watch;
        let title = self.side_watched_key().and_then(|key| self.sidebar_session(&key))
            .map(|session| self.presented_title(session).to_owned());
        let tooltip = match (on, title) {
            (true, Some(title)) => format!("開いているセッションを見る · {title}"),
            _ => "開いているセッションを見る".into(),
        };
        crate::ui::icon_button("side-session-watch", if on { Icon::Eye } else { Icon::EyeOff }, tooltip,
            ButtonVariant::Ghost, on, true, theme)
            .debug_selector(|| "side-session-watch".into())
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.toggle_side_watch();
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }))
    }

    fn render_side_diff_watch(&self, theme: Theme, cx: &mut Context<Self>) -> gpui::Stateful<gpui::Div> {
        let on = self.fill.prefs.side.watch_diff;
        let label = "作業ツリーの差分も添える";
        let tooltip = self.side_watches_diff().then(|| self.working_diff_count()).flatten()
            .map_or_else(|| label.to_owned(), |count| format!("{label} · {count} 件"));
        icon_button("side-session-watch-diff", Icon::FileDiff, tooltip, ButtonVariant::Ghost, on, true, theme)
            .debug_selector(|| "side-session-watch-diff".into())
            .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                root.toggle_side_diff_watch();
                root.ensure_focus(cx).focus(window);
                cx.notify();
            }))
    }

    fn render_side_controls(&self, theme: Theme, cx: &mut Context<Self>) -> gpui::Div {
        let Some(provider) = self.side.provider.as_ref() else { return div(); };
        let (_, location) = self.side_place();
        let values = self.side_values(provider, &location);
        let catalog = self.models.get(provider.as_str(), &location);
        let mut row = div().flex().items_center().gap(crate::theme::SP_1).min_w_0();

        let model_label = values.model.as_ref().map(|model| model.display_name().to_owned())
            .or_else(|| values.model_id.clone()).unwrap_or_else(|| "モデル".into());
        let model_menu = if let Some(list) = catalog {
            if list.state == ModelState::Loading {
                vec![crate::ui::menu_row("side-model-loading", None, "読み込み中", false, false, theme)]
            } else if list.models.is_empty() {
                vec![crate::ui::menu_row("side-model-failure", None,
                    list.failure_label().unwrap_or_else(|| "モデル一覧を取得できませんでした".into()), false, false, theme)]
            } else {
                list.models.iter().enumerate().map(|(index, model)| {
                    let id = model.id.clone();
                    crate::ui::menu_row(("side-model", index), None, model.display_name().to_owned(),
                        values.model_id.as_deref().is_some_and(|current| model.matches_id(current)), true, theme)
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.set_side_model(Some(id.clone()));
                            root.side.menu = None;
                            cx.notify();
                        }))
                }).collect()
            }
        } else {
            vec![crate::ui::menu_row("side-model-loading", None, "読み込み中", false, false, theme)]
        };
        row = row.child(
            crate::ui::compact_button("side-model-button", &model_label, ButtonVariant::Secondary,
                self.side.menu == Some(SideMenu::Model), true, theme)
                .min_w_0().flex_shrink()
                .tooltip(crate::theme::tooltip(model_label.clone()))
                .relative().child(icon(Icon::ChevronDown, px(14.), theme.fg[1]))
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.side.menu = if root.side.menu == Some(SideMenu::Model) { None } else { Some(SideMenu::Model) };
                    cx.notify();
                }))
                .when(self.side.menu == Some(SideMenu::Model), |button| {
                    button.child(crate::ui::trigger_popover(
                        gpui::Corner::BottomLeft,
                        crate::ui::popover_surface(theme).id("side-model-menu").w(crate::theme::MENU_W_MIN)
                            .p(crate::theme::SP_1).flex().flex_col().overflow_y_scroll()
                            .on_mouse_down_out(cx.listener(|root, _: &gpui::MouseDownEvent, _, cx| {
                                root.side.menu = None;
                                cx.notify();
                            }))
                            .children(model_menu),
                        None,
                    ))
                }),
        );

        if let Some(model) = values.model.as_ref().filter(|model| !model.efforts.is_empty()) {
            let effort_id = values.effort.clone().unwrap_or_default();
            let effort_label = if effort_id.is_empty() { "思考量".into() } else { side_effort_label(model, &effort_id) };
            let effort_rows = model.efforts.iter().enumerate().map(|(index, effort)| {
                let effort = effort.clone();
                let label = side_effort_label(model, &effort);
                crate::ui::menu_row(("side-effort", index), None, label, effort == effort_id, true, theme)
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        root.set_side_effort(effort.clone());
                        root.side.menu = None;
                        cx.notify();
                    }))
            }).collect::<Vec<_>>();
            row = row.child(
                crate::ui::compact_button("side-effort-button", &effort_label, ButtonVariant::Secondary,
                    self.side.menu == Some(SideMenu::Effort), true, theme)
                    .flex_shrink_0()
                    .relative().child(icon(Icon::ChevronDown, px(14.), theme.fg[1]))
                    .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                        root.side.menu = if root.side.menu == Some(SideMenu::Effort) { None } else { Some(SideMenu::Effort) };
                        cx.notify();
                    }))
                    .when(self.side.menu == Some(SideMenu::Effort), |button| {
                        button.child(crate::ui::trigger_popover(
                            gpui::Corner::BottomLeft,
                            crate::ui::popover_surface(theme).id("side-effort-menu").w(crate::theme::MENU_W_MIN)
                                .p(crate::theme::SP_1).flex().flex_col()
                                .on_mouse_down_out(cx.listener(|root, _: &gpui::MouseDownEvent, _, cx| {
                                    root.side.menu = None;
                                    cx.notify();
                                }))
                                .children(effort_rows),
                            None,
                        ))
                    }),
            );
        }

        let allowed = hisyocode_core::providers::mode_filter::allowed(
            hisyocode_core::providers::mode_filter::declared_for(provider.as_str()).as_deref(),
        );
        let permission_label = crate::composer::permission_label(Some(provider.as_str()), &values.permission);
        let permission_rows = allowed.iter().enumerate().map(|(index, mode)| {
            let mode = mode.clone();
            let label = crate::composer::permission_label(Some(provider.as_str()), &mode);
            crate::ui::menu_row(("side-permission", index), None, label, mode == values.permission, true, theme)
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.set_side_permission(mode.clone());
                    root.side.menu = None;
                    cx.notify();
                }))
        }).collect::<Vec<_>>();
        row.child(
            crate::ui::button_shell("side-permission-button", ButtonVariant::Secondary,
                self.side.menu == Some(SideMenu::Permission), true, theme)
                .h(crate::theme::CONTROL_SM_H).px(crate::theme::SP_1_5).flex_shrink_0()
                .tooltip(crate::theme::tooltip(permission_label))
                .child(icon(crate::root::composer_controls::permission_icon(&values.permission), px(14.), theme.fg[1]))
                .relative().child(icon(Icon::ChevronDown, px(14.), theme.fg[1]))
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.side.menu = if root.side.menu == Some(SideMenu::Permission) { None } else { Some(SideMenu::Permission) };
                    cx.notify();
                }))
                .when(self.side.menu == Some(SideMenu::Permission), |button| {
                    button.child(crate::ui::trigger_popover(
                        gpui::Corner::BottomLeft,
                        crate::ui::popover_surface(theme).id("side-permission-menu").w(crate::theme::MENU_W_MIN)
                            .p(crate::theme::SP_1).flex().flex_col()
                            .on_mouse_down_out(cx.listener(|root, _: &gpui::MouseDownEvent, _, cx| {
                                root.side.menu = None;
                                cx.notify();
                            }))
                            .children(permission_rows),
                        None,
                    ))
                }),
        )
    }

    fn render_side_transcript(&self, width: f32, theme: Theme, cx: &mut Context<Self>) -> gpui::Div {
        let column = div().w_full().min_w_0().flex().flex_col().gap(crate::theme::SP_2).text_size(crate::theme::TEXT_SM);
        let note = |text: String| div().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.fg[1])).child(text);
        let user_bubble = |text: String| div().w_full().min_w_0().flex().justify_end().child(
            div().min_w_0().max_w(px(width * 0.8)).px(crate::theme::SP_2_5).py(crate::theme::SP_1_5)
                .rounded(crate::theme::R_MD).bg(rgb(theme.bg[2])).child(text));
        let Some(session) = &self.side.session else {
            let mut column = column;
            for (_, text) in &self.side.sent {
                column = column.child(user_bubble(text.clone()));
            }
            if self.side.starting {
                column = column.child(note("起動中…".into()));
            }
            return column.children(self.side.error.clone().map(|error| div().text_size(crate::theme::TEXT_XS)
                .text_color(rgb(theme.danger)).child(error)));
        };
        let mut column = column;
        for (turn_index, turn) in session.turns.iter().enumerate() {
            let mut tools = 0;
            for (item_index, item) in turn.items.iter().enumerate() {
                match item {
                    TurnItem::UserMessage { text } => {
                        let text = side_input(text);
                        if text.is_empty() { continue; }
                        column = column.child(user_bubble(text.to_owned())
                            .debug_selector(move || format!("side-user-bubble-{turn_index}-{item_index}")));
                    }
                    TurnItem::AssistantMessage { text } => {
                        if tools > 0 {
                            column = column.child(note(format!("ツール {tools} 件")));
                            tools = 0;
                        }
                        if let Some(body) = super::github_panel::body(text, theme, &format!("side-reply-{turn_index}-{item_index}")) {
                            column = column.child(body.debug_selector(move || format!("side-reply-{turn_index}-{item_index}")));
                        }
                    }
                    TurnItem::Error { message, .. } => {
                        column = column.child(div().text_size(crate::theme::TEXT_XS).text_color(rgb(theme.danger)).child(message.clone()));
                    }
                    TurnItem::Command { .. } | TurnItem::FileChange { .. } | TurnItem::McpCall { .. }
                    | TurnItem::OtherTool { .. } => tools += 1,
                    _ => {}
                }
            }
            if tools > 0 {
                column = column.child(note(format!("ツール {tools} 件")));
            }
        }
        for (sent_index, (_, text)) in self.side.sent.iter().enumerate() {
            column = column.child(user_bubble(text.clone())
                .debug_selector(move || format!("side-sent-bubble-{sent_index}")));
        }
        if self.side.waiting_approval() {
            column = column.child(div().flex().items_center().gap(crate::theme::SP_2)
                .child(note("許可を待っています".into()))
                .child(crate::ui::compact_button("side-session-approve", "最大化して答える", ButtonVariant::Secondary, false, true, theme)
                    .on_click(cx.listener(|root, _: &ClickEvent, window, cx| {
                        root.last_error = root.maximize_side_session().err();
                        root.ensure_focus(cx).focus(window);
                        cx.notify();
                    }))));
        } else if self.side.busy() {
            column = column.child(note("考え中…".into()));
        }
        column.children(self.side.error.clone().map(|error| div().text_size(crate::theme::TEXT_XS)
            .text_color(rgb(theme.danger)).child(error)))
    }
}

#[cfg(test)]
mod tests;
