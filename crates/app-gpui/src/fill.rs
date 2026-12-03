//! 箱で埋められる欠けのコマンドと状態。RootView の dispatch から呼ぶ。

use std::path::{Path, PathBuf};

use hisyocode_core::agent::{ProviderId, RateLimitSnapshot};
#[cfg(test)]
use hisyocode_core::agent::UsageState;
use hisyocode_core::session::{PlanStep, Session};
use hisyocode_core::threads::ThreadKey;

use crate::root::{Focus, RootView};

#[derive(Debug, Clone)]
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
    pub sidebar: hisyocode_core::sidebar_layout::SidebarLayout,
    /// 詳細カードを作ったときのスレッド。選択が変わったら出さない。
    pub cards_for: Option<String>,
    /// 最後に案内を出したときの選択と承認待ちの数。変わったときだけ案内する。
    pub announced_sel: Option<String>,
    pub announced_pending: usize,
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
            sidebar: hisyocode_core::sidebar_layout::SidebarLayout::default(),
            cards_for: None,
            announced_sel: None,
            announced_pending: 0,
        }
    }
}

impl FillState {
    pub fn load() -> Self {
        let home = home();
        let mut this = Self::default();
        this.prefs = hisyocode_core::ui_prefs::load(&home);
        this.sidebar = hisyocode_core::sidebar_layout::load(&home);
        this
    }

    /// 操作の結果を 1 行で出す。案内（状態変化の読み上げ文）とは別の欄。
    pub(crate) fn note(&mut self, text: impl Into<String>) {
        self.status = Some(text.into());
    }

    /// 状態が変わったときの案内。スクリーンリーダー向けの文を画面にも出す。
    pub(crate) fn announce(&mut self, text: impl Into<String>) {
        self.announcement = Some(text.into());
    }
}

/// リセット時刻を「あと何分」で出す。時刻帯に依らない。
pub fn until_label(until_ms: u64, now_ms: u64) -> String {
    let minutes = until_ms.saturating_sub(now_ms).div_ceil(60_000);
    if minutes < 60 {
        format!("あと {minutes} 分")
    } else if minutes < 24 * 60 && minutes % 60 == 0 {
        format!("あと {} 時間", minutes / 60)
    } else if minutes < 24 * 60 {
        format!("あと {} 時間 {} 分", minutes / 60, minutes % 60)
    } else {
        format!("あと {} 日", minutes.div_ceil(24 * 60))
    }
}

fn home() -> PathBuf {
    hisyocode_core::sys::home_dir()
}

fn query(root: &RootView) -> String {
    root.palette_query()
}

impl RootView {
    /// 選択の変更・承認待ちの発生を案内にする。選択が変わった、または承認待ちが増えたときだけ。
    pub fn sync_announce(&mut self) -> bool {
        let (sel, title, status, pending) = match self.list.selected_session() {
            Some(session) => (
                Some(session.id.0.clone()),
                session.title.clone().unwrap_or_else(|| session.id.0.clone()),
                self.local_row_status(session),
                session.pending_approvals.len(),
            ),
            None => (None, String::new(), crate::session_list::RowStatus::Completed, 0),
        };
        let mut changed = false;
        if sel != self.fill.announced_sel {
            self.fill.announced_sel = sel.clone();
            self.fill.announced_pending = pending;
            if sel.is_some() {
                let mut text = hisyocode_core::announce::thread_selected(&title);
                text.push_str("。");
                text.push_str(&status.text());
                self.fill.announce(text);
                changed = true;
            }
        } else if pending > self.fill.announced_pending {
            self.fill.announced_pending = pending;
            self.fill.announce(status.text());
            changed = true;
        } else {
            self.fill.announced_pending = pending;
        }
        changed
    }

    pub fn dispatch_fill(&mut self, command: &str) -> Option<Result<(), String>> {
        let result = match command {
            "thread.snoozeUntilReset" => self.snooze_until_reset(),
            "features.toggleWorking" => self.toggle_working(),
            "features.toggleSendKey" => self.toggle_send_key(),
            "git.toggleKeepDefaultFresh" => {
                self.fill.prefs.keep_default_fresh ^= true;
                self.save_ui_preferences()
            }
            "git.toggleStripAiCoauthor" => {
                self.fill.prefs.strip_ai_coauthors ^= true;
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
            .filter_map(|snapshot| hisyocode_core::limit_actions::snooze_until_reset(&snapshot.windows, now).ok())
            .min().ok_or("リセット時刻がありません")?;
        let key = self.selected_key().ok_or("未選択")?;
        self.sidebar.snooze_until(&self.list.sessions, &key, until)?;
        self.fill.note(format!("リセットまでスヌーズ（{}）", until_label(until, now)));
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
            for repo in hisyocode_core::project_repos::list(&cwd) {
                if repo.excluded {
                    repos.push(format!("- {}（除外）", repo.path.display()));
                    continue;
                }
                let changes = hisyocode_core::checkpoint::working_changes(&repo.path);
                if !changes.is_empty() {
                    repos.push(format!(
                        "- {}: {}",
                        repo.path.display(),
                        hisyocode_core::turn_diff::format_working(&changes)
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
            hisyocode_core::presets::list(&home())
                .into_iter()
                .find(|row| row.name == name)
                .map(|row| row.instructions)
                .unwrap_or_default()
        });
        self.manual_command("preferences.preset.save", move || {
            let name = preset.name.clone();
            hisyocode_core::presets::upsert(&home(), preset)?;
            Ok(name)
        }, |root, name| { root.fill.note(format!("プリセットを保存しました: {name}")); Ok(()) })
    }

    fn apply_preset(&mut self) -> Result<(), String> {
        let name = query(self);
        let preset = hisyocode_core::presets::list(&home())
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
        let mut rule = hisyocode_core::limit_fallback::Rule { provider: provider.into(), ..Default::default() };
        for part in parts {
            let (key, value) = part.split_once('=').ok_or("形式は key=value")?;
            let values = value.split(',').map(str::trim).filter(|item| !item.is_empty());
            match key {
                "accounts" => rule.accounts = values.map(|name| if name == "既定" { String::new() } else { name.into() }).collect(),
                "models" => rule.models = values.map(str::to_owned).collect(),
                _ => return Err("不明な項目".into()),
            }
        }
        if !rule.accounts.is_empty() && !hisyocode_core::account_profiles::supported(provider) {
            return Err("このプロバイダーではアカウントを替えられません".into());
        }
        let cleared = rule.accounts.is_empty() && rule.models.is_empty();
        hisyocode_core::limit_fallback::set(&home(), rule)?;
        self.fill.note(if cleared { format!("予備を解除しました: {provider}") } else { format!("予備を保存しました: {provider}") });
        Ok(())
    }

    fn list_limit_fallbacks(&mut self) -> Result<(), String> {
        let rules = hisyocode_core::limit_fallback::list(&home());
        let text = if rules.is_empty() {
            "予備なし".into()
        } else {
            rules.into_iter()
                .map(|rule| format!("{}: アカウント {} / モデル {}", rule.provider,
                    rule.accounts.iter().map(|name| if name.is_empty() { "既定" } else { name.as_str() }).collect::<Vec<_>>().join(","),
                    rule.models.join(",")))
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.fill.note(text);
        Ok(())
    }

    fn list_presets(&mut self) -> Result<(), String> {
        let list = hisyocode_core::presets::list(&home());
        let text = if list.is_empty() {
            "プリセットなし".into()
        } else {
            list.into_iter()
                .map(|row| format!("{}: {} {}", row.name, row.model, row.cwd))
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.fill.note(text);
        Ok(())
    }

    fn list_recent_folders(&mut self) -> Result<(), String> {
        let folders = hisyocode_core::presets::recent_folders(&home());
        let text = if folders.is_empty() {
            "最近のフォルダなし".into()
        } else {
            folders.join("\n")
        };
        self.fill.note(text);
        Ok(())
    }

    fn pick_folder(&mut self) -> Result<(), String> {
        let raw = query(self);
        let path = if raw.trim().is_empty() {
            hisyocode_core::presets::recent_folders(&home())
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
        hisyocode_core::presets::touch_folder(&home(), &path)?;
        self.fill.note(format!("フォルダを選びました: {path}"));
        Ok(())
    }

    fn pick_fanout(&mut self) -> Result<(), String> {
        let raw = query(self);
        if raw.trim().is_empty() {
            return Err("モデルがありません".into());
        }
        self.fanout_models = raw
            .split(|ch: char| ch == ',' || ch.is_whitespace())
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        let names = self.fanout_models.split(',').map(|id| self.models.display_name_for_id(id)).collect::<Vec<_>>();
        self.fill.note(format!("送信先のモデル: {}", names.join(", ")));
        Ok(())
    }

    fn show_defaults(&mut self) -> Result<(), String> {
        let defaults = hisyocode_core::defaults::load(&home());
        self.report_defaults(defaults)
    }

    fn report_defaults(&mut self, defaults: hisyocode_core::defaults::Defaults) -> Result<(), String> {
        self.fill.note(format!(
            "既定 · モデル {} / 思考量 {} / サービス区分 {} / 承認方法 {}",
            empty_as_dash(self.models.display_name_for_id(&defaults.model)),
            empty_as_dash(&defaults.effort),
            empty_as_dash(&defaults.service_tier),
            empty_as_dash(&defaults.permission)
        ));
        Ok(())
    }

    fn set_defaults(&mut self) -> Result<(), String> {
        let raw = query(self);
        self.manual_command("preferences.defaults.edit", move || hisyocode_core::settings_catalog::update(|| {
            let mut defaults = hisyocode_core::defaults::load(&home());
            // `model=opus tier=flex effort=high permission=supervised`
            for part in raw.split_whitespace() {
                if let Some((key, value)) = part.split_once('=') {
                    match key {
                        "model" => defaults.model = value.into(),
                        "effort" => defaults.effort = value.into(),
                        "tier" => defaults.service_tier = value.into(),
                        "permission" => defaults.permission = value.into(),
                        _ => return Err("不明な項目".into()),
                    }
                }
            }
            hisyocode_core::defaults::save(&home(), &defaults)?;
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
            .is_some_and(|info| info.capabilities.steer)
    }

    fn resume_at_reset(&mut self) -> Result<(), String> {
        let now = self.sidebar.now_ms;
        let mut ready = false;
        let mut missing = true;
        let mut next: Option<u64> = None;
        for snapshot in self.selected_limit_snapshots() {
            missing = false;
            if let Some(reset) = hisyocode_core::limit_actions::earliest_reset_ms(&snapshot.windows, 0) {
                if hisyocode_core::limit_actions::resume_at_reset_ready(reset, now) {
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
                Some(at) => format!("まだリセット前（{}）", until_label(at, now)),
                None => "まだリセット前".into(),
            });
        }
        let session = self.list.selected_session().cloned().ok_or("未選択")?;
        self.resume_owned_session(&session)?;
        self.fill.note(hisyocode_core::announce::resumed());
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
            lines.push(hisyocode_core::turn_diff::format_working(&git.changes));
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
        let mut lines = vec![hisyocode_core::turn_diff::format_ahead_behind(git.ahead_behind)];
        lines.push(hisyocode_core::turn_diff::format_working(&git.changes));
        if let Some(cwd) = self.active_cwd().filter(|_| {
            self.remote_selected.is_none() && !self.displaying_hermes() && !self.displaying_web_plugin()
        }) {
            let seen = hisyocode_core::file_seen::list(&home(), &cwd.display().to_string());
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
        hisyocode_core::file_seen::mark(&home(), &cwd.display().to_string(), rel)?;
        self.fill.note(format!("既読にしました: {rel}"));
        Ok(())
    }

    fn unmark_seen(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let rel = query(self);
        hisyocode_core::file_seen::unmark(&home(), &cwd.display().to_string(), rel.trim())?;
        self.fill.note(format!("既読を外しました: {}", rel.trim()));
        Ok(())
    }

    fn show_review_guide(&mut self) -> Result<(), String> {
        let text = hisyocode_core::review_guide::text().to_string();
        self.fill.review_guide = Some(text.clone());
        self.fill.note(text);
        Ok(())
    }

    fn login_provider(&mut self) -> Result<(), String> {
        let raw = query(self);
        let mut parts = raw.split_whitespace();
        let provider_name = parts.next().unwrap_or_default();
        let kind = hisyocode_core::provider_login::from_name(provider_name)
            .or_else(|| {
                self.list
                    .selected_session()
                    .and_then(|session| match session.agent {
                        hisyocode_core::session::AgentKind::Claude => {
                            Some(hisyocode_core::provider_login::ProviderLogin::Claude)
                        }
                        hisyocode_core::session::AgentKind::Codex => {
                            Some(hisyocode_core::provider_login::ProviderLogin::Codex)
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
            hisyocode_core::provider_login::ProviderLogin::Claude => "claude",
            hisyocode_core::provider_login::ProviderLogin::Codex => "codex",
            hisyocode_core::provider_login::ProviderLogin::OpenCode => "opencode",
            hisyocode_core::provider_login::ProviderLogin::Agy => "agy",
            hisyocode_core::provider_login::ProviderLogin::Grok => "grok",
            hisyocode_core::provider_login::ProviderLogin::Cursor => "cursor",
            hisyocode_core::provider_login::ProviderLogin::Devin => "devin",
        };
        self.start_provider_login(provider_name, location, true)
    }

    fn list_instances(&mut self) -> Result<(), String> {
        let store = hisyocode_core::instances::InstanceStore::load(&home()).unwrap_or_default();
        self.report_instances(store)
    }

    fn report_instances(&mut self, store: hisyocode_core::instances::InstanceStore) -> Result<(), String> {
        let text = if store.items.is_empty() {
            "インスタンスなし".into()
        } else {
            store
                .items
                .iter()
                .map(|item| {
                    format!(
                        "{} ({}) {} {}",
                        item.label,
                        item.provider,
                        item.bin.as_deref().unwrap_or("（既定の実行ファイル）"),
                        item.extra_args.join(" ")
                    )
                })
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.fill.note(text);
        Ok(())
    }

    fn add_acp_agent(&mut self) -> Result<(), String> {
        // `copilot`、または `id=mine command=my-agent args=serve,--stdio label=Mine`
        let raw = query(self);
        let raw = raw.trim();
        let agent = if let Some(known) = hisyocode_core::acp_agents::from_catalog(raw) {
            known
        } else {
            let mut agent = hisyocode_core::acp_agents::AcpAgent { id: String::new(), label: String::new(), command: String::new(), args: Vec::new() };
            for part in raw.split_whitespace() {
                let (key, value) = part.split_once('=').ok_or("形式は key=value")?;
                match key {
                    "id" => agent.id = value.into(),
                    "label" => agent.label = value.into(),
                    "command" => agent.command = value.into(),
                    "args" => agent.args = value.split(',').filter(|arg| !arg.is_empty()).map(str::to_owned).collect(),
                    _ => return Err("不明な項目".into()),
                }
            }
            agent
        };
        let label = if agent.label.is_empty() { agent.id.clone() } else { agent.label.clone() };
        hisyocode_core::acp_agents::upsert(&home(), agent)?;
        self.fill.note(format!("{label} を登録しました（再起動後に反映）"));
        Ok(())
    }

    fn remove_acp_agent(&mut self) -> Result<(), String> {
        let id = query(self);
        hisyocode_core::acp_agents::remove(&home(), id.trim())?;
        self.fill.note(format!("{} の登録を外しました", id.trim()));
        Ok(())
    }

    fn list_acp_agents(&mut self) -> Result<(), String> {
        let agents = hisyocode_core::acp_agents::list(&home());
        let text = if agents.is_empty() {
            "登録なし".into()
        } else {
            agents.into_iter()
                .map(|agent| format!("{}: {} {}", agent.id, agent.command, agent.args.join(" ")))
                .collect::<Vec<_>>()
                .join("\n")
        };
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
                return Err("形式は key=value".into());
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
                _ => return Err("不明な項目".into()),
            }
        }
        if label.is_empty() {
            label = id.clone();
        }
        let instance = hisyocode_core::instances::ProviderInstance {
            id,
            provider,
            label,
            bin,
            extra_args,
            extra_env,
        };
        self.manual_command("preferences.instance.save", move || {
            let mut store = hisyocode_core::instances::InstanceStore::load(&home()).unwrap_or_default();
            store.upsert(instance).map_err(|e| e.to_string())?;
            store.save(&home()).map_err(|e| e.to_string())?;
            Ok(store)
        }, Self::report_instances)
    }

    fn remove_instance(&mut self) -> Result<(), String> {
        let id = query(self);
        self.manual_command("preferences.instance.remove", move || {
            let mut store = hisyocode_core::instances::InstanceStore::load(&home()).unwrap_or_default();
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
        let path = if raw.trim().is_empty() {
            if self.remote_file_preview() {
                return Err("つないだ PC のファイルは読み取り専用".into());
            }
            self.file_view()
                .map(|file| file.path.clone())
                .ok_or("ファイルがありません")?
        } else {
            PathBuf::from(raw.trim())
        };
        let text = hisyocode_core::file_view::open_in_editor(&path, &self.fill.prefs.editor)?;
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
            Ok(hisyocode_core::work::add(title.trim(), body).id)
        }, |root, id| { root.fill.note(format!("ジョブを作りました: {id}")); Ok(()) })
    }

    fn assign_job(&mut self) -> Result<(), String> {
        let raw = query(self);
        self.manual_command("work.assign", move || {
            let (job_id, agent_id) = raw.split_once(' ').ok_or("形式は job agent")?;
            hisyocode_core::work::assign(job_id.trim(), agent_id.trim()).map(|_| ())
        }, |root, ()| { root.fill.note("ジョブを割り当てました"); Ok(()) })
    }

    fn done_job(&mut self) -> Result<(), String> {
        let id = query(self);
        self.manual_command("work.done", move || hisyocode_core::work::done(id.trim()).map(|_| ()),
            |root, ()| { root.fill.note("ジョブを完了にしました"); Ok(()) })
    }

    fn list_jobs(&mut self) -> Result<(), String> {
        let jobs = hisyocode_core::work::list();
        let text = if jobs.is_empty() {
            "ジョブなし".into()
        } else {
            jobs.into_iter()
                .map(|job| format!("{}: {}", job.id, job.title))
                .collect::<Vec<_>>()
                .join("\n")
        };
        self.fill.note(text);
        Ok(())
    }

    pub(super) fn usage_by_model_text(&self) -> String {
        let format = |summary: &hisyocode_core::usage_history::ModelSummary| hisyocode_core::usage_dash::format(summary, |model| {
            self.models.display_name_for_id(model).to_owned()
        });
        if let Some(summary) = self.saved_usage_summary() {
            format(summary)
        } else {
            format(&hisyocode_core::usage_dash::by_model(&self.list.sessions))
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
        let text = hisyocode_core::env_settings::format(&hisyocode_core::env_settings::load(&home()));
        self.fill.env_settings = Some(text.clone());
        self.fill.note(text);
        Ok(())
    }

    fn set_env_setting(&mut self) -> Result<(), String> {
        let raw = query(self);
        self.manual_command("preferences.environment.save", move || {
            let (key, value) = raw.split_once(' ').ok_or("形式は key value")?;
            hisyocode_core::env_settings::set(&home(), key.trim(), value)?;
            Ok(hisyocode_core::env_settings::format(&hisyocode_core::env_settings::load(&home())))
        }, |root, text| {
            root.fill.env_settings = Some(text.clone());
            root.fill.note(text);
            Ok(())
        })
    }

    fn resize_sidebar(&mut self, delta: i32) -> Result<(), String> {
        let width = (self.fill.sidebar.width as i32 + delta).max(0) as u32;
        self.fill.sidebar.width = hisyocode_core::sidebar_layout::clamp_width(width);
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
        let sessions = self.list.sessions.clone();
        self.sidebar.drop_keys(
            &sessions,
            &[ThreadKey(source)],
            crate::sidebar::DropTarget::Index {
                section: "pinned".into(),
                index: 0,
            },
        )?;
        let _ = target;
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

    /// 作成元のプロバイダーで選べる権限。
    pub fn permission_summary(&self) -> String {
        let allowed = self.composer_permissions();
        let provider = self.composer_provider();
        let provider = provider.as_ref().map(ProviderId::as_str);
        let names: Vec<&str> = allowed.iter()
            .map(|mode| crate::composer::permission_label(provider, mode))
            .collect();
        format!("選べる承認方法: {}", names.join(" / "))
    }

    pub(crate) fn cycle_allowed_permission(&mut self) -> Result<(), String> {
        let allowed = self.composer_permissions();
        let mode = hisyocode_core::mode_filter::cycle(self.current_permission(), &allowed);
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

fn empty_as_dash(value: &str) -> &str {
    if value.trim().is_empty() { "（なし）" } else { value }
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
        assert!(root.resume_at_reset().unwrap_err().starts_with("まだリセット前"));
        root.live.usage.pop();
        assert_eq!(root.snooze_until_reset().unwrap_err(), "リセット時刻がありません");
        assert_eq!(root.resume_at_reset().unwrap_err(), "リセット時刻がありません");
    }
}
