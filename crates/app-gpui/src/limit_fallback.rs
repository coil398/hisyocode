//! 上限に達した会話を、設定した予備のアカウントやモデルで自動で続ける。

use super::*;
use hisyocode_core::{
    agent::LocatedLimit,
    agent_projects::{self, accounts},
    limit_fallback::{self, Rule, Step},
    usage_history::LimitCache,
};

/// 切り替え済みの印。成功したターンが続いたら消す。
#[derive(Default)]
pub(crate) struct FallbackState {
    turn_index: Option<u32>,
    tried: Vec<String>,
}

impl FallbackState {
    fn should_process(&self, session: &Session) -> bool {
        session.turns.last().is_some_and(|turn| self.turn_index.is_none_or(|index| turn.index > index))
    }

    fn should_reset_after(&self, session: &Session) -> bool {
        session.turns.last().is_some_and(|turn| {
            self.turn_index.is_some_and(|index| turn.index > index)
                && turn.status == TurnStatus::Completed
                && turn.items.iter().any(|item| matches!(item, TurnItem::UserMessage { .. }))
        })
    }

    fn mark_processed(&mut self, session: &Session) {
        if let Some(turn) = session.turns.last() {
            self.turn_index = Some(turn.index);
        }
    }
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

fn next_project_step(
    mut rule: Rule, limits: &[LocatedLimit], location: &Location, now: u64,
    account: Option<&str>, model: Option<&str>, tried: &[String],
) -> Option<Step> {
    rule.accounts.retain(|name| {
        let target = (!name.is_empty()).then_some(name.as_str());
        target != account && !tried.contains(&format!("account:{name}"))
    });
    let provider = ProviderId(rule.provider.clone());
    let selected = accounts::choose(&rule.accounts, limits, location, &provider, model, now)
        .filter(|selection| !selection.all_limited)
        .map(|selection| rule.accounts.swap_remove(selection.index));
    rule.accounts.clear();
    rule.accounts.extend(selected);
    limit_fallback::next_step(&rule, account, model, tried)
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
                if state.should_reset_after(session) {
                    self.limit_fallback.remove(&key);
                }
            }
            if !limited || self.limit_fallback.get(&key).is_some_and(|state| !state.should_process(session)) {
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
        state.mark_processed(&session);
        let mut rule = limit_fallback::list(&home).into_iter().find(|rule| rule.provider == provider)
            .unwrap_or_else(|| Rule { provider: provider.clone(), ..Rule::default() });
        let account = self.thread_account_profile(&session).map(str::to_owned);
        let model = self.thread_turn_options(&key).model.or_else(|| session.model.model.clone());
        let tried = &self.limit_fallback[&key].tried;
        let project_home = self.refresh_home();
        let project = agent_projects::project_of(&project_home, &key)
            .and_then(|id| match id {
                Some(id) => agent_projects::load(&project_home, &id),
                None => Ok(None),
            })
            .unwrap_or_else(|error| {
                hisyocode_core::dlog::err("thread.limit_fallback", &format!("thread={} {error}", key.0));
                None
            });
        let allowed = project.and_then(|mut project| project.accounts.remove(&provider))
            .filter(|allowed| !allowed.is_empty());
        let step = if let Some(allowed) = allowed {
            let allowed_count = allowed.len();
            rule.accounts = allowed;
            let step = next_project_step(
                rule, &LimitCache::load(&project_home).local, &self.live.session_location(&session), now,
                account.as_deref(), model.as_deref(), tried,
            );
            let target = match &step {
                Some(Step::Account(_)) => "account",
                Some(Step::Model(_)) => "model",
                None => "none",
            };
            hisyocode_core::dlog::kv("thread.limit_fallback", &[
                ("thread", &key.0), ("provider", &provider),
                ("allowed", &allowed_count.to_string()), ("target", target),
            ]);
            step
        } else {
            limit_fallback::next_step(&rule, account.as_deref(), model.as_deref(), tried)
        };
        let Some(step) = step else { return };
        self.limit_fallback.entry(key.clone()).or_default().tried.push(step.key());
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
    pub(super) fn continue_after_fallback(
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
        self.enqueue_queue_prompt(key.clone(), &text, Vec::new(), now)?;
        if let Some(completed_at_ms) = session_list::usage_limit_completed_at(session) {
            self.finish_auto_resume_after_fallback(&key, completed_at_ms);
        }
        self.fill.note(format!("{label}に切り替えました"));
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{RateLimitSnapshot, RateWindow, UsageState};

    #[test]
    fn picks_project_accounts_by_remaining_usage_then_models() {
        let provider = ProviderId("claude".into());
        let limits = [("limited", 100.0), ("work", 60.0), ("sub", 20.0)]
            .map(|(name, used_percent)| LocatedLimit {
                provider: provider.clone(),
                location: Location::Native,
                account: Some(name.into()),
                state: UsageState::Known {
                    snapshot: RateLimitSnapshot {
                        plan: None,
                        windows: vec![RateWindow {
                            label: "7d".into(),
                            used_percent,
                            resets_at_ms: Some(20),
                            window_minutes: None,
                        }],
                    },
                    at_ms: 1,
                },
            });
        let rule = Rule {
            provider: provider.0,
            accounts: ["limited", "work", "sub", ""].map(str::to_owned).to_vec(),
            models: Vec::new(),
        };
        let next = |rule, account, tried: &[String]| {
            next_project_step(rule, &limits, &Location::Native, 10, account, Some("opus"), tried)
        };
        let first = next(rule.clone(), None, &[]).unwrap();
        assert_eq!(first, Step::Account(Some("sub".into())));
        let tried = vec![first.key(), Step::Account(None).key()];
        assert_eq!(next(rule.clone(), Some("sub"), &tried), Some(Step::Account(Some("work".into()))));
        assert_eq!(next(rule.clone(), Some("work"), &tried), None);
        let rule = Rule { models: vec!["sonnet".into()], ..rule };
        assert_eq!(next(rule, Some("work"), &tried), Some(Step::Model("sonnet".into())));
    }

    #[test]
    fn summarized_turn_indices_advance_fallbacks_until_success_resets_them() {
        let rule = Rule {
            provider: "claude".into(),
            accounts: Vec::new(),
            models: ["backup-1", "backup-2"].map(str::to_owned).to_vec(),
        };
        let mut session = super::super::test_session(
            "fallback-sequence", "usage limit", TurnStatus::Failed(ErrorClass::UsageLimit),
        );
        session.agent = AgentKind::Claude;
        session.turns.truncate(1);
        session.turns[0].index = 0;
        let mut state = FallbackState::default();

        assert_eq!(session.turns.len(), 1, "history summaries contain only the last turn");
        assert!(state.should_process(&session));
        let first = limit_fallback::next_step(&rule, None, session.model.model.as_deref(), &state.tried).unwrap();
        assert_eq!(first, Step::Model("backup-1".into()));
        state.tried.push(first.key());
        state.mark_processed(&session);

        session.turns[0].index = 1;
        session.model.model = Some("backup-1".into());
        assert_eq!(session.turns.len(), 1);
        assert!(state.should_process(&session));
        let second = limit_fallback::next_step(&rule, None, session.model.model.as_deref(), &state.tried).unwrap();
        assert_eq!(second, Step::Model("backup-2".into()));
        state.tried.push(second.key());
        state.mark_processed(&session);

        session.turns[0].index = 2;
        session.model.model = Some("backup-2".into());
        assert!(state.should_process(&session));
        assert_eq!(limit_fallback::next_step(&rule, None, session.model.model.as_deref(), &state.tried), None);
        state.mark_processed(&session);
        assert!(!state.should_process(&session), "an exhausted turn is handled once");

        session.turns[0].index = 3;
        session.turns[0].status = TurnStatus::Running;
        assert!(!state.should_reset_after(&session));
        session.turns[0].status = TurnStatus::Interrupted;
        assert!(!state.should_reset_after(&session));
        assert_eq!(state.tried.len(), 2);
        session.turns[0].status = TurnStatus::Completed;
        assert!(!state.should_reset_after(&session), "a resume hook without a user request is not success");
        session.turns[0].items.push(TurnItem::UserMessage { text: String::new() });
        assert!(state.should_reset_after(&session));

        state = FallbackState::default();
        session.turns[0].index = 4;
        session.turns[0].status = TurnStatus::Failed(ErrorClass::UsageLimit);
        session.model.model = Some("backup-2".into());
        assert!(state.should_process(&session));
        assert_eq!(limit_fallback::next_step(&rule, None, session.model.model.as_deref(), &state.tried),
            Some(Step::Model("backup-1".into())));
    }
}
