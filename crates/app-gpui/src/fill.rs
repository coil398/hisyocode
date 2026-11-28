//! 箱で埋められる欠けのコマンドと状態。RootView の dispatch から呼ぶ。

use std::path::{Path, PathBuf};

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
            "detail.cards" => self.refresh_detail_cards(),
            "preset.save" => self.save_preset(),
            "preset.apply" => self.apply_preset(),
            "preset.list" => self.list_presets(),
            "folder.recent" => self.list_recent_folders(),
            "thread.pickFolder" => self.pick_folder(),
            "thread.pickFanout" => self.pick_fanout(),
            "defaults.show" => self.show_defaults(),
            "defaults.set" => self.set_defaults(),
            "composer.citeTerminal" => self.cite_terminal(),
            "composer.citePreview" => self.cite_preview(),
            "composer.toggleSteer" => self.toggle_steer(),
            "thread.resumeAtReset" => self.resume_at_reset(),
            "diff.turn" => self.show_turn_diff(),
            "git.compare" => self.show_branch_compare(),
            "file.markSeen" => self.mark_seen(),
            "file.unmarkSeen" => self.unmark_seen(),
            "review.guide" => self.show_review_guide(),
            "provider.login" => self.login_provider(),
            "instance.list" => self.list_instances(),
            "instance.upsert" => self.upsert_instance(),
            "instance.remove" => self.remove_instance(),
            "file.openEditor" => self.open_in_editor(),
            "mcp.requestWrite" => self.request_mcp_write(),
            "mcp.approve" => self.decide_mcp(true),
            "mcp.deny" => self.decide_mcp(false),
            "job.add" => self.add_job(),
            "job.assign" => self.assign_job(),
            "job.done" => self.done_job(),
            "job.list" => self.list_jobs(),
            "usage.byModel" => self.show_usage_by_model(),
            "env.show" => self.show_env_settings(),
            "env.set" => self.set_env_setting(),
            "sidebar.widen" => self.resize_sidebar(24),
            "sidebar.narrow" => self.resize_sidebar(-24),
            "update.check" => self.check_update(),
            "update.install" => self.install_update(),
            "thread.pinDrag" => self.start_pin_drag(),
            "thread.pinDrop" => self.drop_pin(),
            "voice.start" => self.start_voice(),
            "focus.cycle" => self.cycle_focus(),
            "composer.cyclePermission" => self.cycle_allowed_permission(),
            _ => return None,
        };
        Some(result)
    }

    fn snooze_until_reset(&mut self) -> Result<(), String> {
        let now = self.sidebar.now_ms;
        let mut until = None;
        for (_, state) in &self.live.usage {
            if let UsageState::Known { snapshot, .. } = state {
                if let Ok(ms) = hisyocode_core::limit_actions::snooze_until_reset(&snapshot.windows, now)
                {
                    until = Some(until.map_or(ms, |cur: u64| cur.min(ms)));
                }
            }
        }
        let until = until.ok_or("リセット時刻が無い")?;
        let key = self.selected_key().ok_or("未選択")?;
        self.sidebar.snooze_until(&self.list.sessions, &key, until)?;
        self.fill.note(format!("リセットまでスヌーズ（{}）", until_label(until, now)));
        Ok(())
    }

    fn toggle_working(&mut self) -> Result<(), String> {
        self.fill.prefs.show_working = !self.fill.prefs.show_working;
        hisyocode_core::ui_prefs::save(&home(), &self.fill.prefs)?;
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
        } else {
            lines.push("サーバーポート 無し".into());
        }
        if let Some(cwd) = self.active_cwd() {
            let repos = hisyocode_core::project_repos::list(&cwd);
            if repos.is_empty() {
                if let Some(git) = &self.git_status {
                    lines.push(hisyocode_core::turn_diff::format_working(&git.changes));
                } else {
                    lines.push("リポジトリ別変更 無し".into());
                }
            } else {
                lines.push("リポジトリ別変更".into());
                for repo in repos {
                    if repo.excluded {
                        lines.push(format!("- {}（除外）", repo.path.display()));
                        continue;
                    }
                    let changes = hisyocode_core::checkpoint::working_changes(&repo.path);
                    lines.push(format!(
                        "- {}: {}",
                        repo.path.display(),
                        hisyocode_core::turn_diff::format_working(&changes)
                    ));
                }
            }
        } else {
            lines.push("リポジトリ別変更 無し".into());
        }
        let text = lines.join("\n");
        self.fill.detail_cards = Some(text);
        self.fill.cards_for = self.list.selected_session().map(|s| s.id.0.clone());
        self.fill.note("詳細カードを出した");
        Ok(())
    }

    fn save_preset(&mut self) -> Result<(), String> {
        let name = query(self);
        let name = if name.trim().is_empty() { "default" } else { name.trim() };
        hisyocode_core::presets::upsert(
            &home(),
            hisyocode_core::presets::Preset {
                name: name.into(),
                cwd: self.active_cwd().map(|path| path.display().to_string()).unwrap_or_default(),
                model: self.current_model_id().unwrap_or_default(),
                permission: format!("{:?}", self.current_permission()).to_ascii_lowercase(),
            },
        )?;
        self.fill.note(format!("プリセットを保存した: {name}"));
        Ok(())
    }

    fn apply_preset(&mut self) -> Result<(), String> {
        let name = query(self);
        let preset = hisyocode_core::presets::list(&home())
            .into_iter()
            .find(|row| row.name == name.trim())
            .ok_or("プリセットが無い")?;
        self.open_new_thread()?;
        if !preset.cwd.is_empty() {
            let _ = hisyocode_core::presets::touch_folder(&home(), &preset.cwd);
            self.set_fresh_folder(preset.cwd);
        }
        if !preset.model.is_empty() {
            self.composer.set_model(Some(preset.model));
            self.composer.effort = None;
        }
        self.fill.note(format!("プリセットを適用した: {}", preset.name));
        Ok(())
    }

    fn list_presets(&mut self) -> Result<(), String> {
        let list = hisyocode_core::presets::list(&home());
        let text = if list.is_empty() {
            "プリセットは無い".into()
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
            "最近のフォルダは無い".into()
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
                .ok_or("フォルダが無い")?
        } else {
            raw.trim().to_string()
        };
        if !Path::new(&path).is_dir() {
            return Err("フォルダが無い".into());
        }
        self.open_folder_path(Path::new(&path))?;
        hisyocode_core::presets::touch_folder(&home(), &path)?;
        self.fill.note(format!("フォルダを選んだ: {path}"));
        Ok(())
    }

    fn pick_fanout(&mut self) -> Result<(), String> {
        let raw = query(self);
        if raw.trim().is_empty() {
            return Err("モデルが無い".into());
        }
        self.fanout_models = raw
            .split(|ch: char| ch == ',' || ch.is_whitespace())
            .map(str::trim)
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(",");
        let names = self.fanout_models.split(',').map(|id| self.models.display_name_for_id(id)).collect::<Vec<_>>();
        self.fill.note(format!("ファンアウト: {}", names.join(", ")));
        Ok(())
    }

    fn show_defaults(&mut self) -> Result<(), String> {
        let defaults = hisyocode_core::defaults::load(&home());
        self.fill.note(format!(
            "既定 · モデル {} / 思考の深さ {} / サービス区分 {} / 承認方法 {}",
            empty_as_dash(self.models.display_name_for_id(&defaults.model)),
            empty_as_dash(&defaults.effort),
            empty_as_dash(&defaults.service_tier),
            empty_as_dash(&defaults.permission)
        ));
        Ok(())
    }

    fn set_defaults(&mut self) -> Result<(), String> {
        let raw = query(self);
        let mut defaults = hisyocode_core::defaults::load(&home());
        // `model=opus tier=flex effort=high permission=supervised`
        for part in raw.split_whitespace() {
            if let Some((key, value)) = part.split_once('=') {
                match key {
                    "model" => defaults.model = value.into(),
                    "effort" => defaults.effort = value.into(),
                    "tier" => defaults.service_tier = value.into(),
                    "permission" => defaults.permission = value.into(),
                    _ => return Err("未知の項目".into()),
                }
            }
        }
        hisyocode_core::defaults::save(&home(), &defaults)?;
        self.fill.note("既定を保存した");
        self.show_defaults()
    }

    fn cite_terminal(&mut self) -> Result<(), String> {
        let text = if self.focus == Focus::LoginTerminal {
            self.active_login_terminal_ref().map(term_text)
        } else {
            self.project_terminal_text()
        }
            .filter(|text| !text.trim().is_empty())
            .or_else(|| {
                let q = query(self);
                (!q.trim().is_empty()).then_some(q)
            })
            .ok_or("端末の出力が無い")?;
        let chip = hisyocode_core::context_chips::terminal_excerpt(&text, 240);
        if !self.composer.draft.is_empty() {
            self.composer.draft.push('\n');
        }
        self.composer.draft.push_str(&chip);
        self.focus_composer();
        self.fill.note("端末抜粋を入れた");
        Ok(())
    }

    fn cite_preview(&mut self) -> Result<(), String> {
        let q = query(self);
        let (path, note) = q.split_once(' ').unwrap_or((q.as_str(), ""));
        let path = if path.trim().is_empty() {
            self.file_view
                .as_ref()
                .map(|file| file.path.display().to_string())
                .unwrap_or_default()
        } else {
            path.to_string()
        };
        let chip = hisyocode_core::context_chips::preview_note(&path, note);
        if chip.is_empty() {
            return Err("プレビューが無い".into());
        }
        if !self.composer.draft.is_empty() {
            self.composer.draft.push('\n');
        }
        self.composer.draft.push_str(&chip);
        self.focus_composer();
        self.fill.note("プレビュー注釈を入れた");
        Ok(())
    }

    fn toggle_steer(&mut self) -> Result<(), String> {
        if !self.steer_allowed() {
            return Err("このプロバイダーは割り込み送信に対応していません".into());
        }
        self.fill.prefs.prefer_steer = !self.fill.prefs.prefer_steer;
        hisyocode_core::ui_prefs::save(&home(), &self.fill.prefs)?;
        if self.fill.prefs.prefer_steer {
            self.composer.send_mode = "steer".into();
            self.fill.note("割り込み送信に切り替え");
        } else {
            self.composer.send_mode = "queue".into();
            self.fill.note("キューに戻す");
        }
        Ok(())
    }

    pub(super) fn steer_allowed(&self) -> bool {
        self.live
            .providers
            .get(self.live.selected_provider)
            .map(|info| info.capabilities.steer)
            .unwrap_or(false)
    }

    fn resume_at_reset(&mut self) -> Result<(), String> {
        let now = self.sidebar.now_ms;
        let mut ready = false;
        let mut missing = true;
        let mut next: Option<u64> = None;
        for (_, state) in &self.live.usage {
            if let UsageState::Known { snapshot, .. } = state {
                missing = false;
                if let Some(reset) = hisyocode_core::limit_actions::earliest_reset_ms(&snapshot.windows, 0)
                {
                    if hisyocode_core::limit_actions::resume_at_reset_ready(reset, now) {
                        ready = true;
                    } else {
                        next = Some(next.map_or(reset, |cur| cur.min(reset)));
                    }
                }
            }
        }
        if missing {
            return Err("リセット時刻が無い".into());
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
            return Err("差分が無い".into());
        }
        self.fill.note(lines.join("\n"));
        Ok(())
    }

    fn show_branch_compare(&mut self) -> Result<(), String> {
        self.refresh_git_status_pub();
        let git = self.git_status.as_ref().ok_or("リポジトリが無い")?;
        let mut lines = vec![hisyocode_core::turn_diff::format_ahead_behind(git.ahead_behind)];
        lines.push(hisyocode_core::turn_diff::format_working(&git.changes));
        if let Some(cwd) = self.active_cwd() {
            let seen = hisyocode_core::file_seen::list(&home(), &cwd.display().to_string());
            if !seen.is_empty() {
                lines.push(format!("既読 {} 件", seen.len()));
                for path in seen.iter().take(8) {
                    lines.push(format!("- {path}"));
                }
            }
        }
        self.fill.note(lines.join("\n"));
        Ok(())
    }

    fn mark_seen(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let rel = query(self);
        let rel = rel.trim();
        if rel.is_empty() {
            return Err("パスが無い".into());
        }
        hisyocode_core::file_seen::mark(&home(), &cwd.display().to_string(), rel)?;
        self.fill.note(format!("既読にした: {rel}"));
        Ok(())
    }

    fn unmark_seen(&mut self) -> Result<(), String> {
        let cwd = self.require_cwd()?;
        let rel = query(self);
        hisyocode_core::file_seen::unmark(&home(), &cwd.display().to_string(), rel.trim())?;
        self.fill.note(format!("既読を外した: {}", rel.trim()));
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
            .ok_or("対象のプロバイダーが無い")?;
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
        self.start_provider_login(provider_name, location)?;
        let cmd = hisyocode_core::provider_login::login_cmd(kind);
        self.fill.note(format!("{} を起動した", cmd.label));
        Ok(())
    }

    fn list_instances(&mut self) -> Result<(), String> {
        let store = hisyocode_core::instances::InstanceStore::load(&home()).unwrap_or_default();
        let text = if store.items.is_empty() {
            "インスタンスは無い".into()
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
                _ => return Err("未知の項目".into()),
            }
        }
        if label.is_empty() {
            label = id.clone();
        }
        let mut store = hisyocode_core::instances::InstanceStore::load(&home()).unwrap_or_default();
        store.upsert(hisyocode_core::instances::ProviderInstance {
            id,
            provider,
            label,
            bin,
            extra_args,
            extra_env,
        }).map_err(|e| e.to_string())?;
        store.save(&home()).map_err(|e| e.to_string())?;
        self.fill.note("インスタンスを保存した");
        self.list_instances()
    }

    fn remove_instance(&mut self) -> Result<(), String> {
        let id = query(self);
        let mut store = hisyocode_core::instances::InstanceStore::load(&home()).unwrap_or_default();
        if !store.remove(id.trim()) {
            return Err("インスタンスが無い".into());
        }
        store.save(&home()).map_err(|e| e.to_string())?;
        self.fill.note("インスタンスを消した");
        Ok(())
    }

    fn open_in_editor(&mut self) -> Result<(), String> {
        let raw = query(self);
        let path = if raw.trim().is_empty() {
            self.file_view
                .as_ref()
                .map(|file| file.path.clone())
                .ok_or("ファイルが無い")?
        } else {
            PathBuf::from(raw.trim())
        };
        let text = hisyocode_core::file_view::open_in_editor(&path)?;
        self.fill.note(text);
        Ok(())
    }

    fn request_mcp_write(&mut self) -> Result<(), String> {
        let raw = query(self);
        let (id, label) = raw.split_once(' ').unwrap_or(("mcp-write", raw.as_str()));
        let pending = hisyocode_core::mcp_confirm::request(
            &home(),
            if id.trim().is_empty() { "mcp-write" } else { id.trim() },
            if label.trim().is_empty() { "MCP" } else { label.trim() },
            hisyocode_core::mcp_confirm::Scope::Write,
        )?;
        let text = pending
            .last()
            .map(hisyocode_core::mcp_confirm::confirm_text)
            .unwrap_or_else(|| "承認待ちを足した".into());
        self.pending_confirm = Some(crate::root::PendingConfirm {
            command: "mcp.approve".into(),
            title: "MCP の書き込み".into(),
            detail: text.clone(),
        });
        self.fill.note(text);
        Ok(())
    }

    fn decide_mcp(&mut self, approve: bool) -> Result<(), String> {
        let id = {
            let q = query(self);
            if q.trim().is_empty() {
                hisyocode_core::mcp_confirm::pending(&home())
                    .into_iter()
                    .next()
                    .map(|item| item.id)
                    .ok_or("承認待ちが無い")?
            } else {
                q.trim().to_string()
            }
        };
        let scope = hisyocode_core::mcp_confirm::decide(&home(), &id, approve)?;
        self.pending_confirm = None;
        self.fill.note(if approve {
            format!(
                "許可した: {}",
                scope.map(|s| s.label()).unwrap_or("なし")
            )
        } else {
            "拒否した".into()
        });
        Ok(())
    }

    fn add_job(&mut self) -> Result<(), String> {
        let raw = query(self);
        if raw.trim().is_empty() {
            return Err("題名が無い".into());
        }
        let (title, body) = raw.split_once(' ').unwrap_or((raw.as_str(), ""));
        let job = hisyocode_core::work::add(title.trim(), body);
        self.fill.note(format!("ジョブを作った: {}", job.id));
        Ok(())
    }

    fn assign_job(&mut self) -> Result<(), String> {
        let raw = query(self);
        let (job_id, agent_id) = raw.split_once(' ').ok_or("形式は job agent")?;
        hisyocode_core::work::assign(job_id.trim(), agent_id.trim())?;
        self.fill.note("ジョブを割り当てた");
        Ok(())
    }

    fn done_job(&mut self) -> Result<(), String> {
        let id = query(self);
        hisyocode_core::work::done(id.trim())?;
        self.fill.note("ジョブを完了にした");
        Ok(())
    }

    fn list_jobs(&mut self) -> Result<(), String> {
        let jobs = hisyocode_core::work::list();
        let text = if jobs.is_empty() {
            "ジョブは無い".into()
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
        let mut rows = hisyocode_core::usage_dash::by_model(&self.list.sessions);
        for row in &mut rows {
            row.model = self.models.display_name_for_id(&row.model).to_owned();
        }
        hisyocode_core::usage_dash::format(&rows)
    }

    fn show_usage_by_model(&mut self) -> Result<(), String> {
        let text = self.usage_by_model_text();
        self.fill.usage = Some(text.clone());
        self.fill.note(text);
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
        let (key, value) = raw.split_once(' ').ok_or("形式は key value")?;
        hisyocode_core::env_settings::set(&home(), key.trim(), value)?;
        self.show_env_settings()
    }

    fn resize_sidebar(&mut self, delta: i32) -> Result<(), String> {
        let width = (self.fill.sidebar.width as i32 + delta).max(0) as u32;
        self.fill.sidebar.width = hisyocode_core::sidebar_layout::clamp_width(width);
        self.fill.sidebar.collapsed = self.sidebar.collapsed;
        hisyocode_core::sidebar_layout::save(&home(), &self.fill.sidebar)?;
        self.fill.note(format!("サイドバー幅 {}", self.fill.sidebar.width));
        Ok(())
    }

    fn check_update(&mut self) -> Result<(), String> {
        let result = hisyocode_core::update::check()?;
        self.fill.note(format_update(&result));
        Ok(())
    }

    fn install_update(&mut self) -> Result<(), String> {
        let result = hisyocode_core::update::install()?;
        self.fill.note(format_update(&result));
        Ok(())
    }

    fn start_pin_drag(&mut self) -> Result<(), String> {
        let key = self.selected_key().ok_or("未選択")?;
        self.fill.pin_drag = Some(key.0);
        self.fill.note("ピンのドラッグを開始した");
        Ok(())
    }

    fn drop_pin(&mut self) -> Result<(), String> {
        let source = self.fill.pin_drag.clone().ok_or("ドラッグしていない")?;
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
        self.fill.note("ピンをドロップした");
        Ok(())
    }

    fn start_voice(&mut self) -> Result<(), String> {
        let Some(cmd) = hisyocode_core::voice_input::command() else {
            return Err(hisyocode_core::voice_input::missing_message().into());
        };
        if !hisyocode_core::voice_input::available(&cmd) {
            return Err(hisyocode_core::voice_input::missing_message().into());
        }
        let child = hisyocode_core::sys::cmd(&cmd.program)
            .spawn()
            .map_err(|e| format!("起動できない: {e}"))?;
        self.running_actions.insert((None, "voice-input".into()), child);
        self.fill.note("音声入力を起動した");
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
        let names: Vec<&str> = allowed.iter().map(crate::composer::permission_label).collect();
        let mut text = format!("出せる権限: {}", names.join(" / "));
        if allowed.len() == 1 {
            text.push_str("（このプロバイダーは毎回承認）");
        }
        text
    }

    pub(crate) fn cycle_allowed_permission(&mut self) -> Result<(), String> {
        let allowed = self.composer_permissions();
        let mode = hisyocode_core::mode_filter::cycle(self.current_permission(), &allowed);
        self.set_composer_permission(mode);
        let names: Vec<&str> = allowed.iter().map(crate::composer::permission_label).collect();
        self.fill.note(format!(
            "権限: {}（出せる権限 {} 件: {}）",
            crate::composer::permission_label(&self.current_permission()),
            allowed.len(),
            names.join(" / ")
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

fn term_text(term: &hisyocode_core::terminal::Terminal) -> String {
    let snapshot = term.snapshot();
    hisyocode_core::terminal::display_lines(&snapshot.lines)
        .map(|(text, _)| text)
        .collect::<Vec<_>>()
        .join("\n")
}

fn format_update(result: &hisyocode_core::update::UpdateResult) -> String {
    let span = format!("{} → {}", result.local, result.remote);
    if result.pulled {
        format!("更新した: {span}")
    } else if result.available {
        if result.message.is_empty() {
            format!("更新がある: {span}")
        } else {
            format!("更新がある: {span}（{}）", result.message)
        }
    } else if result.local.is_empty() {
        "更新の確認先が無い（ソースの作業コピーで動いていない）".into()
    } else if !result.message.is_empty() {
        result.message.clone()
    } else {
        format!("最新: {}", result.local)
    }
}

#[cfg(test)]
mod update_label_tests {
    use super::format_update;
    use hisyocode_core::update::UpdateResult;

    fn result(available: bool, pulled: bool, local: &str, message: &str) -> UpdateResult {
        UpdateResult {
            available,
            pulled,
            local: local.into(),
            remote: "bbb".into(),
            message: message.into(),
        }
    }

    #[test]
    fn update_label_says_whether_an_update_exists() {
        assert_eq!(
            format_update(&result(true, false, "aaa", "件名")),
            "更新がある: aaa → bbb（件名）"
        );
        assert_eq!(format_update(&result(false, false, "aaa", "")), "最新: aaa");
        assert_eq!(format_update(&result(false, true, "aaa", "更新した")), "更新した: aaa → bbb");
        assert!(format_update(&result(false, false, "", "")).starts_with("更新の確認先が無い"));
    }
}
