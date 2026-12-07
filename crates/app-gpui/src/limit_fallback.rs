//! 上限に達した会話を、設定した予備のアカウントやモデルで自動で続ける。

use super::*;
use hisyocode_core::limit_fallback::{self, Step};

/// 切り替え済みの印。成功したターンが続いたら消す。
#[derive(Default)]
pub(crate) struct FallbackState {
    turns: usize,
    tried: Vec<String>,
}

/// 直近のターンが上限で終わってから、この時間内の会話だけ切り替える。
const RECENT_MS: u64 = 5 * 60_000;

fn limited_last_turn(session: &Session, now_ms: u64) -> bool {
    session.turns.last().is_some_and(|turn| {
        let limited = matches!(turn.status, TurnStatus::Failed(ErrorClass::UsageLimit))
            || turn.items.iter().any(|item| matches!(item, TurnItem::Error { class: ErrorClass::UsageLimit, .. }));
        limited && turn.completed_at.is_none_or(|at| now_ms.saturating_sub(at) < RECENT_MS)
    })
}

impl RootView {
    /// 上限に達した会話を一つ見つけ、次の予備へ切り替えて「続けてください」を待ち行列へ入れる。
    pub(super) fn drive_limit_fallback(&mut self) {
        if !self.desktop_services || self.limit_fallback_busy {
            return;
        }
        let now = crate::sidebar::now_ms();
        let Some(supervisor) = self.live.supervisor_handle() else { return };
        let mut found = None;
        for session in &self.list.sessions {
            let key = ThreadKey::of(session);
            let limited = limited_last_turn(session, now);
            if let Some(state) = self.limit_fallback.get(&key) {
                if !limited && session.turns.len() > state.turns {
                    self.limit_fallback.remove(&key);
                }
            }
            if !limited || self.limit_fallback.get(&key).is_some_and(|state| state.turns >= session.turns.len()) {
                continue;
            }
            let thread = ThreadId(session.id.0.clone());
            if supervisor.status(&thread).is_none_or(queue_thread_busy) {
                continue;
            }
            found = Some((key, session.clone(), thread));
            break;
        }
        let Some((key, session, thread)) = found else { return };
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let provider = session_list::runtime_name(&session.agent).to_owned();
        let state = self.limit_fallback.entry(key.clone()).or_default();
        state.turns = session.turns.len();
        let Some(rule) = limit_fallback::list(&home).into_iter().find(|rule| rule.provider == provider) else { return };
        let account = self.thread_account_profile(&session).map(str::to_owned);
        let model = self.thread_turn_options(&key).model.or_else(|| session.model.model.clone());
        let state = self.limit_fallback.entry(key.clone()).or_default();
        let Some(step) = limit_fallback::next_step(&rule, account.as_deref(), model.as_deref(), &state.tried) else { return };
        state.tried.push(step.key());
        if let Err(error) = self.start_limit_fallback(key.clone(), session, thread, provider, step) {
            let _ = self.thread_failed(Some(key), error);
        }
    }

    fn start_limit_fallback(
        &mut self, key: ThreadKey, session: Session, thread: ThreadId, provider: String, step: Step,
    ) -> Result<(), String> {
        match step {
            Step::Model(id) => {
                let effort = self.thread_turn_options(&key).effort;
                self.save_thread_model_effort(key.clone(), Some(id.clone()), effort);
                self.turn_options.entry(key.clone()).or_default().model = Some(id.clone());
                self.continue_after_fallback(&key, &session, &thread, format!("モデル {id}"))
            }
            Step::Account(name) => {
                if !hisyocode_core::account_profiles::supported(&provider) {
                    return Err("このプロバイダーではアカウントを替えられません".into());
                }
                let supervisor = self.live.supervisor_handle().ok_or("このスレッドはアプリから操作できません")?;
                let (_, params, native) = supervisor.start_meta(&thread).ok_or("このスレッドはアプリから操作できません")?;
                let native_id = native.ok_or("会話 ID がありません")?;
                let base = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
                let label = match &name {
                    Some(name) => format!("アカウント「{}」", self.account_label(&provider, Some(name))),
                    None => "既定のアカウント".into(),
                };
                let target = name.clone();
                let work_thread = thread.clone();
                self.limit_fallback_busy = true;
                self.serial_command("thread.limitFallback", move || {
                    supervisor.switch_account(&work_thread, target.clone(), || {
                        let conversation = hisyocode_core::account_transfer::Conversation {
                            provider: &provider, location: &params.location, cwd: &params.cwd, native_id: &native_id,
                        };
                        hisyocode_core::account_transfer::copy_conversation(
                            &hisyocode_core::sys::home_dir(), &conversation, params.account_profile.as_deref(), target.as_deref(),
                        )?;
                        let mut meta = hisyocode_core::event_replay::load_meta(&base, &work_thread.0)
                            .ok_or("会話の履歴を読めません")?;
                        meta.account_profile = target.clone();
                        hisyocode_core::event_replay::save_meta(&base, &meta)
                    })
                }, move |root, result| {
                    root.limit_fallback_busy = false;
                    result?;
                    root.live.update_thread_account(&thread, name.clone());
                    root.thread_accounts.insert(key.clone(), name);
                    root.continue_after_fallback(&key, &session, &thread, label)
                })
            }
        }
    }

    /// 切り替えた先で会話を開き直し、続きの依頼を待ち行列へ入れる。
    fn continue_after_fallback(
        &mut self, key: &ThreadKey, session: &Session, thread: &ThreadId, label: String,
    ) -> Result<(), String> {
        let exited = self.live.supervisor_handle()
            .and_then(|supervisor| supervisor.status(thread))
            .is_none_or(|status| status.is_exited());
        if exited {
            self.resume_owned_session(session)?;
        }
        let text = format!("上限に達したため{label}に切り替えました。続けてください。");
        let key = key.clone();
        let now = self.sidebar.now_ms;
        self.update_queue(move |queue| queue.enqueue(key, &text, now))?;
        self.fill.note(format!("{label}に切り替えました"));
        Ok(())
    }
}
