//! 作業が終わったスレッドの判定と自動アーカイブ。

use std::collections::BTreeMap;
#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
#[cfg(test)]
use std::sync::Arc;

use gpui::{Context, Window};
use hisyocode_core::{
    automation::finish_judge::{self, Provider},
    desktop::notify::{Activity, Kind},
    session::{Session, TurnItem},
    threads::{self, Placement, ThreadKey},
    ui_prefs::Marker,
};

use super::{RootView, WorktreeArchiveWait};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Pending {
    marker: Marker,
    started: bool,
}

#[cfg(test)]
type Judge = dyn Fn(Provider, &Path, &str) -> bool + Send + Sync;

#[derive(Default)]
pub(crate) struct FinishArchive {
    pending: BTreeMap<ThreadKey, Pending>,
    #[cfg(test)]
    judge: Option<Arc<Judge>>,
}

impl FinishArchive {
    pub(crate) fn clear(&mut self) {
        self.pending.clear();
    }

    pub(in crate::root) fn has_waiting(&self) -> bool {
        self.pending.values().any(|pending| !pending.started)
    }
}

impl RootView {
    pub(in crate::root) fn observe_finish_archive(
        &mut self,
        key: &ThreadKey,
        source: &ThreadKey,
        activity: Activity,
    ) {
        if key.0.starts_with('@') || key.0.starts_with("hermes:") {
            return;
        }
        self.finish_archive.pending.remove(key);
        if self.fill.prefs.finish_archive.enabled
            && activity.kind == Kind::Completed
            && self.active_switch_key(key) == source
        {
            self.finish_archive.pending.insert(
                key.clone(),
                Pending {
                    marker: activity.marker(),
                    started: false,
                },
            );
        }
    }

    fn finish_archive_excluded(&self, key: &ThreadKey, session: &Session) -> bool {
        let active = self.active_switch_session(session);
        if [session, active].into_iter().any(|row| {
            row.parent.is_some()
                || self
                    .sidebar
                    .store
                    .threads
                    .get(&ThreadKey::of(row))
                    .is_some_and(|meta| meta.parent.is_some() || meta.side_session)
                || self
                    .live
                    .thread_info(&row.id.0)
                    .is_some_and(|thread| thread.delegated || thread.parent.is_some())
        }) || self.remote_delegations.iter().any(|link| {
            link.child_remote.is_none()
                && (link.child_key == *key
                    || self.thread_anchor(
                        &self.local_delegation_key(&link.child_key, &link.child_thread),
                    ) == *key)
        }) || self.coordinated_project(key).is_some()
        {
            return true;
        }

        self.agent_projects
            .entries
            .iter()
            .filter_map(|project| self.agent_projects.board(&project.id))
            .flat_map(|board| &board.tasks)
            .any(|task| {
                task.thread.as_ref().is_some_and(|thread| {
                    let task_key =
                        ThreadKey::for_runtime(task.launch.provider.as_str(), thread.as_str());
                    self.project_board_thread(&task_key).as_ref() == Some(key)
                })
            })
    }

    fn finish_archive_eligible(&self, key: &ThreadKey, session: &Session) -> bool {
        let meta = self.sidebar.store.threads.get(key);
        !meta.is_some_and(|meta| {
            meta.pin.is_some()
                || matches!(
                    threads::effective_placement(meta, self.sidebar.now_ms),
                    Placement::Snoozed { .. }
                        | Placement::Archived { .. }
                        | Placement::Deleted { .. }
                )
        }) && !self.auto_placement_blocked(session)
            && !self.thread_send_pending(key)
            && !self
                .queue
                .threads
                .get(key)
                .is_some_and(|queue| !queue.items.is_empty())
    }

    pub(in crate::root) fn recheck_finish_archive(&mut self, cx: &mut Context<Self>) {
        let prefs = self.fill.prefs.finish_archive;
        if !prefs.enabled {
            self.finish_archive.clear();
            return;
        }
        let waiting = self
            .finish_archive
            .pending
            .iter()
            .filter_map(|(key, pending)| {
                (!pending.started).then_some((key.clone(), pending.marker))
            })
            .collect::<Vec<_>>();
        for (key, marker) in waiting {
            let Some(session) = self.sidebar_session(&key) else {
                continue;
            };
            if self.finish_archive_excluded(&key, session) {
                self.finish_archive.pending.remove(&key);
                continue;
            }
            if !self.finish_archive_eligible(&key, session) {
                continue;
            }
            let active = self.active_switch_session(session);
            let active_key = ThreadKey::of(active);
            if &active_key != self.active_switch_key(&key) {
                continue;
            }
            let home = self.refresh_home();
            let supervisor = self.live.supervisor_handle();
            let history_keys: Vec<_> = self.provider_switch.store.chains.get(&key).map_or_else(
                || vec![active_key.clone()],
                |chain| {
                    chain
                        .segments
                        .iter()
                        .map(|segment| segment.key.clone())
                        .collect()
                },
            );
            let histories = history_keys
                .iter()
                .filter_map(|key| self.sidebar_session(key))
                .map(|session| {
                    if let Some(home) = self.owned_history_target(session) {
                        History::Owned(home.to_owned(), session.id.0.clone())
                    } else {
                        History::Loaded(session.clone())
                    }
                })
                .collect::<Vec<_>>();
            let worktrees = history_keys
                .iter()
                .filter_map(|key| {
                    self.archive_worktree_paths(key)
                        .map(|paths| (key.clone(), paths))
                })
                .collect::<Vec<_>>();
            self.finish_archive.pending.get_mut(&key).unwrap().started = true;

            #[cfg(test)]
            let judge = self.finish_archive.judge.clone();
            cx.spawn(async move |this, cx| {
                let finished = cx
                    .background_executor()
                    .spawn(async move {
                        if !Self::inspect_archive_changes(worktrees.clone()).is_empty() {
                            return false;
                        }
                        let mut histories = histories
                            .into_iter()
                            .map(|history| match history {
                                History::Owned(home, id) => super::session_list::load_thread(
                                    &home,
                                    &id,
                                    supervisor.as_ref(),
                                ),
                                History::Loaded(session) => Some(session),
                            })
                            .collect::<Option<Vec<_>>>()
                            .unwrap_or_default();
                        let Some(active) = histories
                            .pop()
                            .filter(|session| ThreadKey::of(session) == active_key)
                        else {
                            return false;
                        };
                        let older_items = histories.iter().flat_map(items);
                        let Some(state) =
                            finish_judge::conversation(older_items.chain(items(&active)))
                        else {
                            return false;
                        };
                        #[cfg(test)]
                        let finished = judge.is_some_and(|judge| judge(prefs.judge, &home, &state));
                        #[cfg(not(test))]
                        let finished = prefs.judge.is_finished(&home, &state);
                        finished && Self::inspect_archive_changes(worktrees).is_empty()
                    })
                    .await;
                let _ = this.update(cx, |root, cx| {
                    if root.apply_finish_archive_result(&key, marker, prefs.judge, finished) {
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }

    fn apply_finish_archive_result(
        &mut self,
        key: &ThreadKey,
        marker: Marker,
        provider: Provider,
        finished: bool,
    ) -> bool {
        if self.finish_archive.pending.get(key)
            != Some(&Pending {
                marker,
                started: true,
            })
        {
            return false;
        }
        self.finish_archive.pending.remove(key);
        let prefs = self.fill.prefs.finish_archive;
        if !finished
            || !prefs.enabled
            || prefs.judge != provider
            || !self.sidebar_session(key).is_some_and(|session| {
                self.finish_archive_eligible(key, session)
                    && !self.finish_archive_excluded(key, session)
            })
        {
            return false;
        }
        let archived = self.apply_auto_placement(std::slice::from_ref(key), true, false, true);
        self.finish_reply_archives(&archived);
        !archived.is_empty()
    }

    pub(in crate::root) fn finish_reply_archives(&mut self, archived: &[ThreadKey]) {
        if self.fill.prefs.worktree_cleanup.archive_on_thread_archive {
            for key in archived
                .iter()
                .filter(|key| threads::is_archived(self.sidebar.store.threads.get(key)))
            {
                self.deferred_worktree_archives
                    .insert(key.clone(), WorktreeArchiveWait::ReadAndClose);
            }
        }
        let Some(key) = archived
            .iter()
            .rev()
            .find(|key| self.is_archived_thread(key))
        else {
            return;
        };
        let Some(session) = self.sidebar_session(key) else {
            return;
        };
        let title = Self::one_line(self.presented_title(session), 48);
        let message = self
            .label("「{title}」をアーカイブしました")
            .replace("{title}", &title);
        self.sidebar
            .show_finish_archive_toast(message, key.clone(), self.finish_toast_hidden());
    }

    pub(in crate::root) fn finish_toast_hidden(&self) -> bool {
        !self.unread.focused
            || self.settings.open
            || self.usage_page.open
            || self.fullscreen_terminal()
            || self.displaying_web_plugin()
            || self.showing_external_thread()
    }

    pub(in crate::root) fn finish_toast_has_open(&self, key: &ThreadKey) -> bool {
        self.settings.open
            || self.usage_page.open
            || self.new_thread.open
            || self.file_preview_visible()
            || self.displayed_key().as_ref() != Some(key)
    }

    pub(in crate::root) fn open_finish_archive_toast(
        &mut self,
        key: &ThreadKey,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        self.sidebar.dismiss_toast();
        self.open_notified_thread(key.clone(), window.window_handle(), cx);
    }

    pub(in crate::root) fn unarchive_for_desktop_send(&mut self, key: &ThreadKey) {
        self.finish_archive.pending.remove(key);
        if self.is_archived_thread(key) {
            let _ = self.sidebar.unarchive(&self.list.sessions, key);
        }
    }
}

enum History {
    Owned(PathBuf, String),
    Loaded(Session),
}

fn items(session: &Session) -> impl Iterator<Item = &TurnItem> {
    session.turns.iter().flat_map(|turn| turn.items.iter())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext;
    use hisyocode_core::session::TurnStatus;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn session(id: &str, title: &str, status: TurnStatus) -> Session {
        let mut session = super::super::tests::session(id, title, status);
        session.turns[0].items = vec![
            TurnItem::UserMessage {
                text: "作業を終えてください".into(),
            },
            TurnItem::AssistantMessage {
                text: "作業が終わりました".into(),
            },
        ];
        session
    }

    fn root(home: &Path, sessions: Vec<Session>, response: bool) -> (RootView, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let mut root = RootView::with_sessions(sessions);
        root.term_base = Some(home.to_owned());
        root.refresh.frame.features.notify = false;
        root.unread = super::super::unread::Unread::new(Default::default(), 100);
        root.fill.prefs.finish_archive.enabled = true;
        root.finish_archive.judge = Some(Arc::new(move |_, _, state| {
            assert!(state.ends_with("作業が終わりました"));
            count.fetch_add(1, Ordering::SeqCst);
            response
        }));
        (root, calls)
    }

    fn observe(
        root: &mut RootView,
        key: &ThreadKey,
        at: u64,
        kind: Kind,
        initial: bool,
        cx: &mut Context<RootView>,
    ) {
        root.observe_thread_activity(
            [(
                key.clone(),
                Some(Activity { at, seq: at, kind }),
                "仕事".into(),
            )],
            initial,
            cx,
        );
        root.recheck_finish_archive(cx);
    }

    #[gpui::test]
    fn completed_reply_archives_unread_and_the_toast_opens_it(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let finished = session("finished", "仕事", TurnStatus::Completed);
        let key = ThreadKey::of(&finished);
        let other = session("other", "別の会話", TurnStatus::Completed);
        let other_key = ThreadKey::of(&other);
        let (mut root, calls) = root(home.path(), vec![finished, other], true);
        root.select_key(&other_key);
        let (view, cx) = cx.add_window_view(|_, _| root);
        cx.update(|window, _| window.activate_window());
        view.update(cx, |root, cx| {
            observe(root, &key, 101, Kind::Completed, false, cx)
        });
        cx.run_until_parked();
        view.update(cx, |root, cx| {
            assert!(root.is_archived_thread(&key));
            assert!(root.thread_unread(&key));
            assert_eq!(root.displayed_key(), Some(other_key));
            let index = root.compute_sidebar_index();
            assert_eq!(
                index.unread(&root.unread).sections[super::super::ARCHIVE_SECTION],
                1
            );
            let toast = root.sidebar.visible_toast().unwrap();
            assert_eq!(toast.message, "「仕事」をアーカイブしました");
            assert_eq!(toast.open_thread.as_ref(), Some(&key));
            observe(root, &key, 101, Kind::Completed, false, cx);
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let open = cx.debug_bounds("finish-archive-open").unwrap().center();
        cx.simulate_click(open, gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert_eq!(root.displayed_key().as_ref(), Some(&key));
            assert!(root.is_archived_thread(&key));
            assert!(root.sidebar.visible_toast().is_none());
        });
    }

    #[gpui::test]
    fn unfinished_and_superseded_decisions_do_not_archive(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        for superseded in [false, true] {
            let row = session("superseded", "仕事", TurnStatus::Completed);
            let key = ThreadKey::of(&row);
            let (root, calls) = root(home.path(), vec![row], superseded);
            let view = cx.new(|_| root);
            view.update(cx, |root, cx| {
                observe(root, &key, 101, Kind::Completed, false, cx);
                assert!(root.finish_archive.pending[&key].started);
                if superseded {
                    observe(root, &key, 102, Kind::Other, false, cx);
                }
            });
            cx.run_until_parked();
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            view.read_with(cx, |root, _| {
                assert!(!root.is_archived_thread(&key));
                assert!(root.sidebar.visible_toast().is_none());
                assert!(root.finish_archive.pending.is_empty());
            });
        }
    }

    #[gpui::test]
    fn launched_threads_archive_on_their_own(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let rows = [session("parent", "親", TurnStatus::Completed), session("child", "子", TurnStatus::Running)];
        let [parent, child] = [&rows[0], &rows[1]].map(ThreadKey::of);
        let (mut root, calls) = root(home.path(), rows.to_vec(), true);
        root.sidebar.store.set_launched_by(child.clone(), Some(parent.clone()), 1);
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| observe(root, &parent, 101, Kind::Completed, false, cx));
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        view.update(cx, |root, cx| {
            assert!(root.is_archived_thread(&parent) && !root.is_archived_thread(&child));
            let index = root.list.index_of(&child).unwrap();
            root.list.sessions[index].turns[0].status = TurnStatus::Completed;
            observe(root, &child, 102, Kind::Completed, false, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| assert!(root.is_archived_thread(&child)));
    }

    #[gpui::test]
    fn waits_for_working_child_and_queued_message(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let parent = session("parent", "親", TurnStatus::Completed);
        let key = ThreadKey::of(&parent);
        let mut child = session("child", "子", TurnStatus::Running);
        child.parent = Some(parent.id.clone());
        let child_key = ThreadKey::of(&child);
        let (root, calls) = root(home.path(), vec![parent, child], true);
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            root.queue.enqueue(key.clone(), "続き", 100).unwrap();
            observe(root, &key, 101, Kind::Completed, false, cx);
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        view.update(cx, |root, cx| {
            root.queue.threads.remove(&key);
            root.recheck_finish_archive(cx);
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        view.update(cx, |root, cx| {
            let index = root.list.index_of(&child_key).unwrap();
            root.list.sessions[index].turns[0].status = TurnStatus::Completed;
            root.recheck_finish_archive(cx);
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        view.read_with(cx, |root, _| assert!(root.is_archived_thread(&key)));
    }

    #[gpui::test]
    fn initial_old_disabled_pinned_and_coordinator_replies_are_not_judged(
        cx: &mut gpui::TestAppContext,
    ) {
        use hisyocode_core::agent_projects::{self, tasks};

        let home = tempfile::tempdir().unwrap();
        let rows = ["initial", "old", "disabled", "pinned", "coordinator"]
            .map(|id| session(id, id, TurnStatus::Completed));
        let [initial, old, disabled, pinned, coordinator] =
            rows.each_ref().map(|row| ThreadKey::of(row));
        let (mut root, calls) = root(home.path(), Vec::from(rows), true);
        let project = agent_projects::create(
            home.path(),
            "Project".into(),
            String::new(),
            String::new(),
            Vec::new(),
        )
        .unwrap();
        tasks::set_coordinator(home.path(), &project.id, coordinator.clone()).unwrap();
        root.agent_projects = super::super::projects::Projects::load(home.path())
            .unwrap()
            .into();
        root.sidebar.store.pin(pinned.clone(), root.sidebar.now_ms);
        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            observe(root, &initial, 101, Kind::Completed, true, cx);
            observe(root, &old, 99, Kind::Completed, false, cx);
            root.fill.prefs.finish_archive.enabled = false;
            observe(root, &disabled, 101, Kind::Completed, false, cx);
            root.fill.prefs.finish_archive.enabled = true;
            observe(root, &disabled, 101, Kind::Completed, false, cx);
            observe(root, &pinned, 101, Kind::Completed, false, cx);
            observe(root, &coordinator, 101, Kind::Completed, false, cx);
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    #[gpui::test]
    fn children_delegated_threads_project_tasks_and_side_sessions_leave_pending(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::LivePanel;
        use hisyocode_core::{
            agent::{FakeScript, ProviderId},
            agent_projects::{self, tasks},
        };

        let home = tempfile::tempdir().unwrap();
        let parent = session("parent", "親", TurnStatus::Completed);
        let parent_key = ThreadKey::of(&parent);
        let mut child = session("child", "子", TurnStatus::Completed);
        child.parent = Some(parent.id.clone());
        let child_key = ThreadKey::of(&child);
        let linked_child = session("linked", "親を設定した子", TurnStatus::Completed);
        let linked_key = ThreadKey::of(&linked_child);
        let side = session("side", "サイド", TurnStatus::Completed);
        let side_key = ThreadKey::of(&side);
        let (mut root, calls) = root(home.path(), vec![parent, child, linked_child, side], true);
        root.sidebar
            .store
            .set_parent(linked_key.clone(), Some(parent_key), root.sidebar.now_ms);
        root.mark_side_thread(side_key.clone(), true);

        let mut script = FakeScript::new("finish-archive");
        let provider = ProviderId("codex".into());
        script.provider_id = Some(provider.0.clone());
        root.live = LivePanel::fake(script);
        let supervisor = root.live.supervisor_handle().unwrap();
        let delegated = supervisor
            .start_remote_child(&provider, fake_start_params(home.path()))
            .unwrap();
        let delegated = session(&delegated.0, "委譲", TurnStatus::Completed);
        let delegated_key = ThreadKey::of(&delegated);
        root.list.push(delegated);
        root.live.refresh();

        let project = agent_projects::create(
            home.path(),
            "Project".into(),
            String::new(),
            String::new(),
            Vec::new(),
        )
        .unwrap();
        let task = tasks::start(
            &supervisor,
            home.path(),
            &project.id,
            tasks::StartTask::New(tasks::TaskRequest {
                title: "担当".into(),
                prompt: "仕事を進めてください".into(),
                launch: tasks::TaskLaunch {
                    provider,
                    account: None,
                    auto_account: false,
                    model: None,
                    effort: None,
                    permission: hisyocode_core::session::PermissionMode::Supervised,
                    location: super::super::Location::Native,
                    folder: home.path().to_owned(),
                    additional_folders: Vec::new(),
                    worktree: false,
                },
            }),
        )
        .unwrap();
        let task = session(&task.thread.unwrap().0, "担当", TurnStatus::Completed);
        let task_key = ThreadKey::of(&task);
        root.list.push(task);
        root.agent_projects = super::super::projects::Projects::load(home.path())
            .unwrap()
            .into();

        let view = cx.new(|_| root);
        view.update(cx, |root, cx| {
            for key in [
                &child_key,
                &linked_key,
                &side_key,
                &delegated_key,
                &task_key,
            ] {
                observe(root, key, 101, Kind::Completed, false, cx);
                assert!(!root.finish_archive.pending.contains_key(key), "{key:?}");
                assert!(!root.is_archived_thread(key));
            }
        });
        cx.run_until_parked();
        assert_eq!(calls.load(Ordering::SeqCst), 0);
    }

    fn fake_start_params(cwd: &Path) -> hisyocode_core::agent::StartParams {
        hisyocode_core::agent::StartParams {
            cwd: cwd.to_owned(),
            location: super::super::Location::Native,
            additional_folders: Vec::new(),
            project: None,
            model: None,
            effort: None,
            initial_prompt: None,
            resume_native_id: None,
            fork_from_native_id: None,
            permission_mode: hisyocode_core::session::PermissionMode::Supervised,
            side_session: false,
            account_profile: None,
            service_tier: None,
        }
    }

    #[gpui::test]
    fn finished_archive_worktree_is_removed_only_after_reading_and_leaving_without_reply(
        cx: &mut gpui::TestAppContext,
    ) {
        use super::super::LivePanel;
        use hisyocode_core::{
            agent::{FakeScript, ProviderId},
            git::worktrees,
        };

        for reply in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let repo = super::super::tests::worktree_archive_repo(home.path());
            let path = worktrees::create_worktree(&repo, "topic", &home.path().join(".hisyocode"))
                .unwrap();
            let live = LivePanel::fake(FakeScript::new("archived-reply"));
            let thread = live
                .supervisor_handle()
                .unwrap()
                .start(&ProviderId("fake".into()), fake_start_params(&path))
                .unwrap();
            let mut row = session(&thread.0, "仕事", TurnStatus::Completed);
            row.cwd = Some(path.clone());
            let key = ThreadKey::of(&row);
            let other = session("other", "別の会話", TurnStatus::Completed);
            let other_key = ThreadKey::of(&other);
            let (mut root, calls) = root(home.path(), vec![row, other], true);
            root.live = live;
            root.live.refresh();
            root.fill.prefs.worktree_cleanup.archive_on_thread_archive = true;
            root.select_key(&other_key);
            let (view, cx) = cx.add_window_view(|_, _| root);
            cx.update(|window, _| window.activate_window());
            view.update(cx, |root, cx| {
                observe(root, &key, 101, Kind::Completed, false, cx)
            });
            cx.run_until_parked();
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            cx.update(|window, cx| {
                view.update(cx, |root, cx| {
                    assert!(root.is_archived_thread(&key));
                    assert!(root.thread_unread(&key));
                    root.drive_worktree_checks();
                    assert!(path.is_dir(), "unread archived worktree was removed");
                    root.open_finish_archive_toast(&key, window, cx);
                    root.sync_unread_visibility(window);
                    assert!(!root.thread_unread(&key));
                    root.drive_worktree_checks();
                    assert!(path.is_dir(), "displayed worktree was removed");
                    if reply {
                        root.composer.set_draft("もう一つお願いします");
                        root.send_composer_inner(false).unwrap();
                        assert!(!root.is_archived_thread(&key));
                    }
                    root.select_key(&other_key);
                    root.drive_worktree_checks();
                    assert_eq!(path.is_dir(), reply);
                    assert_eq!(root.archived_worktrees.contains_key(&key.0), !reply);
                    assert!(!root.deferred_worktree_archives.contains_key(&key));
                })
            });
        }
    }
}
