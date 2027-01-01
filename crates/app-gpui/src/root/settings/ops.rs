//! 作業の継続と PC の資源まわり。スリープ抑止、閉じても続ける、止まった作業の再開、待機中の休止など、画面を持たない常時の処理。

use std::collections::BTreeSet;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use gpui::Context;
use hisyocode_core::agent::{SessionStatus, ThreadId, TurnOptions};
use hisyocode_core::agent_projects::runner::Runner;
use hisyocode_core::sys::KeepAwake;
use hisyocode_core::threads::ThreadKey;

use super::refresh::ThreadJob;
use super::RootView;

const HIBERNATE_CHECK: Duration = Duration::from_secs(30);
const RESUME_PROMPT: &str = "続けてください";

#[derive(Default)]
pub(in crate::root) struct Ops {
    awake: Option<KeepAwake>,
    awake_failed: bool,
    /// 閉じる操作を受けたあと、作業が終わったら終了する。
    pub(in crate::root) quit_when_idle: bool,
    pub(in crate::root) quit_now: bool,
    hibernate_checked: Option<Instant>,
    /// 休止した会話。開くと同じ会話でつなぎ直す。
    pub(in crate::root) hibernated: BTreeSet<ThreadKey>,
    /// 前回の終了時に作業中だった会話。再開を処理するまで Some。
    resume: Option<Vec<String>>,
    project_runner_after: Option<WorkResumeJobs>,
    project_runner: Option<Arc<Runner>>,
    /// 最初の一覧読み込みで再開を処理し終えたら true。保存はそれ以後に始める。
    loaded: bool,
    saved_working: Vec<String>,
}

struct WorkResumeJobs {
    pending: BTreeSet<ThreadKey>,
    failed_sends: mpsc::Receiver<ThreadId>,
}

impl Ops {
    /// 前回の終了時に作業中だった会話を読み込む。以後は作業中の会話を保存し続ける。
    pub(in crate::root) fn load_resume(&mut self, home: &std::path::Path) {
        let previous = hisyocode_core::queue::resume_work::load(home);
        self.saved_working = previous.clone();
        self.resume = Some(previous);
    }
}

impl RootView {
    fn working_threads(&self) -> Vec<String> {
        let mut working: Vec<String> = self
            .live
            .threads
            .iter()
            .filter(|thread| matches!(thread.status, SessionStatus::Running | SessionStatus::WaitingApproval))
            .map(|thread| thread.thread_id.0.clone())
            .collect();
        working.sort();
        working
    }

    /// この PC で AI が作業している間だけスリープを止める。
    pub(in crate::root) fn sync_keep_awake(&mut self) {
        let working = self.fill.prefs.keep_awake
            && self
                .live
                .threads
                .iter()
                .any(|thread| thread.status == SessionStatus::Running);
        if !working {
            self.ops.awake = None;
            self.ops.awake_failed = false;
        } else if self.ops.awake.is_none() && !self.ops.awake_failed {
            match KeepAwake::acquire() {
                Ok(awake) => self.ops.awake = Some(awake),
                Err(error) => {
                    self.ops.awake_failed = true;
                    hisyocode_core::dlog::err("app.keep-awake", &error);
                }
            }
        }
    }

    /// ウィンドウを閉じる操作に対し、作業中なら閉じずに最小化して続ける。続けるなら true。
    pub(in crate::root) fn hold_for_work(&mut self) -> bool {
        let hold = self.fill.prefs.keep_running && !self.working_threads().is_empty();
        self.ops.quit_when_idle = hold;
        hold
    }

    /// 更新のたびに呼ぶ。終了、作業中の会話の記録、待機中の会話の休止を進める。
    pub(in crate::root) fn drive_ops(&mut self, cx: &mut Context<Self>) {
        self.save_working_threads();
        if self.ops.quit_now || self.ops.quit_when_idle && self.working_threads().is_empty() {
            self.ops.quit_now = false;
            self.ops.quit_when_idle = false;
            cx.quit();
            return;
        }
        self.hibernate_idle_threads(cx);
        self.forget_restarted_stops();
    }

    /// 止めたあとに動き出したスレッドは、停止の表示を外す。
    fn forget_restarted_stops(&mut self) {
        let live = &self.live;
        self.resources.stopped.retain(|id, seen| {
            let exited = live.thread_info(id).is_none_or(|thread| thread.status.is_exited());
            if exited {
                *seen = true;
            }
            exited || !*seen
        });
    }

    fn save_working_threads(&mut self) {
        let (Some(home), true) = (self.term_base.clone(), self.ops.loaded) else { return };
        if !self.fill.prefs.resume_work {
            return;
        }
        let working = self.working_threads();
        if working == self.ops.saved_working {
            return;
        }
        let saved = working.clone();
        match self.save_state_file("ops.working_threads", move || hisyocode_core::queue::resume_work::save(&home, &saved)) {
            Ok(()) => self.ops.saved_working = working,
            Err(error) => hisyocode_core::dlog::err("app.resume-work", &error),
        }
    }

    pub(in crate::root) fn hibernate_keep_threads(&self) -> Vec<ThreadId> {
        self
            .list
            .sessions
            .iter()
            .filter(|session| {
                let key = ThreadKey::of(session);
                self.selected_key().as_ref() == Some(&key)
                    || self.thread_send_pending(&key)
                    || self.refresh.reconnecting.contains_key(&key)
                    || self.queue.threads.get(&key).is_some_and(|queue| !queue.items.is_empty())
            })
            .map(|session| ThreadId(session.id.0.clone()))
            .chain(self.side.thread.clone())
            .chain(self.remote_delegations.iter().filter(|link| link.parent_remote.is_none() && !link.delivered)
                .map(|link| link.parent_thread.clone()))
            .collect()
    }

    fn hibernate_idle_threads(&mut self, cx: &mut Context<Self>) {
        if !self.fill.prefs.hibernate || self.ops.hibernate_checked.is_some_and(|at| at.elapsed() < HIBERNATE_CHECK) {
            return;
        }
        self.ops.hibernate_checked = Some(Instant::now());
        let Some(supervisor) = self.live.supervisor_handle() else { return };
        let keep = self.hibernate_keep_threads();
        let idle_ms = u64::from(self.fill.prefs.hibernate_minutes.max(1)) * 60_000;
        cx.spawn(async move |root, cx| {
            let stopped = cx
                .background_executor()
                .spawn(async move { supervisor.hibernate_idle(hisyocode_core::sys::now_ms(), idle_ms, &keep) })
                .await;
            let stopped = match stopped {
                Ok(stopped) => stopped,
                Err(error) => {
                    let _ = root.update(cx, |root, cx| {
                        root.fill.announce_error(&error.to_string());
                        cx.notify();
                    });
                    return;
                }
            };
            if stopped.is_empty() {
                return;
            }
            let _ = root.update(cx, |root, cx| {
                for thread in &stopped {
                    if let Some(session) = root.list.sessions.iter().find(|session| session.id.0 == thread.0) {
                        root.ops.hibernated.insert(ThreadKey::of(session));
                    }
                }
                hisyocode_core::dlog::kv("agent.hibernate", &[("threads", &stopped.len().to_string())]);
                cx.notify();
            });
        })
        .detach();
    }

    /// 前回の終了時に作業中だった会話の続きを始める。会話の一覧を最初に読み込んだ直後に呼ぶ。
    pub(in crate::root) fn resume_interrupted_work(&mut self, cx: &mut Context<Self>) {
        let ids = self.ops.resume.take();
        self.ops.loaded = true;
        let mut resuming = BTreeSet::new();
        let (failed_send, failed_sends) = mpsc::channel();
        self.start_work_resume_jobs(ids, &mut resuming, failed_send, cx);
        self.ops.project_runner_after = Some(WorkResumeJobs { pending: resuming, failed_sends });
        self.start_project_runner_after_resume();
    }

    fn start_work_resume_jobs(
        &mut self,
        ids: Option<Vec<String>>,
        resuming: &mut BTreeSet<ThreadKey>,
        failed_send: mpsc::Sender<ThreadId>,
        cx: &mut Context<Self>,
    ) {
        let Some(ids) = ids.filter(|_| self.fill.prefs.resume_work) else { return };
        let Some(home) = self.term_base.clone() else { return };
        let mut resumed = 0;
        for id in ids {
            let Some(session) = self.list.sessions.iter().find(|session| session.id.0 == id).cloned() else { continue };
            let key = ThreadKey::of(&session);
            if hisyocode_core::threads::is_deleted(self.sidebar.store.threads.get(&key))
                || self.refresh.reconnecting.contains_key(&key)
                || self.external_writer_active_for(&key)
                || self.local_thread_state(Some(&session)).is_some_and(|(_, status)| !status.is_exited())
            {
                continue;
            }
            let permission = self.session_permission(&session);
            let options = self.thread_turn_options(&key);
            let client = self.live.client();
            let folders = session.cwd.as_deref().map(|cwd| self.checkpoint_folders(Some(&key), cwd)).unwrap_or_default();
            let session = crate::session_list::session_metadata(&session);
            let home = home.clone();
            let failed_send = failed_send.clone();
            let job = ThreadJob::spawn("agent.resume.work", move || {
                let thread = crate::live::LivePanel::resume_session_in(client.as_ref(), &home, &session, &options, permission)?;
                if let Err(error) = crate::live::LivePanel::send_existing_input(
                    client.as_ref(), &thread, RESUME_PROMPT, &[], &TurnOptions {
                        plan_mode: options.plan_mode,
                        permission_mode: options.plan_mode.and(options.permission_mode.clone()),
                        ..TurnOptions::default()
                    }, None, Some((&home, &folders)),
                ) {
                    let _ = failed_send.send(thread);
                    return Err(error);
                }
                Ok(crate::live::ResumeAttempt::Connected(thread))
            });
            if let Ok(job) = job {
                resuming.insert(key.clone());
                self.refresh.reconnecting.insert(key, job);
                resumed += 1;
            }
        }
        if resumed > 0 {
            self.fill.note(format!("作業中だった会話を {resumed} 件再開しました"));
            cx.notify();
        }
    }

    pub(in crate::root) fn wake_project_runner(&self) {
        if let Some(runner) = &self.ops.project_runner {
            runner.wake();
        }
    }

    pub(in crate::root) fn start_project_runner_after_resume(&mut self) {
        if self.ops.project_runner.is_some() {
            return;
        }
        let Some(resuming) = &mut self.ops.project_runner_after else {
            return;
        };
        resuming.pending.retain(|key| self.refresh.reconnecting.contains_key(key));
        if !resuming.pending.is_empty() {
            return;
        }
        let failed_sends = resuming.failed_sends.try_iter().collect();
        self.ops.project_runner_after = None;
        if let (Some(home), Some(supervisor)) =
            (self.term_base.clone(), self.live.supervisor_handle())
        {
            match Runner::start(home, &supervisor, failed_sends) {
                Ok(runner) => {
                    let runner = Arc::new(runner);
                    self.settings.phone_sidebar.set_project_runner(&runner);
                    self.ops.project_runner = Some(runner);
                }
                Err(error) => hisyocode_core::dlog::err("agent_projects.worker_start", &error.to_string()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext as _;
    use hisyocode_core::agent::location::Location;
    use hisyocode_core::agent::{ProviderId, ThreadInfo};

    fn thread(status: SessionStatus) -> ThreadInfo {
        ThreadInfo {
            thread_id: ThreadId("h-1".into()),
            provider: ProviderId("fake".into()),
            account_profile: None,
            native_session_id: None,
            status,
            pending_approvals_count: 0,
            started_at_ms: 0,
            location: Location::Native,
            supports_images: false,
            prompt_title: None,
            available_commands: None,
            sidebar: None,
            parent: None,
            delegated: false,
            last_outcome: None,
        }
    }

    #[test]
    fn closing_is_held_only_while_an_ai_is_working() {
        let mut root = RootView::new();
        assert!(!root.hold_for_work());
        root.live.threads = vec![thread(SessionStatus::Idle)];
        assert!(!root.hold_for_work());
        root.live.threads = vec![thread(SessionStatus::Running)];
        assert!(root.hold_for_work());
        assert!(root.ops.quit_when_idle);
        root.fill.prefs.keep_running = false;
        assert!(!root.hold_for_work());
        assert!(!root.ops.quit_when_idle);
    }

    #[test]
    fn working_threads_are_saved_only_after_the_first_load() {
        let dir = tempfile::tempdir().unwrap();
        let mut root = RootView::new();
        root.term_base = Some(dir.path().to_path_buf());
        root.fill.prefs.resume_work = true;
        root.ops.load_resume(dir.path());
        root.save_working_threads();
        assert!(hisyocode_core::queue::resume_work::load(dir.path()).is_empty());
        assert!(!dir.path().join("working.json").exists());
        root.ops.resume = None;
        root.ops.loaded = true;
        root.live.threads = vec![thread(SessionStatus::Running)];
        root.save_working_threads();
        assert_eq!(hisyocode_core::queue::resume_work::load(dir.path()), vec!["h-1".to_string()]);
    }

    #[test]
    fn project_runner_starts_after_the_startup_resume_job_finishes() {
        let home = tempfile::tempdir().unwrap();
        let mut root = RootView::new();
        root.live = crate::live::LivePanel::new(Box::new(crate::live::LocalAgent::fake(
            hisyocode_core::agent::FakeScript::new("native"),
        )));
        root.term_base = Some(home.path().to_owned());
        let key = ThreadKey::for_runtime("fake", "thread");
        let (done, result) = std::sync::mpsc::channel();
        root.refresh
            .reconnecting
            .insert(key.clone(), ThreadJob(result));
        let (_failed_send, failed_sends) = mpsc::channel();
        root.ops.project_runner_after = Some(WorkResumeJobs {
            pending: BTreeSet::from([key]),
            failed_sends,
        });
        root.start_project_runner_after_resume();
        assert!(root.ops.project_runner.is_none());

        done.send(Err("再開できませんでした".into())).unwrap();
        assert!(root.poll_agent_jobs());
        assert!(root.ops.project_runner.is_some());
        assert!(root.ops.project_runner_after.is_none());
    }

    #[gpui::test]
    fn finished_work_is_saved_before_the_window_closes(cx: &mut gpui::TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let root = cx.new(|_| RootView::new());
        root.update(cx, |root, cx| {
            root.term_base = Some(dir.path().to_path_buf());
            root.fill.prefs.resume_work = true;
            root.fill.prefs.keep_running = true;
            root.ops.loaded = true;
            root.live.threads = vec![thread(SessionStatus::Running)];
            root.drive_ops(cx);
            assert_eq!(hisyocode_core::queue::resume_work::load(dir.path()), vec!["h-1".to_string()]);
            assert!(root.hold_for_work());
            root.live.threads = vec![thread(SessionStatus::Idle)];
            root.drive_ops(cx);
            assert!(hisyocode_core::queue::resume_work::load(dir.path()).is_empty());
        });
    }
}
