//! 箱で埋められる欠けのコマンドと状態。RootView の dispatch から呼ぶ。

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use hisyocode_core::agent::{ProviderId, RateLimitSnapshot};
#[cfg(test)]
use hisyocode_core::agent::UsageState;
use hisyocode_core::desktop::announce::{TurnNotice, TurnNoticeKind};
use hisyocode_core::session::{PlanStep, Session};
use hisyocode_core::threads::ThreadKey;

use crate::root::{Focus, RootView};
use crate::session_list::{AttentionReason, RowStatus};
use crate::screen_reader::ScreenReader;

#[derive(Debug)]
pub struct FillState {
    pub announcement: Option<String>,
    pub clipboard: Option<String>,
    pub status: Option<String>,
    pub usage: Option<String>,
    pub review_guide: Option<String>,
    pub env_settings: Option<String>,
    pub detail_cards: Option<String>,
    pub pin_drag: Option<String>,
    pub prefs: hisyocode_core::ui_prefs::UiPrefs,
    pub sidebar: hisyocode_core::settings::sidebar_layout::SidebarLayout,
    /// 詳細カードを作ったときのスレッド。選択が変わったら出さない。
    pub cards_for: Option<String>,
    pub announced_sel: Option<String>,
    turn_announcements: BTreeMap<ThreadKey, TurnAnnouncement>,
    turn_announcement_sources: BTreeSet<String>,
    pub(super) screen_reader: ScreenReader,
}

impl Default for FillState {
    fn default() -> Self {
        Self {
            announcement: None,
            clipboard: None,
            status: None,
            usage: None,
            review_guide: None,
            env_settings: None,
            detail_cards: None,
            pin_drag: None,
            prefs: hisyocode_core::ui_prefs::UiPrefs::default(),
            sidebar: hisyocode_core::settings::sidebar_layout::SidebarLayout::default(),
            cards_for: None,
            announced_sel: None,
            turn_announcements: BTreeMap::new(),
            turn_announcement_sources: BTreeSet::new(),
            screen_reader: ScreenReader::default(),
        }
    }
}

impl FillState {
    pub fn load() -> Self {
        Self::load_from(&home())
    }

    pub(crate) fn load_from(home: &Path) -> Self {
        let mut this = Self::default();
        this.prefs = hisyocode_core::ui_prefs::load(home);
        this.sidebar = hisyocode_core::settings::sidebar_layout::load(home);
        this
    }

    /// 操作の結果を 1 行で出す。案内（状態変化の読み上げ文）とは別の欄。
    pub(crate) fn note(&mut self, text: impl Into<String>) {
        self.status = Some(text.into());
    }

    pub(crate) fn announce_error(&mut self, error: &str) {
        self.announce(hisyocode_core::i18n::format_error(
            self.prefs.language,
            &hisyocode_core::desktop::announce::error(error),
        ));
    }

    /// 状態が変わったときの案内。スクリーンリーダー向けの文を画面にも出す。
    pub(crate) fn announce(&mut self, text: impl Into<String>) {
        self.announcement = Some(text.into());
    }
}

fn home() -> PathBuf {
    hisyocode_core::sys::home_dir()
}

fn query(root: &RootView) -> String {
    root.palette_query()
}

pub(super) type TurnEvent = (ThreadKey, (u64, u64), TurnNotice);

#[derive(Debug, Default)]
struct TurnAnnouncement {
    active: bool,
    // A live snapshot can show Running before its start record reaches the UI.
    awaiting_start: bool,
    started_by_event: bool,
    pending: BTreeSet<String>,
    active_turn: Option<String>,
    last_failed_turn: Option<String>,
    previous_event: Option<TurnNoticeKind>,
}

impl TurnAnnouncement {
    fn observe(
        &mut self,
        status: RowStatus,
        pending: BTreeSet<String>,
        events: Vec<(usize, TurnNotice)>,
        initial: bool,
        detect_start_from_status: bool,
    ) -> Vec<(usize, TurnNotice)> {
        use TurnNoticeKind::*;

        let mut notices = Vec::new();
        let mut terminal_event = false;
        let mut saw_start = false;
        let batch_has_fatal_error = events.iter().any(|(_, notice)| notice.kind == FatalError);
        let mut events = events.into_iter();
        while let Some((order, notice)) = events.next() {
            let previous = self.previous_event.replace(notice.kind);
            let turn_id = notice.turn_id.as_ref();
            match notice.kind {
                Started => {
                    // Claude can emit a start and failed completion for a turn
                    // that already reported a fatal error before starting.
                    if batch_has_fatal_error
                        && previous == Some(FatalError)
                        && turn_id.is_some()
                        && self.active_turn.is_none()
                        && events.as_slice().iter().any(|(_, later)| {
                            later.kind == Failed && later.turn_id.as_ref() == turn_id
                        })
                    {
                        self.last_failed_turn = notice.turn_id;
                        continue;
                    }
                    self.last_failed_turn = None;
                    self.active_turn.clone_from(&notice.turn_id);
                    saw_start = true;
                    self.started_by_event = true;
                    terminal_event = false;
                    if std::mem::take(&mut self.awaiting_start) {
                        continue;
                    }
                }
                Completed | Failed => {
                    if notice.kind == Failed && turn_id.is_some() && turn_id == self.last_failed_turn.as_ref() {
                        continue;
                    }
                    let ends_active_turn = self.active_turn.is_none() || turn_id == self.active_turn.as_ref();
                    if ends_active_turn {
                        self.active_turn = None;
                        self.awaiting_start = false;
                        self.started_by_event = false;
                        terminal_event = true;
                    }
                    if notice.kind == Failed {
                        self.last_failed_turn.clone_from(&notice.turn_id);
                        if ends_active_turn && previous == Some(FatalError) {
                            continue;
                        }
                    }
                }
                FatalError => {
                    if matches!(previous, Some(Failed | FatalError)) {
                        self.previous_event = previous;
                        continue;
                    }
                    self.awaiting_start = false;
                    self.started_by_event = false;
                    terminal_event = true;
                }
                NeedsInput => {}
            }
            notices.push((order, notice));
        }
        let active = matches!(status, RowStatus::Running | RowStatus::Attention(AttentionReason::Pending { .. }));
        if detect_start_from_status && active && !self.active && !self.started_by_event && !terminal_event {
            if !initial && status == RowStatus::Running {
                notices.push((usize::MAX, TurnNotice::new(Started, None)));
                self.awaiting_start = true;
            }
        } else if !active && self.active {
            self.awaiting_start = false;
            if !saw_start {
                self.started_by_event = false;
            }
        }
        if !initial && pending.difference(&self.pending).next().is_some() {
            notices.push((usize::MAX, TurnNotice::new(NeedsInput, None)));
        }
        self.pending = pending;
        self.active = active;
        notices
    }
}

impl FillState {
    pub(super) fn reset_hermes_announcements(&mut self) {
        self.turn_announcement_sources.remove("hermes");
    }

    pub(super) fn sync_screen_reader_setting(&mut self) {
        if !self.prefs.screen_reader_announce {
            self.turn_announcements.clear();
            self.turn_announcement_sources.clear();
            self.screen_reader.stop();
        }
    }
}

impl RootView {
    pub fn sync_announce(&mut self) -> bool {
        self.sync_turn_announcements(Vec::new())
    }

    pub(super) fn sync_turn_announcements(&mut self, mut events: Vec<TurnEvent>) -> bool {
        let selected = self.displayed_key();
        let selection = (self.fill.announced_sel.as_ref() != selected.as_ref().map(|key| &key.0))
            .then(|| self.displayed_turn())
            .flatten()
            .map(|(title, status)| format!("{}。{}", hisyocode_core::desktop::announce::thread_selected(title), status.text()));
        self.fill.announced_sel = selected.as_ref().map(|key| key.0.clone());
        let mut selected_message = None;

        if self.fill.prefs.screen_reader_announce {
            let mut previous = std::mem::take(&mut self.fill.turn_announcements);
            let mut sources = std::mem::take(&mut self.fill.turn_announcement_sources);
            let mut current = BTreeMap::new();
            let mut messages = Vec::new();
            events.sort_by_key(|(_, marker, _)| *marker);
            let mut by_thread = BTreeMap::<_, Vec<_>>::new();
            for (order, (key, _, notice)) in events.into_iter().enumerate() {
                let key = self.thread_anchor(&key);
                by_thread.entry(key).or_default().push((order, notice));
            }
            let mut observe = |initial: bool, key: ThreadKey, status, pending, allow_status_start, title: &dyn Fn() -> String| {
                let before = previous.remove(&key).filter(|_| !initial);
                let detect_start_from_status = before.is_none() || allow_status_start;
                let mut state = before.unwrap_or_default();
                let events = if initial { Vec::new() } else { by_thread.remove(&key).unwrap_or_default() };
                // Keep the source order of committed events across conversations.
                let notices = state.observe(status, pending, events, initial, detect_start_from_status);
                if !notices.is_empty() && !self.thread_muted(&key) {
                    let title = title();
                    for (order, notice) in notices {
                        // Keep each turn transition in the speech queue.
                        let replace_key = (notice.kind == TurnNoticeKind::NeedsInput).then(|| key.0.clone());
                        let message = notice.message(&title);
                        if selected.as_ref() == Some(&key) {
                            selected_message = Some(message.clone());
                        }
                        messages.push((order, replace_key, message));
                    }
                }
                current.insert(key, state);
            };
            if !self.initial_list_pending() {
                let initial = sources.insert("local".into());
                for session in &self.list.sessions {
                    let key = ThreadKey::of(session);
                    if !self.is_thread_anchor(&key) {
                        continue;
                    }
                    let pending = self.local_pending_ids(session);
                    observe(initial, key, self.local_row_status(session), pending, false, &|| self.presented_title(session).to_owned());
                }
            }
            for remote in self.remotes.iter().filter(|remote| remote.connected()) {
                let initial = sources.insert(format!("remote:{}", remote.remote.id));
                for thread in &remote.panel.threads {
                    let id = &thread.thread_id;
                    let pending = remote.panel.pending.iter().filter(|(thread, _)| thread == id)
                        .map(|(_, request)| request.id.clone()).collect();
                    observe(initial, remote.key(id), remote.thread_status(id), pending, remote.session(id).is_none(), &|| {
                        remote.session(id).map(crate::session_list::display_title)
                            .or(thread.prompt_title.as_deref()).unwrap_or(&id.0).to_owned()
                    });
                }
            }
            if self.hermes.has_listing() {
                let initial = sources.insert("hermes".into());
                for (key, title, status) in self.hermes.turn_statuses() {
                    observe(initial, key, status, BTreeSet::new(), true, &|| title.to_owned());
                }
            }
            self.fill.turn_announcement_sources = sources;
            for (key, state) in previous {
                if let Some((peer, _)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
                    if self.remotes.iter().any(|remote| remote.remote.id == peer && !remote.connected()) {
                        current.insert(key, state);
                    }
                }
            }
            self.fill.turn_announcements = current;
            messages.sort_by_key(|(order, _, _)| *order);
            self.fill.screen_reader.send(self.desktop_services, messages.into_iter().map(|(_, key, message)| (key, message)).collect());
        } else {
            self.fill.turn_announcements.clear();
        }

        if let Some(text) = selection.or(selected_message) {
            self.fill.announce(text);
            true
        } else {
            false
        }
    }

    pub fn dispatch_fill(&mut self, command: &str) -> Option<Result<(), String>> {
        let result = match command {
            "thread.snoozeUntilReset" => self.snooze_until_reset(),
            "features.toggleWorking" => self.toggle_working(),
            "features.toggleSendKey" => self.toggle_send_key(),
            "side.toggleCarryOver" => {
                self.fill.prefs.side.carry_over ^= true;
                if !self.fill.prefs.side.carry_over {
                    self.carry_side_owner_to_displayed_thread();
                }
                self.save_ui_preferences().map(|()| {
                    self.fill.note(if self.fill.prefs.side.carry_over {
                        "スレッドを切り替えてもサイドセッションを引き継ぎます"
                    } else {
                        "スレッドごとに別のサイドセッションにします"
                    });
                })
            }
            "git.toggleKeepDefaultFresh" => {
                self.fill.prefs.keep_default_fresh ^= true;
                self.save_ui_preferences()
            }
            "git.toggleStripAiCoauthor" => {
                self.fill.prefs.strip_ai_coauthors ^= true;
                self.save_ui_preferences()
            }
            "features.toggleFinishArchive" => {
                self.fill.prefs.finish_archive.enabled ^= true;
                self.finish_archive.clear();
                self.save_ui_preferences()
            }
            "features.toggleCacheCompact" => {
                self.fill.prefs.cache_compact.enabled ^= true;
                self.save_ui_preferences()
            }
            "features.toggleCodexCacheCompact" => {
                self.fill.prefs.cache_compact.codex_enabled ^= true;
                self.save_ui_preferences()
            }
            "features.toggleOpenCodeCacheCompact" => {
                self.fill.prefs.cache_compact.opencode_enabled ^= true;
                self.save_ui_preferences()
            }
            "features.toggleAntigravityCacheCompact" => {
                self.fill.prefs.cache_compact.antigravity_enabled ^= true;
                self.save_ui_preferences()
            }
            "detail.cards" => self.refresh_detail_cards(),
            "preset.save" => self.save_preset(),
            "preset.apply" => self.apply_preset(),
            "preset.list" => self.list_presets(),
            "fallback.set" => self.set_limit_fallback(),
            "fallback.list" => self.list_limit_fallbacks(),
            "folder.recent" => self.list_recent_folders(),
            "thread.pickFolder" => self.pick_folder(),
            "thread.pickFanout" => self.pick_fanout(),
            "defaults.show" => self.show_defaults(),
            "defaults.set" => self.set_defaults(),
            "composer.citeTerminal" => self.cite_terminal(),
            "composer.citePreview" => self.cite_preview(),
            "composer.toggleSteer" => self.toggle_steer(),
            "composer.toggleAutoCompact" => self.toggle_claude_auto_compact(),
            "composer.toggleWysiwyg" => self.toggle_composer_wysiwyg(),
            "thread.resumeAtReset" => self.resume_at_reset(),
            "diff.turn" => self.show_turn_diff(),
            "git.compare" => self.show_branch_compare(),
            "file.markSeen" => self.mark_seen(),
            "file.unmarkSeen" => self.unmark_seen(),
            "review.guide" => self.show_review_guide(),
            "provider.login" => self.login_provider(),
            "instance.list" => self.list_instances(),
            "acp.add" => self.add_acp_agent(),
            "acp.remove" => self.remove_acp_agent(),
            "acp.list" => self.list_acp_agents(),
            "instance.upsert" => self.upsert_instance(),
            "instance.remove" => self.remove_instance(),
            "file.openEditor" => self.open_in_editor(),
            "file.reveal" => self.reveal_file(),
            "panel.popout" => {
                self.request_toggle_popout();
                Ok(())
            }
            "panel.lsp" => {
                self.show_lsp_panel();
                Ok(())
            }
            "lsp.restart" => {
                self.request_lsp_command("lsp.restart");
                Ok(())
            }
            "lsp.stopAll" => {
                self.request_lsp_command("lsp.stopAll");
                Ok(())
            }
            "reader.splitRight" => {
                self.fill.prefs.popout.split_open = true;
                self.fill.prefs.popout.split_axis = hisyocode_core::ui_prefs::SplitAxisPref::Horizontal;
                self.request_reader_command("reader.splitRight");
                Ok(())
            }
            "reader.closeSplit" => {
                self.fill.prefs.popout.split_open = false;
                self.request_reader_command("reader.closeSplit");
                Ok(())
            }
            "reader.gotoDefinition"
            | "reader.openDefinitionSplit"
            | "reader.findReferences"
            | "reader.hover"
            | "reader.symbols"
            | "reader.back"
            | "reader.forward" => {
                self.request_reader_command(command);
                Ok(())
            }
            "job.add" => self.add_job(),
            "job.assign" => self.assign_job(),
            "job.done" => self.done_job(),
            "job.list" => self.list_jobs(),
            "usage.byModel" => self.show_usage_by_model(),
            "env.show" => self.show_env_settings(),
            "env.set" => self.set_env_setting(),
            "sidebar.widen" => self.resize_sidebar(24),
            "sidebar.narrow" => self.resize_sidebar(-24),
            "update.check" => self.request_app_update(false),
            "update.install" => self.request_app_update(true),
            "thread.pinDrag" => self.start_pin_drag(),
            "thread.pinDrop" => self.drop_pin(),
            "voice.toggle" => self.toggle_voice(),
            "voice.conversation" => {
                self.toggle_voice_conversation();
                Ok(())
            }
            "voice.conversationAutoSend" => {
                self.fill.prefs.voice.conversation_auto_send = !self.fill.prefs.voice.conversation_auto_send;
                self.save_ui_preferences()
            }
            "voice.download" => self.download_voice_model(),
            "voice.vocabulary" => self.set_voice_vocabulary(),
            "focus.cycle" => self.cycle_focus(),
            "composer.cyclePermission" => self.cycle_allowed_permission(),
            _ => return None,
        };
        Some(result)
    }

    fn selected_limit_snapshots(&self) -> impl Iterator<Item = &RateLimitSnapshot> {
        self.list.selected_session()
            .and_then(|session| self.local_thread_limit(session))
            .map(|limit| limit.snapshot)
            .into_iter()
    }

    fn snooze_until_reset(&mut self) -> Result<(), String> {
        let now = self.sidebar.now_ms;
        let until = self.selected_limit_snapshots()
            .filter_map(|snapshot| hisyocode_core::providers::limit_actions::snooze_until_reset(&snapshot.windows, now).ok())
            .min().ok_or("リセット時刻がありません")?;
        let key = self.selected_key().ok_or("未選択")?;
        self.sidebar.snooze_until(&self.list.sessions, &key, until)?;
        self.fill.note(format!("リセットまでスヌーズ（{}）", hisyocode_core::session::remaining_time(until, now)));
        Ok(())
    }

    fn toggle_send_key(&mut self) -> Result<(), String> {
        self.fill.prefs.shift_enter_sends = !self.fill.prefs.shift_enter_sends;
        self.save_ui_preferences()?;
        self.fill.note(if self.fill.prefs.shift_enter_sends {
            "Shift+Enter で送信、Enter で改行"
        } else {
            "Enter で送信、Shift+Enter で改行"
        });
        Ok(())
    }

    fn toggle_working(&mut self) -> Result<(), String> {
        self.fill.prefs.show_working = !self.fill.prefs.show_working;
        let value = self.fill.prefs.show_working;
        self.save_state_file("preferences.working.save", move || {
            hisyocode_core::settings_catalog::update(|| {
                let home = home();
                let mut prefs = hisyocode_core::ui_prefs::load(&home);
                prefs.show_working = value;
                hisyocode_core::ui_prefs::save(&home, &prefs)
            })
        })?;
        self.fill.note(if self.fill.prefs.show_working {
            "実行中の見出しを表示"
        } else {
            "実行中の見出しを非表示"
        });
        Ok(())
    }

    pub fn refresh_detail_cards(&mut self) -> Result<(), String> {
        let mut lines = Vec::new();
        if let Some(port) = self.settings.listen_port() {
            lines.push(format!("サーバーポート {port}"));
        }
        if let Some(cwd) = self.active_cwd().filter(|_| {
            self.remote_selected.is_none() && !self.displaying_hermes() && !self.displaying_web_plugin()
        }) {
            let mut repos = Vec::new();
            for repo in hisyocode_core::project::project_repos::list(&cwd) {
                if repo.excluded {
                    repos.push(format!("- {}（除外）", repo.path.display()));
                    continue;
                }
                let changes = hisyocode_core::git::checkpoint::working_changes(&repo.path);
                if !changes.is_empty() {
                    repos.push(format!(
                        "- {}: {}",
                        repo.path.display(),
                        hisyocode_core::git::turn_diff::format_working(&changes)
                    ));
                }
            }
            if !repos.is_empty() {
                lines.push("リポジトリ別変更".into());
                lines.extend(repos);
            }
        }
        if lines.is_empty() {
            self.fill.detail_cards = None;
            self.fill.cards_for = None;
        } else {
            self.fill.detail_cards = Some(lines.join("\n"));
            self.fill.cards_for = self.displayed_key().map(|key| key.0);
            self.fill.note("詳細カードを出しました");
        }
        Ok(())
    }

    fn save_preset(&mut self) -> Result<(), String> {
        let raw = query(self);
        let (name, instructions) = match raw.split_once('=') {
            Some((name, text)) => (name.trim(), Some(text.trim().to_owned())),
            None => (raw.trim(), None),
        };
        let name = if name.is_empty() { "default" } else { name };
        let mut preset = self.preset_from_choice(name);
        preset.instructions = instructions.unwrap_or_else(|| {
            hisyocode_core::settings::presets::list(&home())
                .into_iter()
                .find(|row| row.name == name)
                .map(|row| row.instructions)
                .unwrap_or_default()
        });
        self.manual_command("preferences.preset.save", move || {
            let name = preset.name.clone();
            hisyocode_core::settings::presets::upsert(&home(), preset)?;
            Ok(name)
        }, |root, name| { root.fill.note(format!("プリセットを保存しました: {name}")); Ok(()) })
    }

    fn apply_preset(&mut self) -> Result<(), String> {
        let name = query(self);
        let preset = hisyocode_core::settings::presets::list(&home())
            .into_iter()
            .find(|row| row.name == name.trim())
            .ok_or("プリセットがありません")?;
        self.open_new_thread()?;
        self.apply_preset_choice(&preset);
        self.fill.note(format!("プリセットを適用しました: {}", preset.name));
        Ok(())
    }

    fn set_limit_fallback(&mut self) -> Result<(), String> {
        // `claude accounts=sub,既定 models=sonnet`。「既定」は既定のアカウント。値を空にすると解除する。
        let raw = query(self);
        let mut parts = raw.split_whitespace();
        let provider = parts.next().ok_or("プロバイダーがありません")?;
        let mut rule = hisyocode_core::providers::limit_fallback::Rule { provider: provider.into(), ..Default::default() };
        for part in parts {
            let (key, value) = part.split_once('=').ok_or("key=value の形で入力してください")?;
            let values = value.split(',').map(str::trim).filter(|item| !item.is_empty());
            match key {
                "accounts" => rule.accounts = values.map(|name| if name == "既定" { String::new() } else { name.into() }).collect(),
                "models" => rule.models = values.map(str::to_owned).collect(),
                _ => return Err("項目がありません".into()),
            }
        }
        if !rule.accounts.is_empty() && !hisyocode_core::providers::account_profiles::supported(provider) {
            return Err("このプロバイダーではアカウントを替えられません".into());
        }
        let cleared = rule.accounts.is_empty() && rule.models.is_empty();
        hisyocode_core::providers::limit_fallback::set(&home(), rule)?;
        self.fill.note(if cleared { format!("予備を解除しました: {provider}") } else { format!("予備を保存しました: {provider}") });
        Ok(())
    }

    fn list_limit_fallbacks(&mut self) -> Result<(), String> {
        let rules = hisyocode_core::providers::limit_fallback::list(&home());
        if rules.is_empty() {
            return Ok(());
        }
        let text = rules.into_iter()
            .map(|rule| format!("{}: アカウント {} / モデル {}", rule.provider,
                rule.accounts.iter().map(|name| if name.is_empty() { "既定" } else { name.as_str() }).collect::<Vec<_>>().join(","),
                rule.models.join(",")))
            .collect::<Vec<_>>()
            .join("\n");
        self.fill.note(text);
        Ok(())
    }

    fn list_presets(&mut self) -> Result<(), String> {
        let list = hisyocode_core::settings::presets::list(&home());
        if list.is_empty() {
            return Ok(());
        }
        let text = list.into_iter()
            .map(|row| format!("{}: {} {}", row.name, row.model, row.cwd))
            .collect::<Vec<_>>()
            .join("\n");
        self.fill.note(text);
        Ok(())
    }

    fn list_recent_folders(&mut self) -> Result<(), String> {
        let folders = hisyocode_core::settings::presets::recent_folders(&home());
        if folders.is_empty() {
            return Ok(());
        }
        let text = folders.join("\n");
        self.fill.note(text);
        Ok(())
    }

    fn pick_folder(&mut self) -> Result<(), String> {
        let raw = query(self);
        let path = if raw.trim().is_empty() {
            hisyocode_core::settings::presets::recent_folders(&home())
                .into_iter()
                .next()
                .ok_or("フォルダがありません")?
        } else {
            raw.trim().to_string()
        };
        if !Path::new(&path).is_dir() {
            return Err("フォルダがありません".into());
        }
        self.open_folder_path(Path::new(&path))?;
        hisyocode_core::settings::presets::touch_folder(&home(), &path)?;
        self.fill.note(format!("フォルダを選びました: {path}"));
        Ok(())
    }

    fn pick_fanout(&mut self) -> Result<(), String> {
        self.set_fanout_text(&query(self))
    }

    fn show_defaults(&mut self) -> Result<(), String> {
        let defaults = hisyocode_core::providers::defaults::load(&home());
        self.report_defaults(defaults)
    }

    fn report_defaults(&mut self, defaults: hisyocode_core::providers::defaults::Defaults) -> Result<(), String> {
        self.fill.note(format!(
            "既定 · モデル {} / 思考量 {} / サービス区分 {} / 承認方法 {}",
            self.models.display_name_for_id(&defaults.model),
            defaults.effort,
            defaults.service_tier,
            defaults.permission
        ));
        Ok(())
    }

    fn set_defaults(&mut self) -> Result<(), String> {
        let raw = query(self);
        self.manual_command("preferences.defaults.edit", move || hisyocode_core::settings_catalog::update(|| {
            let mut defaults = hisyocode_core::providers::defaults::load(&home());
            // `model=opus tier=flex effort=high permission=supervised`
            for part in raw.split_whitespace() {
                if let Some((key, value)) = part.split_once('=') {
                    match key {
                        "model" => defaults.model = value.into(),
                        "effort" => defaults.effort = value.into(),
                        "tier" => defaults.service_tier = value.into(),
                        "permission" => defaults.permission = value.into(),
                        _ => return Err("項目がありません".into()),
                    }
                }
            }
            hisyocode_core::providers::defaults::save(&home(), &defaults)?;
            Ok(defaults)
        }), Self::report_defaults)
    }

    fn cite_terminal(&mut self) -> Result<(), String> {
        self.cite_terminal_output(query(self))
    }

    pub(crate) fn apply_terminal_excerpt(&mut self, chip: String) {
        if !self.composer.draft.is_empty() {
            self.composer.draft.push('\n');
        }
        self.composer.draft.push_str(&chip);
        self.focus_composer();
        self.fill.note("端末抜粋を入れました");
    }

    fn cite_preview(&mut self) -> Result<(), String> {
        let q = query(self);
        let (path, note) = q.split_once(' ').unwrap_or((q.as_str(), ""));
        let path = if path.trim().is_empty() {
            self.file_view()
                .map(|file| file.path.display().to_string())
                .unwrap_or_default()
        } else {
            path.to_string()
        };
        let chip = hisyocode_core::context_chips::preview_note(&path, note);
        if chip.is_empty() {
            return Err("プレビューがありません".into());
        }
        if !self.composer.draft.is_empty() {
            self.composer.draft.push('\n');
        }
        self.composer.draft.push_str(&chip);
        self.focus_composer();
        self.fill.note("プレビュー注釈を入れました");
        Ok(())
    }

    fn toggle_steer(&mut self) -> Result<(), String> {
        if !self.steer_allowed() {
            return Err("このプロバイダーは割り込み送信に未対応".into());
        }
        self.fill.prefs.prefer_steer = !self.fill.prefs.prefer_steer;
        self.save_ui_preferences()?;
        if self.fill.prefs.prefer_steer {
            self.composer.send_mode = "steer".into();
            self.fill.note("割り込み送信に切り替えました");
        } else {
            self.composer.send_mode = "queue".into();
            self.fill.note("キューに戻しました");
        }
        Ok(())
    }

    fn toggle_claude_auto_compact(&mut self) -> Result<(), String> {
        self.fill.prefs.claude_auto_compact = !self.fill.prefs.claude_auto_compact;
        self.save_ui_preferences()?;
        self.fill.note(if self.fill.prefs.claude_auto_compact {
            "Claude の自動圧縮をオンにしました。次の送信から反映されます"
        } else {
            "Claude の自動圧縮をオフにしました。次の送信から反映されます"
        });
        Ok(())
    }

    fn toggle_composer_wysiwyg(&mut self) -> Result<(), String> {
        self.fill.prefs.composer_wysiwyg = !self.fill.prefs.composer_wysiwyg;
        self.restore_composer_popup_selection();
        self.save_ui_preferences()?;
        let message = if self.fill.prefs.composer_wysiwyg {
            "入力欄の書式表示をオンにしました"
        } else {
            "入力欄の書式表示をオフにしました"
        };
        self.sidebar.sync_clock();
        self.sidebar.show_toast(message, false);
        Ok(())
    }

    /// 手元の Claude を選んでいるときだけ、入力欄から自動圧縮を切り替えられる。
    pub(super) fn claude_auto_compact_available(&self) -> bool {
        self.composer_remote().is_none()
            && self.composer_provider().is_some_and(|provider| provider.as_str() == "claude")
    }

    pub(super) fn steer_allowed(&self) -> bool {
        let Some(provider) = self.composer_provider() else {
            return false;
        };
        let panel = self.composer_remote().map_or(&self.live, |remote| &remote.panel);
        panel
            .providers
            .iter()
            .find(|info| info.id == provider)
            .is_some_and(|info| info.capabilities.steer || info.capabilities.mid_turn_prompt)
    }

    fn resume_at_reset(&mut self) -> Result<(), String> {
        let now = self.sidebar.now_ms;
        let mut ready = false;
        let mut missing = true;
        let mut next: Option<u64> = None;
        for snapshot in self.selected_limit_snapshots() {
            missing = false;
            if let Some(reset) = hisyocode_core::providers::limit_actions::earliest_reset_ms(&snapshot.windows, 0) {
                if hisyocode_core::providers::limit_actions::resume_at_reset_ready(reset, now) {
                    ready = true;
                } else {
                    next = Some(next.map_or(reset, |cur| cur.min(reset)));
                }
            }
        }
        if missing {
            return Err("リセット時刻がありません".into());
        }
        if !ready {
            return Err(match next {
                Some(at) => format!("まだリセットされていません（{}）", hisyocode_core::session::remaining_time(at, now)),
                None => "まだリセットされていません".into(),
            });
        }
        let session = self.list.selected_session().cloned().ok_or("未選択")?;
        self.resume_owned_session(&session)?;
        self.fill.note(hisyocode_core::desktop::announce::resumed());
        Ok(())
    }

    /// 番号があればその送信、無ければ直近の送信のレシートを出す。
    fn show_turn_diff(&mut self) -> Result<(), String> {
        let summary = self.turn_diff_summary()?;
        self.fill.note(summary);
        Ok(())
    }

    pub(crate) fn turn_diff_summary(&mut self) -> Result<String, String> {
        let _ = self.require_cwd()?;
        let session = self.list.selected_session().ok_or("未選択")?;
        // 直近のターンが記録した変更ファイル（追加・削除の数）を先に出す。
        let mut lines: Vec<String> = session
            .turns
            .last()
            .map(|turn| {
                turn.items
                    .iter()
                    .filter_map(|item| match item {
                        hisyocode_core::session::TurnItem::FileChange {
                            path,
                            additions,
                            deletions,
                        } => Some(format!(
                            "{} +{} -{}",
                            path.file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_else(|| path.display().to_string()),
                            additions.unwrap_or(0),
                            deletions.unwrap_or(0)
                        )),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !lines.is_empty() {
            lines.insert(0, format!("このターンの変更 {} 件", lines.len()));
        }
        self.refresh_git_status();
        if let Some(git) = &self.git_status {
            lines.push(hisyocode_core::git::turn_diff::format_working(&git.changes));
        }
        if lines.is_empty() {
            return Err("差分がありません".into());
        }
        Ok(lines.join("\n"))
    }

    fn show_branch_compare(&mut self) -> Result<(), String> {
        let summary = self.branch_compare_summary()?;
        self.fill.note(summary);
        Ok(())
    }

    pub(crate) fn branch_compare_summary(&mut self) -> Result<String, String> {
        self.refresh_git_status_pub();
        let git = self.git_status.as_ref().ok_or("リポジトリがありません")?;
        let mut lines = vec![hisyocode_core::git::turn_diff::format_ahead_behind(git.ahead_behind)];
        lines.push(hisyocode_core::git::turn_diff::format_working(&git.changes));
        if let Some(cwd) = self.active_cwd().filter(|_| {
            self.remote_selected.is_none() && !self.displaying_hermes() && !self.displaying_web_plugin()
        }) {
            let seen = hisyocode_core::text::file_seen::list(&home(), &cwd.display().to_string());
            if !seen.is_empty() {
                lines.push(format!("既読 {} 件", seen.len()));
                for path in seen.iter().take(8) {
                    lines.push(format!("- {path}"));
                }
            }
        }
        Ok(lines.join("\n"))
    }

    fn mark_seen(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let rel = query(self);
        let rel = rel.trim();
        if rel.is_empty() {
            return Err("パスがありません".into());
        }
        hisyocode_core::text::file_seen::mark(&home(), &cwd.display().to_string(), rel)?;
        self.fill.note(format!("既読にしました: {rel}"));
        Ok(())
    }

    fn unmark_seen(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let rel = query(self);
        hisyocode_core::text::file_seen::unmark(&home(), &cwd.display().to_string(), rel.trim())?;
        self.fill.note(format!("既読を外しました: {}", rel.trim()));
        Ok(())
    }

    fn show_review_guide(&mut self) -> Result<(), String> {
        let text = hisyocode_core::git::review_guide::text().to_string();
        self.fill.review_guide = Some(text.clone());
        self.fill.note(text);
        Ok(())
    }

    fn login_provider(&mut self) -> Result<(), String> {
        let raw = query(self);
        let mut parts = raw.split_whitespace();
        let provider_name = parts.next().unwrap_or_default();
        let kind = hisyocode_core::providers::provider_login::from_name(provider_name)
            .or_else(|| {
                self.list
                    .selected_session()
                    .and_then(|session| match session.agent {
                        hisyocode_core::session::AgentKind::Claude => {
                            Some(hisyocode_core::providers::provider_login::ProviderLogin::Claude)
                        }
                        hisyocode_core::session::AgentKind::Codex => {
                            Some(hisyocode_core::providers::provider_login::ProviderLogin::Codex)
                        }
                        _ => None,
                    })
            })
            .ok_or("対象のプロバイダーがありません")?;
        let location = match parts.next() {
            Some(value) if value.starts_with("wsl:") => hisyocode_core::agent::location::Location::Wsl { distro: value[4..].to_string() },
            _ => hisyocode_core::agent::location::Location::Native,
        };
        let provider_name = match kind {
            hisyocode_core::providers::provider_login::ProviderLogin::Claude => "claude",
            hisyocode_core::providers::provider_login::ProviderLogin::Codex => "codex",
            hisyocode_core::providers::provider_login::ProviderLogin::OpenCode => "opencode",
            hisyocode_core::providers::provider_login::ProviderLogin::Agy => "agy",
            hisyocode_core::providers::provider_login::ProviderLogin::Grok => "grok",
            hisyocode_core::providers::provider_login::ProviderLogin::Sakana => "sakana",
            hisyocode_core::providers::provider_login::ProviderLogin::Cursor => "cursor",
            hisyocode_core::providers::provider_login::ProviderLogin::Devin => "devin",
        };
        self.start_provider_login(provider_name, location, true)
    }

    fn list_instances(&mut self) -> Result<(), String> {
        let store = hisyocode_core::update::instances::InstanceStore::load(&home()).unwrap_or_default();
        self.report_instances(store)
    }

    fn report_instances(&mut self, store: hisyocode_core::update::instances::InstanceStore) -> Result<(), String> {
        if store.items.is_empty() {
            return Ok(());
        }
        let text = store
            .items
            .iter()
            .map(|item| {
                let mut line = format!("{} ({})", item.label, item.provider);
                for part in item.bin.iter().chain(&item.extra_args) {
                    line.push(' ');
                    line.push_str(part);
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n");
        self.fill.note(text);
        Ok(())
    }

    fn add_acp_agent(&mut self) -> Result<(), String> {
        // `copilot`、または `id=mine command=my-agent args=serve,--stdio label=Mine`
        let raw = query(self);
        let raw = raw.trim();
        let agent = if let Some(known) = hisyocode_core::providers::acp_agents::from_catalog(raw) {
            known
        } else {
            let mut agent = hisyocode_core::providers::acp_agents::AcpAgent { id: String::new(), label: String::new(), command: String::new(), args: Vec::new() };
            for part in raw.split_whitespace() {
                let (key, value) = part.split_once('=').ok_or("key=value の形で入力してください")?;
                match key {
                    "id" => agent.id = value.into(),
                    "label" => agent.label = value.into(),
                    "command" => agent.command = value.into(),
                    "args" => agent.args = value.split(',').filter(|arg| !arg.is_empty()).map(str::to_owned).collect(),
                    _ => return Err("項目がありません".into()),
                }
            }
            agent
        };
        let label = if agent.label.is_empty() { agent.id.clone() } else { agent.label.clone() };
        hisyocode_core::providers::acp_agents::upsert(&home(), agent)?;
        self.fill.note(format!("{label} を登録しました。アプリを再起動してください"));
        Ok(())
    }

    fn remove_acp_agent(&mut self) -> Result<(), String> {
        let id = query(self);
        hisyocode_core::providers::acp_agents::remove(&home(), id.trim())?;
        self.fill.note(format!("{} の登録を外しました", id.trim()));
        Ok(())
    }

    fn list_acp_agents(&mut self) -> Result<(), String> {
        let agents = hisyocode_core::providers::acp_agents::list(&home());
        if agents.is_empty() {
            return Ok(());
        }
        let text = agents.into_iter()
            .map(|agent| format!("{}: {} {}", agent.id, agent.command, agent.args.join(" ")))
            .collect::<Vec<_>>()
            .join("\n");
        self.fill.note(text);
        Ok(())
    }

    fn upsert_instance(&mut self) -> Result<(), String> {
        // `id=work provider=codex label=work bin=/usr/bin/codex args=app-server`
        let raw = query(self);
        let mut id = String::new();
        let mut provider = String::new();
        let mut label = String::new();
        let mut bin = None;
        let mut extra_args = Vec::new();
        let mut extra_env = Vec::new();
        for part in raw.split_whitespace() {
            let Some((key, value)) = part.split_once('=') else {
                return Err("key=value の形で入力してください".into());
            };
            match key {
                "id" => id = value.into(),
                "provider" => provider = value.into(),
                "label" => label = value.into(),
                "bin" => bin = Some(value.into()),
                "args" => extra_args = value.split(',').map(|s| s.to_string()).collect(),
                "env" => {
                    let Some((k, v)) = value.split_once(':') else {
                        return Err("env は NAME:VALUE".into());
                    };
                    extra_env.push((k.to_string(), v.to_string()));
                }
                _ => return Err("項目がありません".into()),
            }
        }
        if label.is_empty() {
            label = id.clone();
        }
        let instance = hisyocode_core::update::instances::ProviderInstance {
            id,
            provider,
            label,
            bin,
            extra_args,
            extra_env,
        };
        self.manual_command("preferences.instance.save", move || {
            let mut store = hisyocode_core::update::instances::InstanceStore::load(&home()).unwrap_or_default();
            store.upsert(instance).map_err(|e| e.to_string())?;
            store.save(&home()).map_err(|e| e.to_string())?;
            Ok(store)
        }, Self::report_instances)
    }

    fn remove_instance(&mut self) -> Result<(), String> {
        let id = query(self);
        self.manual_command("preferences.instance.remove", move || {
            let mut store = hisyocode_core::update::instances::InstanceStore::load(&home()).unwrap_or_default();
            if !store.remove(id.trim()) {
                return Err("インスタンスがありません".into());
            }
            store.save(&home()).map_err(|e| e.to_string())
        }, |root, ()| { root.fill.note("インスタンスを消しました"); Ok(()) })
    }

    fn reveal_file(&mut self) -> Result<(), String> {
        let raw = query(self);
        let path = if raw.trim().is_empty() {
            if self.remote_file_preview() {
                return Err("つないだ PC のファイルは開けません".into());
            }
            self.file_view()
                .map(|file| file.path.clone())
                .ok_or("ファイルがありません")?
        } else {
            PathBuf::from(raw.trim())
        };
        if !path.exists() {
            return Err("ファイルがありません".into());
        }
        hisyocode_core::sys::reveal(&path)
    }

    fn open_in_editor(&mut self) -> Result<(), String> {
        let raw = query(self);
        let (path, line, col) = if raw.trim().is_empty() {
            if let Some((path, line, col)) = self.active_popout_editor_location() {
                (path, line, col)
            } else {
                if self.remote_file_preview() {
                    return Err("つないだ PC のファイルは読み取り専用".into());
                }
                let (path, line, col) = self
                    .active_editor_location()
                    .ok_or("ファイルがありません")?;
                (path, line, col)
            }
        } else {
            (PathBuf::from(raw.trim()), None, None)
        };
        let text = hisyocode_core::text::file_view::open_in_editor_at(
            &path,
            line,
            col,
            &self.fill.prefs.editor,
        )?;
        self.fill.note(text);
        Ok(())
    }

    fn add_job(&mut self) -> Result<(), String> {
        let raw = query(self);
        if raw.trim().is_empty() {
            return Err("タイトルがありません".into());
        }
        self.manual_command("work.add", move || {
            let (title, body) = raw.split_once(' ').unwrap_or((raw.as_str(), ""));
            Ok(hisyocode_core::secretary::work::add(title.trim(), body).id)
        }, |root, id| { root.fill.note(format!("ジョブを作りました: {id}")); Ok(()) })
    }

    fn assign_job(&mut self) -> Result<(), String> {
        let raw = query(self);
        self.manual_command("work.assign", move || {
            let (job_id, agent_id) = raw.split_once(' ').ok_or("形式は job agent")?;
            hisyocode_core::secretary::work::assign(job_id.trim(), agent_id.trim()).map(|_| ())
        }, |root, ()| { root.fill.note("ジョブを割り当てました"); Ok(()) })
    }

    fn done_job(&mut self) -> Result<(), String> {
        let id = query(self);
        self.manual_command("work.done", move || hisyocode_core::secretary::work::done(id.trim()).map(|_| ()),
            |root, ()| { root.fill.note("ジョブを完了にしました"); Ok(()) })
    }

    fn list_jobs(&mut self) -> Result<(), String> {
        let jobs = hisyocode_core::secretary::work::list();
        if jobs.is_empty() {
            return Ok(());
        }
        let text = jobs.into_iter()
            .map(|job| format!("{}: {}", job.id, job.title))
            .collect::<Vec<_>>()
            .join("\n");
        self.fill.note(text);
        Ok(())
    }

    pub(super) fn usage_by_model_text(&self) -> String {
        let format = |summary: &hisyocode_core::usage::usage_history::ModelSummary| hisyocode_core::usage::usage_dash::format(summary, |model| {
            self.models.display_name_for_id(model).to_owned()
        });
        if let Some(summary) = self.saved_usage_summary() {
            format(summary)
        } else {
            format(&hisyocode_core::usage::usage_dash::by_model(&self.list.sessions))
        }
    }

    fn show_usage_by_model(&mut self) -> Result<(), String> {
        let text = self.usage_by_model_text();
        let summary = (!text.is_empty()).then_some(text);
        self.fill.usage = summary.clone();
        self.fill.status = summary;
        Ok(())
    }

    fn show_env_settings(&mut self) -> Result<(), String> {
        let text = hisyocode_core::settings::env_settings::format(&hisyocode_core::settings::env_settings::load(&home()));
        self.fill.env_settings = Some(text.clone());
        self.fill.note(text);
        Ok(())
    }

    fn set_env_setting(&mut self) -> Result<(), String> {
        let raw = query(self);
        self.manual_command("preferences.environment.save", move || {
            let (key, value) = raw.split_once(' ').ok_or("形式は key value")?;
            hisyocode_core::settings::env_settings::set(&home(), key.trim(), value)?;
            Ok(hisyocode_core::settings::env_settings::format(&hisyocode_core::settings::env_settings::load(&home())))
        }, |root, text| {
            root.fill.env_settings = Some(text.clone());
            root.fill.note(text);
            Ok(())
        })
    }

    fn resize_sidebar(&mut self, delta: i32) -> Result<(), String> {
        let width = (self.fill.sidebar.width as i32 + delta).max(0) as u32;
        self.fill.sidebar.width = hisyocode_core::settings::sidebar_layout::clamp_width(width);
        self.save_sidebar_width()?;
        self.fill.note(format!("サイドバー幅 {}", self.fill.sidebar.width));
        Ok(())
    }

    fn start_pin_drag(&mut self) -> Result<(), String> {
        let key = self.selected_key().ok_or("未選択")?;
        self.fill.pin_drag = Some(key.0);
        self.fill.note("ピンのドラッグを開始しました");
        Ok(())
    }

    fn drop_pin(&mut self) -> Result<(), String> {
        let source = self.fill.pin_drag.clone().ok_or("ドラッグしていません")?;
        let target = self.selected_key().ok_or("未選択")?;
        let source = ThreadKey(source);
        if source.0.starts_with('@') {
            self.reorder_threads(&source, &target, false)?;
        } else {
            self.sidebar.move_pin_relative(&source, &target, false);
        }
        self.fill.pin_drag = None;
        self.fill.note("ピンをドロップしました");
        Ok(())
    }

    pub(crate) fn cycle_focus(&mut self) -> Result<(), String> {
        let mut order = vec![Focus::List, Focus::Composer];
        if self.project_terminal_open() {
            order.push(Focus::Terminal);
        }
        if self.settings_open() {
            order.push(Focus::Settings);
        }
        if self.find.open {
            order.push(Focus::Find);
        }
        let current = self.focus;
        let index = order.iter().position(|item| *item == current).unwrap_or(0);
        self.focus = order[(index + 1) % order.len()];
        Ok(())
    }

    pub(crate) fn cycle_allowed_permission(&mut self) -> Result<(), String> {
        let allowed = self.composer_permissions();
        let mode = hisyocode_core::providers::mode_filter::cycle(self.current_permission(), &allowed);
        self.set_composer_permission(mode);
        let provider = self.composer_provider();
        let provider = provider.as_ref().map(ProviderId::as_str);
        self.fill.note(format!(
            "承認方法: {}",
            crate::composer::permission_label(provider, &self.current_permission()),
        ));
        Ok(())
    }

    fn settings_open(&self) -> bool {
        // Settings view is toggled via focus or a flag. Treat Settings focus as open.
        self.focus == Focus::Settings
    }

    fn refresh_git_status_pub(&mut self) {
        self.refresh_git_status();
    }
}

pub(crate) fn selected_plan_steps(session: &Session) -> Vec<PlanStep> {
    session
        .turns
        .iter()
        .rev()
        .find_map(|turn| {
            turn.items.iter().find_map(|item| match item {
                hisyocode_core::session::TurnItem::Plan { steps } => Some(steps.clone()),
                _ => None,
            })
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::RateWindow;
    use hisyocode_core::session::AgentKind;
    use hisyocode_core::threads::Placement;

    #[test]
    fn announce_only_when_new_confirmation_is_needed() {
        use TurnNoticeKind::NeedsInput;

        let mut state = TurnAnnouncement::default();
        for (id, approvals, questions, expected) in [
            ("approval-a", 1, 0, vec![NeedsInput]),
            ("approval-a", 1, 0, vec![]),
            ("approval-b", 1, 0, vec![NeedsInput]),
            ("question", 0, 1, vec![NeedsInput]),
            ("question", 0, 1, vec![]),
        ] {
            let waiting = RowStatus::pending(approvals, questions).unwrap();
            let notices = state.observe(waiting, BTreeSet::from([id.to_owned()]), Vec::new(), false, false);
            assert_eq!(notices.into_iter().map(|(_, notice)| notice.kind).collect::<Vec<_>>(), expected);
        }
    }

    #[test]
    fn repeated_turn_id_after_restart_announces_both_turns() {
        use TurnNoticeKind::{Failed, Started};

        let mut state = TurnAnnouncement::default();
        let turn = || Some("turn-1".to_owned());
        let observe = |state: &mut TurnAnnouncement, kinds: &[TurnNoticeKind]| {
            state.observe(
                RowStatus::Completed,
                BTreeSet::new(),
                kinds.iter().enumerate().map(|(i, kind)| (i, TurnNotice::new(*kind, turn()))).collect(),
                false,
                false,
            )
        };
        let first = observe(&mut state, &[Started, Failed]);
        let second = observe(&mut state, &[Started, Failed]);
        assert_eq!(
            first.into_iter().chain(second).map(|(_, notice)| notice.kind).collect::<Vec<_>>(),
            [Started, Failed, Started, Failed]
        );
    }

    #[test]
    fn announce_prior_batch_fatal_error_does_not_suppress_new_turn() {
        use TurnNoticeKind::{Failed, FatalError, Started};

        let mut state = TurnAnnouncement::default();
        let fatal = state.observe(
            RowStatus::Completed,
            BTreeSet::new(),
            vec![(0, TurnNotice::new(FatalError, None))],
            false,
            false,
        );
        let next = state.observe(
            RowStatus::Completed,
            BTreeSet::new(),
            vec![
                (0, TurnNotice::new(Started, Some("turn-1".into()))),
                (1, TurnNotice::new(Failed, Some("turn-1".into()))),
            ],
            false,
            false,
        );
        assert_eq!(fatal.into_iter().map(|(_, notice)| notice.kind).collect::<Vec<_>>(), [FatalError]);
        assert_eq!(next.into_iter().map(|(_, notice)| notice.kind).collect::<Vec<_>>(), [Started, Failed]);
    }

    #[test]
    fn reset_commands_only_use_the_selected_provider() {
        let mut session = hisyocode_core::event_replay::session_from_events("thread", None, &[]);
        session.agent = AgentKind::Claude;
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.list.select(0);
        root.sidebar.now_ms = 100;
        let usage = |id: &str, reset| (ProviderId(id.into()), None, UsageState::Known {
            snapshot: RateLimitSnapshot {
                windows: vec![RateWindow {
                    label: "5h".into(), used_percent: 100.0, window_minutes: Some(300),
                    resets_at_ms: Some(reset),
                }],
                plan: None,
            },
            at_ms: 1,
        });
        root.live.usage = vec![usage("codex", 110), usage("claude", 150)];
        root.snooze_until_reset().unwrap();
        assert_eq!(root.sidebar.store.threads[&key].placement, Placement::Snoozed { until: 150 });
        root.sidebar.now_ms = 120;
        assert!(root.resume_at_reset().unwrap_err().starts_with("まだリセットされていません"));
        root.live.usage.pop();
        assert_eq!(root.snooze_until_reset().unwrap_err(), "リセット時刻がありません");
        assert_eq!(root.resume_at_reset().unwrap_err(), "リセット時刻がありません");
    }
}
