#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use gpui::TestAppContext;
use hisyocode::root::{Focus, RootView};
use hisyocode_core::session::{
    AgentKind, ErrorClass, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnItem, TurnStatus,
};

fn home_env_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

#[gpui::test]
fn thread_delegate_starts_child_and_returns_its_first_result(cx: &mut TestAppContext) {
    use hisyocode_core::agent::{AgentEvent, FakeScript, ItemKind, ItemPhase, ThreadEvent, TurnOutcome};
    use hisyocode_core::event_replay::{self, ThreadMeta};
    use std::time::{Duration, Instant};

    let home = IsolatedHome::new();
    let cwd = home.dir.join("project");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut script = FakeScript::new("native");
    script.provider_id = Some("codex".into());
    script.after_start = vec![
        AgentEvent::TurnStarted { turn_id: "t1".into() },
        AgentEvent::Item { turn_id: "t1".into(), item_id: "answer".into(), phase: ItemPhase::Completed, kind: ItemKind::AgentMessage, text: "直しました".into(), exit_code: None, outcome: None },
        AgentEvent::TurnCompleted { turn_id: "t1".into(), outcome: TurnOutcome::Completed },
        AgentEvent::Status { status: hisyocode_core::agent::RunStatus::Idle },
    ];
    let (view, app) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(app, |model, _cx| {
        model.live = hisyocode::live::LivePanel::fake(script);
        model.live.cwd = cwd.display().to_string();
        let parent = model.live.start().unwrap();
        let parent_deadline = Instant::now() + Duration::from_secs(2);
        while !model.live.threads.iter().any(|thread| thread.thread_id == parent && thread.native_session_id.as_deref() == Some("native")) {
            assert!(Instant::now() < parent_deadline, "parent native id missing");
            std::thread::sleep(Duration::from_millis(10));
            model.live.refresh();
        }
        let meta = ThreadMeta { side_session: false, account_profile: None, thread_id: parent.0.clone(), agent: "codex".into(), cwd: Some(cwd.display().to_string()), location: None, title: None, native_session_id: Some("native".into()), model: None, parent: None };
        let started = ThreadEvent { thread_id: parent.clone(), seq: 1, at_ms: 1, event: AgentEvent::Started { native_session_id: "native".into(), model: "fake".into() } };
        event_replay::save_meta(&home.dir, &meta).unwrap();
        event_replay::append(&home.dir, &started).unwrap();
        model.list.sessions.push(event_replay::session_from_events(&parent.0, Some(&meta), &[started]));
        let index = model.list.sessions.iter().position(|s| s.id.0 == "native").unwrap();
        model.list.select(index);
        model.composer.draft = "codex テストを直す".into();
        model.dispatch("thread.delegate").unwrap();
        let deadline = Instant::now() + Duration::from_secs(3);
        let child = loop {
            if let Some(thread) = model.live.threads.iter().find(|thread| thread.thread_id != parent) { break thread.thread_id.clone(); }
            assert!(Instant::now() < deadline, "child thread not listed");
            std::thread::sleep(Duration::from_millis(10));
            model.live.refresh();
        };
        loop {
            let child_events = model.live.events_since(&child, 0).unwrap().events;
            let parent_events = model.live.events_since(&parent, 0).unwrap().events;
            let prompt_ok = child_events.iter().any(|event| matches!(&event.event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text == "テストを直す"));
            let result_ok = parent_events.iter().any(|event| matches!(&event.event, AgentEvent::Item { kind: ItemKind::UserMessage, text, .. } if text.contains("子スレッド（codex / ") && text.contains("直しました")));
            if prompt_ok && result_ok { break; }
            assert!(Instant::now() < deadline, "child prompt or parent result missing");
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(model.list.selected_session().unwrap().id.0, "native");
        assert!(model.fill.status.as_deref().unwrap_or_default().contains("子スレッドを始めました"));
        assert!(model.live.threads.iter().any(|thread| thread.thread_id == child));
    });
}

struct IsolatedHome {
    dir: PathBuf,
    prev_home: Option<OsString>,
    prev_title: Option<OsString>,
    prev_worktree: Option<OsString>,
    prev_pr: Option<OsString>,
    prev_suggest: Option<OsString>,
    prev_settle: Option<OsString>,
    prev_compact: Option<OsString>,
    prev_gh: Option<OsString>,
    prev_glab: Option<OsString>,
    prev_open: Option<OsString>,
    prev_resident: Option<OsString>,
    _lock: MutexGuard<'static, ()>,
}

impl IsolatedHome {
    fn new() -> Self {
        let lock = home_env_lock();
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("hisyocode-headless-{}-{n}", std::process::id()));
        assert!(
            !dir.starts_with("/tmp/emptyhome"),
            "outbox home must not be the cargo HOME sandbox"
        );
        std::fs::create_dir_all(&dir).expect("create temp home");
        let prev_home = std::env::var_os("HOME");
        let prev_title = std::env::var_os("HISYOCODE_AUTO_TITLE");
        let prev_worktree = std::env::var_os("HISYOCODE_AUTO_WORKTREE");
        let prev_pr = std::env::var_os("HISYOCODE_AUTO_PR_LINK");
        let prev_suggest = std::env::var_os("HISYOCODE_SUGGEST_PROMPTS");
        let prev_settle = std::env::var_os("HISYOCODE_AUTO_SETTLE");
        let prev_compact = std::env::var_os("HISYOCODE_AUTO_COMPACT");
        let prev_gh = std::env::var_os("HISYOCODE_GH");
        let prev_glab = std::env::var_os("HISYOCODE_GLAB");
        let prev_open = std::env::var_os("HISYOCODE_OPEN");
        let prev_resident = std::env::var_os("HISYOCODE_RESIDENT_APPLY");
        set_os_env("HOME", dir.as_os_str());
        unsafe {
            std::env::remove_var("HISYOCODE_AUTO_TITLE");
            std::env::remove_var("HISYOCODE_AUTO_WORKTREE");
            std::env::remove_var("HISYOCODE_AUTO_PR_LINK");
            std::env::remove_var("HISYOCODE_SUGGEST_PROMPTS");
            std::env::remove_var("HISYOCODE_AUTO_SETTLE");
            std::env::remove_var("HISYOCODE_AUTO_COMPACT");
        }
        set_os_env("HISYOCODE_GH", OsStr::new("/tmp/hisyocode-missing-gh"));
        set_os_env("HISYOCODE_GLAB", OsStr::new("/tmp/hisyocode-missing-glab"));
        set_os_env("HISYOCODE_OPEN", OsStr::new("/tmp/hisyocode-missing-open"));
        set_os_env("HISYOCODE_RESIDENT_APPLY", OsStr::new("0"));
        Self {
            dir,
            prev_home,
            prev_title,
            prev_worktree,
            prev_pr,
            prev_suggest,
            prev_settle,
            prev_compact,
            prev_gh,
            prev_glab,
            prev_open,
            prev_resident,
            _lock: lock,
        }
    }
}

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        restore_os_env("HOME", &self.prev_home);
        restore_os_env("HISYOCODE_AUTO_TITLE", &self.prev_title);
        restore_os_env("HISYOCODE_AUTO_WORKTREE", &self.prev_worktree);
        restore_os_env("HISYOCODE_AUTO_PR_LINK", &self.prev_pr);
        restore_os_env("HISYOCODE_SUGGEST_PROMPTS", &self.prev_suggest);
        restore_os_env("HISYOCODE_AUTO_SETTLE", &self.prev_settle);
        restore_os_env("HISYOCODE_AUTO_COMPACT", &self.prev_compact);
        restore_os_env("HISYOCODE_GH", &self.prev_gh);
        restore_os_env("HISYOCODE_GLAB", &self.prev_glab);
        restore_os_env("HISYOCODE_OPEN", &self.prev_open);
        restore_os_env("HISYOCODE_RESIDENT_APPLY", &self.prev_resident);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn set_os_env(key: &str, value: &OsStr) {
    unsafe { std::env::set_var(key, value) }
}

fn restore_os_env(key: &str, prev: &Option<OsString>) {
    unsafe {
        match prev {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
}

fn session(id: &str, title: &str, cwd: PathBuf, limited: bool) -> Session {
    let mut turn = Turn {
        index: 0,
        status: if limited {
            TurnStatus::Failed(ErrorClass::UsageLimit)
        } else {
            TurnStatus::Completed
        },
        started_at: None,
        completed_at: None,
        items: vec![TurnItem::UserMessage {
            text: "使用量の上限を確認して".into(),
        }],
        usage: None,
        user_message_sends: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    };
    if limited {
        turn.items.push(TurnItem::Error {
            class: ErrorClass::UsageLimit,
            message: "limit".into(),
        });
    }
    Session {
        id: SessionId(id.to_string()),
        agent: AgentKind::Claude,
        title: Some(title.to_string()),
        title_from_provider: false,
        cwd: Some(cwd),
        location: None,
        git: None,
        parent: None,
        model: ModelSelection {
            model: None,
            effort: None,
            service_tier: None,
            provider: None,
        },
        turns: vec![turn],
        pending_approvals: Vec::new(),
        usage: TokenUsage {
            input: 3,
            cached_input: 0,
            cache_write: 0,
            output: 1,
            reasoning: 0,
        },
        context: None,
        goal: None,
        context_updated_at: None,
        compacting_since: None,
        started_at: None,
        updated_at: None,
    }
}

#[gpui::test]
fn opens_folder_via_palette_command(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("example");
    std::fs::create_dir_all(&folder).unwrap();
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        model.dispatch("palette.open").unwrap();
        model.palette.query = folder.display().to_string();
        model.dispatch("folder.open").unwrap();
        assert!(model.is_fresh_thread());
        assert_eq!(model.active_cwd().as_deref(), Some(folder.as_path()));
    });
}

#[gpui::test]
fn opens_settings_from_keystroke_and_toggles_feature_chips(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        model.handle_key("ctrl-,").unwrap();
        assert!(model.settings.open);
        assert!(model.feature_chip_labels().iter().any(|label| label == "自動タイトル: オン"));
        model.open_folder_path(&folder).unwrap();
        model.dispatch("features.toggleAutoTitle").unwrap();
        let labels = model.feature_chip_labels();
        assert!(
            labels.iter().any(|label| label.contains("自動タイトル: オフ") && label.contains("フォルダ")),
            "{labels:?}"
        );
        let saved = std::fs::read_to_string(folder.join(".hisyocode/settings.json")).unwrap();
        assert!(saved.contains("autoTitle"));
    });
}

#[gpui::test]
fn usage_limit_banner_follows_selection(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let limited = session("lim-1", "使用量の上限を確認して", folder.clone(), true);
    let ok = session("ok-1", "通常", folder, false);
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::with_sessions(vec![limited, ok]));
    view.update(cx, |model, _cx| {
        assert_eq!(model.usage_banner(), None);
        model.list.select(0);
        assert_eq!(model.usage_banner(), Some("要対応 · 利用上限"));
        model.list.select(1);
        assert_eq!(model.usage_banner(), None);
    });
}

#[gpui::test]
fn opens_text_file_outside_folder(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let outside = home.dir.join("outside.txt");
    let html = home.dir.join("page.html");
    let pdf = home.dir.join("doc.pdf");
    std::fs::write(&outside, "hello-out").unwrap();
    std::fs::write(&html, "<h1>Hi</h1><script>alert(1)</script><p>ok</p>").unwrap();
    std::fs::write(&pdf, b"%PDF-1.4\n").unwrap();
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    let settle = |cx: &mut gpui::VisualTestContext| {
        cx.update(|window, cx| window.draw(cx).clear());
        cx.run_until_parked();
    };
    view.update(cx, |model, cx| {
        model.dispatch("palette.open").unwrap();
        model.palette.query = outside.display().to_string();
        model.dispatch("file.open").unwrap();
        cx.notify();
    });
    settle(cx);
    view.update(cx, |model, cx| {
        let file = model.file_view().expect("file view");
        assert_eq!(file.text, "hello-out");
        assert_eq!(file.kind, hisyocode_core::file_view::Kind::Text);
        model.dispatch("file.close").unwrap();
        assert!(model.file_view().is_none());
        model.palette.query = html.display().to_string();
        model.dispatch("file.open").unwrap();
        cx.notify();
    });
    settle(cx);
    view.update(cx, |model, cx| {
        let file = model.file_view().expect("html view");
        assert_eq!(file.kind, hisyocode_core::file_view::Kind::Html);
        assert_eq!(file.text, "Hi\nok");
        assert!(!file.text.contains("alert"));
        model.dispatch("file.close").unwrap();
        model.palette.query = pdf.display().to_string();
        model.dispatch("file.open").unwrap();
        cx.notify();
    });
    settle(cx);
    view.read_with(cx, |model, _| {
        assert_eq!(model.last_error, None);
        assert_eq!(model.file_view().unwrap().kind, hisyocode_core::file_view::Kind::Pdf);
    });
}

#[gpui::test]
fn model_price_and_hide_change_prefs(cx: &mut TestAppContext) {
    let _home = IsolatedHome::new();
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        model.palette.query = "demo 1.5 6".into();
        model.dispatch("models.setPrice").unwrap();
        model.palette.query = "demo".into();
        model.dispatch("models.hide").unwrap();
        let prefs = hisyocode_core::model_prefs::load();
        assert_eq!(prefs.prices["demo"].input, "1.5");
        assert!(prefs.is_hidden("demo"));
        assert!(prefs.visible(["demo", "kept"]) == vec!["kept"]);
    });
}

#[gpui::test]
fn repo_init_and_project_repos(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let project = home.dir.join("proj");
    let extra = home.dir.join("other");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::create_dir_all(&extra).unwrap();
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        model.palette.query = project.display().to_string();
        model.dispatch("repo.init").unwrap();
        assert!(project.join(".git").exists());
        assert!(model.is_fresh_thread());
        model.palette.query = extra.display().to_string();
        model.dispatch("project.addRepo").unwrap();
        model.palette.query = "*/other".into();
        model.dispatch("project.addExclude").unwrap();
        let lines = model.project_repo_lines();
        assert!(lines.iter().any(|line| line.contains("other") && line.contains("除外")), "{lines:?}");
    });
}

#[gpui::test]
fn diff_comment_range_and_insert_batch(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let project = home.dir.join("project");
    std::fs::create_dir_all(&project).unwrap();
    let (view, cx) = cx.add_window_view(|_, _| RootView::new());
    view.update(cx, |root, _| {
        root.open_folder_path(&project).unwrap();
        root.palette.query = "src/a.rs:10-14 修正".into();
        root.dispatch("diff.comment").unwrap();
        root.palette.query = "src/b.rs:7 確認".into();
        root.dispatch("diff.comment").unwrap();
        assert_eq!(root.diff_comment_lines(), ["c1 src/a.rs:10-14 修正", "c2 src/b.rs:7 確認"]);
        root.composer.set_draft("書きかけ");
        root.dispatch("diff.insertComments").unwrap();
        assert!(root.composer.draft.starts_with("書きかけ\n\n次のコメント"));
        assert!(root.composer.draft.contains("### src/a.rs:10-14\n修正"));
        assert!(root.composer.draft.contains("### src/b.rs:7\n確認"));
        assert_eq!(root.fill.status.as_deref(), Some("コメントを入力欄へまとめました"));
        assert_eq!(root.diff_comment_lines().len(), 2);
    });
}

#[gpui::test]
fn diff_comment_and_project_action_run(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let project = home.dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        model.open_folder_path(&project).unwrap();
        model.palette.query = "src/lib.rs:12 ここを確認".into();
        model.dispatch("diff.comment").unwrap();
        let comments = model.diff_comment_lines();
        assert!(comments.iter().any(|line| line.contains("src/lib.rs:12") && line.contains("ここを確認")), "{comments:?}");
        model.palette.query = "hello echo ok-action".into();
        model.dispatch("action.add").unwrap();
        model.palette.query = "hello".into();
        model.dispatch("action.run").unwrap();
        let out = model.last_action.as_ref().expect("action output");
        assert_eq!(out.status, 0);
        assert!(out.stdout.contains("ok-action"), "{}", out.stdout);
    });
}

#[gpui::test]
fn pr_create_refuses_empty_title(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let project = home.dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        model.open_folder_path(&project).unwrap();
        model.palette.query.clear();
        let err = model.dispatch("pr.create").unwrap_err();
        assert_eq!(err, "タイトルを入力してください");
        assert_eq!(model.last_error.as_deref(), Some("タイトルを入力してください"));
    });
}

#[gpui::test]
fn suggests_next_prompt_from_last_assistant_question(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let mut sess = session("ask-1", "質問", folder.clone(), false);
    sess.turns[0].items.push(TurnItem::AssistantMessage {
        text: "作業はここまでです。\n次はテストを書きますか？".into(),
    });
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::with_sessions(vec![sess]));
    view.update(cx, |model, _cx| {
        model.list.select(0);
        model.refresh_suggestions();
        assert!(model.suggestions.is_empty());
        model.dispatch("features.toggleSuggest").unwrap();
        model.refresh_suggestions();
        assert_eq!(model.suggestions, vec!["次はテストを書きますか？".to_string()]);
        model.dispatch("prompt.use").unwrap();
        assert!(model.composer.draft.contains("次はテストを書きますか？"));
    });
}

#[gpui::test]
fn mention_and_add_to_chat_insert_thread_refs(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let a = session("a-1", "A", folder.clone(), false);
    let b = session("b-1", "B", folder, false);
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::with_sessions(vec![a, b]));
    view.update(cx, |model, _cx| {
        model.list.select(0);
        model.dispatch("thread.mention").unwrap();
        assert!(model.composer.draft.contains("@claude/a-1"), "{}", model.composer.draft);
        model.composer.draft.clear();
        model.dispatch("thread.addToChat").unwrap();
        assert!(model.composer.draft.contains("@claude/b-1"), "{}", model.composer.draft);
    });
}

#[gpui::test]
fn never_settle_and_pin_reorder(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let a = session("p-1", "P1", folder.clone(), false);
    let b = session("p-2", "P2", folder, false);
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::with_sessions(vec![a, b]));
    view.update(cx, |model, _cx| {
        model.list.select(0);
        model.dispatch("thread.neverSettle").unwrap();
        let key = model.selected_key().unwrap();
        assert_eq!(
            model.sidebar.store.threads[&key].auto_settle,
            hisyocode_core::threads::AutoSettle::Never
        );
        model.dispatch("thread.pin").unwrap();
        model.list.select(1);
        model.dispatch("thread.pin").unwrap();
        let before = model.sidebar.sections(&model.list.sessions).pinned;
        assert_eq!(before.len(), 2);
        model.dispatch("thread.pinUp").unwrap();
        let after = model.sidebar.sections(&model.list.sessions).pinned;
        assert_eq!(after[0], before[1]);
        model.palette.query = "2".into();
        model.dispatch("thread.snoozeFor").unwrap();
    });
}

#[gpui::test]
fn settle_runs_project_hook(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let project = hisyocode_core::terminal::ProjectDirectory::new(
        &folder,
        hisyocode_core::agent::location::Location::Native,
    )
    .unwrap();
    hisyocode_core::project_actions::set_permission(&home.dir, &project, true).unwrap();
    let sess = session("term-1", "T", folder.clone(), false);
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::with_sessions(vec![sess]));
    view.update(cx, |model, _cx| {
        model.open_folder_path(&folder).unwrap();
        model.palette.query = "hook echo settled-ok".into();
        model.dispatch("action.add").unwrap();
        model.palette.query = "hook settle".into();
        model.dispatch("action.setWhen").unwrap();
        model.list.select(0);
        model.dispatch("thread.settle").unwrap();
        let out = model.last_action.as_ref().expect("settle hook");
        assert!(out.stdout.contains("settled-ok"), "{}", out.stdout);
    });
}

#[gpui::test]
fn schedule_issues_and_probe(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        model.live = hisyocode::live::LivePanel::fake(hisyocode_core::agent::FakeScript::new("schedule_issues_and_probe"));
        model.open_folder_path(&folder).unwrap();
        model.palette.query.clear();
        let err = model.dispatch("issue.create").unwrap_err();
        assert_eq!(err, "タイトルを入力してください");
        model.dispatch("providers.probe").unwrap();
        let probes = model.last_probes.as_deref().unwrap();
        assert!(probes.contains("手動導入"), "{probes}");
        model.palette.query = "tick echo scheduled-ok".into();
        model.dispatch("action.add").unwrap();
        model.palette.query = "tick 10".into();
        model.dispatch("schedule.add").unwrap();
        let jobs = hisyocode_core::schedule::load(&home.dir, &folder);
        hisyocode_core::schedule::set_next(&home.dir, &folder, &jobs.jobs[0].id, 0).unwrap();
        model.poll_schedule();
        assert!(model.last_action.is_none());
        model.handle_key("enter").unwrap();
        model.poll_schedule();
        let out = model.last_action.as_ref().expect("schedule");
        assert!(out.stdout.contains("scheduled-ok"), "{}", out.stdout);
        model.palette.query = "仕事".into();
        model.dispatch("project.setName").unwrap();
        model.dispatch("project.pin").unwrap();
        let label = model.project_label();
        assert!(label.contains("仕事") && label.contains("ピン"), "{label}");
        model.dispatch("sidebar.toggle").unwrap();
        assert!(model.sidebar.collapsed);
        model.dispatch("storage.prune").unwrap();
        assert_eq!(model.last_prune, Some(0));
        model.palette.query = "ctrl-k settings.open".into();
        model.dispatch("keys.bind").unwrap();
        model.settings.open = false;
        model.handle_key("ctrl-k").unwrap();
        assert!(model.settings.open);
    });
}

#[gpui::test]
fn service_install_and_remove_without_applying(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    assert_eq!(std::env::var("HISYOCODE_RESIDENT_APPLY").ok().as_deref(), Some("0"));
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        assert_eq!(model.service_label(), "常駐: 未登録");
        match model.dispatch("service.install") {
            Ok(()) => {
                let label = model.service_label();
                assert!(label.contains("停止中") || label.contains("有効"), "{label}");
                assert!(!label.starts_with("常駐: 未登録"));
                let status = hisyocode_core::resident::status(&home.dir);
                assert!(status.registered);
                assert!(!status.applied);
                let path = status.path.expect("unit path");
                let text = std::fs::read_to_string(&path).unwrap();
                assert!(text.contains("hisyocode-server"), "{text}");
                assert!(text.contains("--bind"));
                assert!(text.contains("127.0.0.1:17475"));
                model.dispatch("service.remove").unwrap();
                assert_eq!(model.service_label(), "未登録");
                assert!(!path.exists());
                assert!(!hisyocode_core::resident::status(&home.dir).registered);
            }
            Err(err) if err == "この環境ではサーバーを常駐できません"
                && hisyocode_core::resident::detect().is_none() => {
                assert_eq!(model.service_label(), "常駐: 未登録");
            }
            Err(err) if err == "hisyocode-server が見つかりません" => {
                // 実行ファイルが無い環境では登録できないことだけ確認する。
                assert_eq!(model.service_label(), "常駐: 未登録");
            }
            Err(err) => panic!("unexpected: {err}"),
        }
    });
}


#[gpui::test]
fn restores_owned_history_tools_rollback_compact_and_pr_confirm(cx: &mut TestAppContext) {
    use hisyocode_core::agent::{
        AgentEvent, ApprovalKind, ApprovalRequest, DeltaStream, ItemKind, ItemPhase, ThreadEvent,
        ThreadId, TurnOutcome,
    };
    use hisyocode_core::event_replay::{self, ThreadMeta};
    use hisyocode_core::tool_view;

    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    event_replay::save_meta(
        &home.dir,
        &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "owned-1".into(),
            agent: "codex".into(),
            cwd: Some(folder.display().to_string()),
            location: None,
            title: Some("作業".into()),
            native_session_id: Some("owned-1".into()),
            model: Some("demo".into()),
            parent: None,
        },
    )
    .unwrap();
    let ev = |seq, event| ThreadEvent {
        thread_id: ThreadId("owned-1".into()),
        seq,
        at_ms: 1000 + seq,
        event,
    };
    event_replay::append(
        &home.dir,
        &ev(
            1,
            AgentEvent::Started {
                native_session_id: "owned-1".into(),
                model: "demo".into(),
            },
        ),
    )
    .unwrap();
    event_replay::append(&home.dir, &ev(2, AgentEvent::TurnStarted { turn_id: "t1".into() })).unwrap();
    event_replay::append(
        &home.dir,
        &ev(
            3,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "u1".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::UserMessage,
                text: "直して".into(),
                    exit_code: None,
                    outcome: None,
                },
        ),
    )
    .unwrap();
    event_replay::append(
        &home.dir,
        &ev(
            4,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "c1".into(),
                phase: ItemPhase::Started,
                kind: ItemKind::Command,
                text: "ls".into(),
                    exit_code: None,
                    outcome: None,
                },
        ),
    )
    .unwrap();
    event_replay::append(
        &home.dir,
        &ev(
            5,
            AgentEvent::Delta {
                turn_id: "t1".into(),
                item_id: "c1".into(),
                stream: DeltaStream::CommandOutput,
                text: "a.rs\n".into(),
            },
        ),
    )
    .unwrap();
    event_replay::append(
        &home.dir,
        &ev(
            6,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "c1".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::Command,
                text: "ls".into(),
                    exit_code: Some(0),
                    outcome: None,
                },
        ),
    )
    .unwrap();
    event_replay::append(
        &home.dir,
        &ev(
            7,
            AgentEvent::Approval {
                request: ApprovalRequest {
                    id: "ap-1".into(),
                    turn_id: "t1".into(),
                    item_id: None,
                    kind: ApprovalKind::Command {
                        command: "ls".into(),
                        cwd: folder.display().to_string(),
                    },
                    detail: Some("ls".into()), reason: None, diff: None,
                },
            },
        ),
    )
    .unwrap();
    event_replay::append(
        &home.dir,
        &ev(8, AgentEvent::ApprovalResolved { approval_id: "ap-1".into(),
                    decision: None,
                }),
    )
    .unwrap();
    event_replay::append(
        &home.dir,
        &ev(
            9,
            AgentEvent::Item {
                turn_id: "t1".into(),
                item_id: "a1".into(),
                phase: ItemPhase::Completed,
                kind: ItemKind::AgentMessage,
                text: "終わった".into(),
                    exit_code: None,
                    outcome: None,
                },
        ),
    )
    .unwrap();
    event_replay::append(
        &home.dir,
        &ev(
            10,
            AgentEvent::TurnCompleted {
                turn_id: "t1".into(),
                outcome: TurnOutcome::Completed,
            },
        ),
    )
    .unwrap();

    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        model.list = hisyocode::session_list::load_list();
        assert_eq!(model.list.sessions.len(), 1, "owned history should appear without provider logs");
        model.list.select(0);
        let session = model.list.selected_session().expect("selected");
        assert_eq!(session.title.as_deref(), Some("作業"));
        assert_eq!(session.agent, AgentKind::Codex);
        assert!(session.turns.iter().any(|turn| {
            turn.items.iter().any(|item| matches!(item, TurnItem::UserMessage { text } if text == "直して"))
        }));
        assert!(session.turns.iter().any(|turn| {
            turn.items.iter().any(|item| matches!(item, TurnItem::OtherTool { name } if name.contains("承認")))
        }));
        let command = session.turns[0]
            .items
            .iter()
            .find_map(|item| match item {
                TurnItem::Command { command, exit_code, output, end, .. } => Some((command.clone(), *exit_code, output.clone(), *end)),
                _ => None,
            })
            .expect("command");
        assert_eq!(command.0, "ls");
        assert_eq!(command.1, Some(0));
        assert_eq!(command.2.as_deref(), Some("a.rs\n"));
        let collapsed = tool_view::command_view(&command.0, command.1, &command.2, command.3, false);
        assert!(!collapsed.live);
        assert!(!collapsed.body.contains("a.rs"));
        let expanded = tool_view::command_view(&command.0, command.1, &command.2, command.3, true);
        assert!(expanded.body.contains("a.rs"));
        let live = tool_view::command_view("ls", None, &Some("a.rs\n".into()), hisyocode_core::session::CommandEnd::Unspecified, false);
        assert!(live.live);
        assert!(live.body.contains("a.rs"));
        model.toggle_tool(0, 1);
        assert!(model.expanded_tools.contains(&(0, 1)));

        model.live = hisyocode::live::LivePanel::fake(hisyocode_core::agent::FakeScript::new("restores_owned_history_tools_rollback_compact_and_pr_confirm"));
        let err = model.dispatch("thread.rollback").unwrap_err();
        assert!(
            err.contains("会話 ID がありません"),
            "{err}"
        );

        assert!(!model.resolved_features().auto_compact);
        assert_eq!(model.resolved_features().auto_compact_threshold, 80);
        model.dispatch("features.toggleAutoCompact").unwrap();
        assert!(model.resolved_features().auto_compact);
        model.dispatch("palette.open").unwrap();
        model.palette.query = "70".into();
        model.dispatch("features.setCompactThreshold").unwrap();
        assert_eq!(model.resolved_features().auto_compact_threshold, 70);

        model.open_folder_path(&folder).unwrap();
        assert_eq!(model.dispatch("pr.merge").unwrap_err(), "gh がありません");
        assert!(model.pending_confirm.is_none());
        model.composer.draft = "lgtm".into();
        assert_eq!(model.dispatch("pr.review").unwrap_err(), "gh がありません");
    });
}

#[gpui::test]
fn refuses_rollback_without_official_method_and_compacts_manually(
    cx: &mut TestAppContext,
) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let mut claude = session("claude-1", "作業", folder.clone(), false);
    claude.agent = AgentKind::Claude;
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::with_sessions(vec![claude]));
    view.update(cx, |model, _cx| {
        model.list.select(0);
        let err = model.dispatch("thread.rollback").unwrap_err();
        assert!(err.contains("対応していません") || err.contains("手順がありません"), "{err}");

        model.live = hisyocode::live::LivePanel::fake(hisyocode_core::agent::FakeScript::new("native-1"));
        model.live.cwd = folder.display().to_string();
        model.open_folder_path(&folder).unwrap();
        model.composer.set_draft("最初の質問");
        model.dispatch("composer.send").unwrap();
        let thread_id = model.live.threads[0].thread_id.0.clone();
        let mut owned = session(&thread_id, "整理", folder.clone(), false);
        owned.agent = AgentKind::Codex;
        model.list.sessions.push(owned);
        let idx = model.list.sessions.len() - 1;
        model.list.selected = Some(idx);
        model.dispatch("thread.compact").unwrap();
        assert_eq!(model.last_compact.as_deref(), Some("圧縮しました"));
    });
    let _ = home;
}



fn wait_for_login_outcome(model: &mut RootView, cx: &mut gpui::Context<RootView>) -> Result<String, String> {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        model.apply_terminal_updates(cx);
        if let Some(error) = &model.last_error {
            return Err(error.clone());
        }
        if let Some(status) = &model.fill.status {
            return Ok(status.clone());
        }
        assert!(std::time::Instant::now() < deadline, "terminal startup timed out");
        std::thread::sleep(std::time::Duration::from_millis(2));
    }
}

#[gpui::test]
fn retitle_stack_login_and_instructions(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let sess = session("s1", "作業", folder.clone(), false);
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::with_sessions(vec![sess]));
    view.update(cx, |model, cx| {
        assert_eq!(model.dispatch("thread.retitle").unwrap_err(), "未選択");
        model.list.select(0);
        model.dispatch("thread.retitle").unwrap();
        model.palette.query = "日本語で短く".into();
        model.dispatch("titles.setInstructions").unwrap();
        assert_eq!(
            hisyocode_core::titles::load_instructions(&home.dir).trim(),
            "日本語で短く"
        );

        model.palette.query = "新しい題".into();
        model.dispatch("thread.rename").unwrap();
        assert_eq!(model.list.sessions[0].title.as_deref(), Some("新しい題"));
        assert_eq!(model.dispatch("thread.retitle").unwrap_err(), "手動で付けたタイトルがあります");

        model.open_folder_path(&folder).unwrap();
        assert_eq!(model.dispatch("pr.stack").unwrap_err(), "gh がありません");
        model.palette.query = "github".into();
        model.dispatch("git.login").unwrap();
        assert_eq!(wait_for_login_outcome(model, cx).unwrap_err(), "gh がありません");
        assert_ne!(model.focus, Focus::Terminal);
        model.palette.query = "bitbucket".into();
        model.dispatch("git.login").unwrap();
        let err = wait_for_login_outcome(model, cx).unwrap_err();
        assert!(err.contains("公式のログイン手順がありません"), "{err}");
        assert_ne!(model.focus, Focus::Terminal);
    });
}


#[gpui::test]
fn fill_commands_on_the_box(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    std::env::set_var("HISYOCODE_CLAUDE", "/tmp/hisyocode-missing-claude");
    std::env::set_var("HISYOCODE_CODEX", "/tmp/hisyocode-missing-codex");
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    let mut sess = session("s1", "作業", folder.clone(), false);
    sess.model.model = Some("opus".into());
    sess.usage.input = 12;
    sess.usage.output = 3;
    sess.turns[0].items.push(hisyocode_core::session::TurnItem::Plan {
        steps: vec![hisyocode_core::session::PlanStep {
            text: "調査".into(),
            status: hisyocode_core::session::PlanStepStatus::Completed,
        }],
    });
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::with_sessions(vec![sess]));
    view.update(cx, |model, cx| {
        model.sidebar.now_ms = 1_000;
        model.list.select(0);
        model.fill.sidebar.width = 260;

        model.dispatch("thread.copyRef").unwrap();
        assert_eq!(model.last_copied.as_deref(), Some("claude/s1"));
        assert_eq!(model.fill.clipboard.as_deref(), Some("@claude/s1"));

        model.dispatch("features.toggleWorking").unwrap();
        assert!(!model.fill.prefs.show_working);
        assert!(model.fill_panel_items().iter().any(|(id, text)| *id == "plan-card" && text.contains("完了")));
        model.dispatch("review.guide").unwrap();
        assert!(model.fill.review_guide.as_deref().unwrap().contains("差分にコメント"));
        model.dispatch("usage.byModel").unwrap();
        assert!(model.fill.usage.as_deref().unwrap().contains("opus"));
        model.palette.query = "model=opus tier=flex".into();
        model.dispatch("defaults.set").unwrap();
        assert!(model.fill.status.as_deref().unwrap().contains("opus"));

        model.open_folder_path(&folder).unwrap();
        model.palette.query = "docs".into();
        model.dispatch("preset.save").unwrap();
        model.dispatch("preset.list").unwrap();
        assert!(model.fill.status.as_deref().unwrap().contains("docs"));
        model.palette.query = "docs".into();
        model.dispatch("preset.apply").unwrap();
        model.palette.query = folder.display().to_string();
        model.dispatch("thread.pickFolder").unwrap();
        model.palette.query = "opus,sonnet".into();
        model.dispatch("thread.pickFanout").unwrap();
        assert_eq!(model.fanout_models, "opus,sonnet");

        model.palette.query = "readme.md".into();
        model.dispatch("file.markSeen").unwrap();
        model.dispatch("git.compare").unwrap();
        assert!(model.fill.status.as_deref().unwrap().contains("既読"));

        model.palette.query = "id=work provider=codex label=work".into();
        model.dispatch("instance.upsert").unwrap();
        model.dispatch("instance.list").unwrap();
        assert!(model.fill.status.as_deref().unwrap().contains("work"));

        model.palette.query = "region tokyo".into();
        model.dispatch("env.set").unwrap();
        assert!(model.fill.env_settings.as_deref().unwrap().contains("region: tokyo"));

        model.dispatch("job.list").unwrap();
        model.palette.query = "調査 本文".into();
        model.dispatch("job.add").unwrap();
        assert!(model.fill.status.as_deref().unwrap().contains("ジョブを作りました"));

        model.dispatch("sidebar.widen").unwrap();
        assert!(model.fill.sidebar.width > 260);
        assert_eq!(
            model.dispatch("voice.toggle").unwrap_err(),
            "文字起こしのモデルを取得していません"
        );
        model.palette.query = "claude".into();
        model.dispatch("provider.login").unwrap();
        assert_eq!(wait_for_login_outcome(model, cx).unwrap_err(), "claude がありません");
        model.palette.query = "codex".into();
        model.dispatch("provider.login").unwrap();
        assert_eq!(wait_for_login_outcome(model, cx).unwrap_err(), "codex がありません");

        assert_eq!(model.dispatch("composer.toggleSteer").unwrap_err(), "このプロバイダーは割り込み送信に未対応");
        assert_eq!(model.dispatch("thread.snoozeUntilReset").unwrap_err(), "リセット時刻がありません");
        model.dispatch("thread.newClose").unwrap();
        // 選択中の Claude では 4 種を循環する。
        for expected in [
            hisyocode_core::session::PermissionMode::AutoEdits,
            hisyocode_core::session::PermissionMode::Auto,
            hisyocode_core::session::PermissionMode::FullAccess,
            hisyocode_core::session::PermissionMode::Supervised,
        ] {
            model.dispatch("composer.cyclePermission").unwrap();
            assert_eq!(model.current_permission(), expected);
        }

        model.dispatch("thread.pin").unwrap();
        model.dispatch("thread.pinDrag").unwrap();
        model.dispatch("thread.pinDrop").unwrap();
        model.dispatch("focus.cycle").unwrap();
        assert_eq!(model.focus, hisyocode::root::Focus::List);
        model.dispatch("detail.cards").unwrap();
        assert!(model.fill.detail_cards.is_none());
        model.dispatch("mcp.sharing").unwrap();
        assert!(model.settings.open);
    });
    let _ = home;
}

fn repo_with_change(home: &IsolatedHome) -> PathBuf {
    let repo = home.dir.join("repo");
    assert!(std::process::Command::new("git")
        .args(["init", "--quiet"])
        .arg(&repo)
        .status()
        .unwrap()
        .success());
    std::fs::write(repo.join("README.md"), "変更").unwrap();
    repo
}

fn codex_session(id: &str, folder: &str, limited: bool) -> Session {
    let mut row = session(id, id, PathBuf::from(folder), limited);
    row.agent = AgentKind::Codex;
    row
}

fn session_with_plan() -> Session {
    use hisyocode_core::session::{PlanStep, PlanStepStatus};

    let mut row = codex_session("demo-codex-1", "/tmp/demo/notes", false);
    row.model.model = Some("model-a".into());
    row.turns[0].items.extend([
        TurnItem::Plan {
            steps: [
                ("誤字を探す", PlanStepStatus::Completed),
                ("README を直す", PlanStepStatus::InProgress),
                ("差分を見直す", PlanStepStatus::Pending),
            ]
            .into_iter()
            .map(|(text, status)| PlanStep { text: text.into(), status })
            .collect(),
        },
        TurnItem::FileChange {
            path: "/tmp/demo/notes/README.md".into(),
            additions: Some(2),
            deletions: Some(2),
        },
    ]);
    row
}

#[gpui::test]
fn real_machine_review_fixes(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    for dir in ["/tmp/demo/app", "/tmp/demo/notes"] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let now = 10_000_000;
    let (view, cx) = cx.add_window_view(|_window, _cx| {
        let mut running = codex_session("demo-codex-4", "/tmp/demo/notes", false);
        running.turns[0].status = TurnStatus::Running;
        RootView::with_sessions(vec![
            session_with_plan(),
            codex_session("demo-codex-2", "/tmp/demo/app", true),
            session("demo-claude-1", "テストを足す", "/tmp/demo/app".into(), false),
            running,
        ])
    });
    view.update(cx, |model, _cx| {
        model.sidebar.now_ms = now;
        use hisyocode_core::agent::{ProviderId, RateLimitSnapshot, RateWindow, UsageState};
        model.live.usage = vec![(
            ProviderId("codex".into()),
            None,
            UsageState::Known {
                snapshot: RateLimitSnapshot {
                    windows: vec![RateWindow {
                        label: "5h".into(),
                        used_percent: 100.0,
                        window_minutes: Some(300),
                        resets_at_ms: Some(now + 45 * 60_000),
                    }],
                    plan: None,
                },
                at_ms: now,
            },
        )];
        let pick = |model: &RootView, id: &str| {
            model
                .list
                .sessions
                .iter()
                .position(|s| s.id.0 == id)
                .unwrap()
        };

        // リセット時刻は「あと何分」で出す（生のミリ秒は出さない）。
        model.list.select(pick(model, "demo-codex-2"));
        model.dispatch("thread.snoozeUntilReset").unwrap();
        let status = model.fill.status.clone().unwrap();
        assert!(status.contains("あと 45 分"), "{status}");
        assert!(!status.contains(&(now + 45 * 60_000).to_string()));
        model.dispatch("thread.wake").unwrap();
        let err = model.dispatch("thread.resumeAtReset").unwrap_err();
        assert!(err.contains("あと 45 分"), "{err}");

        // 他のコマンドを走らせたら、前の結果表示は消える。
        model.dispatch("features.toggleWorking").unwrap();
        assert!(model.fill.status.is_some());
        model.dispatch("thread.pin").unwrap();
        assert!(model.fill.status.is_none());

        // 見出しを消しても実行中の行は残る。
        assert!(!model.fill.prefs.show_working);
        let running = model.sidebar_sections().into_iter()
            .find(|(_, label, _)| label == "実行中").unwrap().2;
        assert!(running.iter().any(|key| key.0.ends_with("demo-codex-4")));

        // チップは空白で区切って足す。
        model.composer.set_draft("");
        model.list.select(pick(model, "demo-claude-1"));
        model.dispatch("thread.mention").unwrap();
        model.dispatch("thread.addToChat").unwrap();
        assert!(model.composer.draft.contains(" @"), "{}", model.composer.draft);

        model.list.select(pick(model, "demo-codex-1"));
        assert!(model.fill_panel_items().iter().any(|(id, _)| *id == "plan-card"));

        // ターンの差分は、記録した変更ファイルと追加・削除の数を出す。
        model.dispatch("diff.turn").unwrap();
        let diff = model.fill.status.clone().unwrap();
        assert!(diff.contains("README.md +2 -2"), "{diff}");
        model.dispatch("composer.cyclePermission").unwrap();
        assert_eq!(model.fill.status.as_deref(), Some("承認方法: 編集は自動"));

        // 観察中のスレッドのやり直しは理由を出す。
        let err = model.dispatch("thread.restart").unwrap_err();
        assert_eq!(err, "このスレッドはアプリから操作できません");

        // プリセットは選択中のフォルダとモデルを拾う。
        model.palette.query = "docs".into();
        model.dispatch("preset.save").unwrap();
        let presets = hisyocode_core::presets::list(&home.dir);
        assert_eq!(presets[0].cwd, "/tmp/demo/notes");
        assert_eq!(presets[0].model, "model-a");

        // フォルダ表示は名前とピンを反映し、アーカイブは隠す。
        model.list_mode = hisyocode::root::ListMode::Project;
        model.list.select(pick(model, "demo-claude-1"));
        model.palette.query = "仕事".into();
        model.dispatch("project.setName").unwrap();
        model.dispatch("project.pin").unwrap();
        let sections = model.sidebar_sections();
        assert_eq!(sections[0].1, "仕事（ピン）");
        model.list.select(pick(model, "demo-codex-1"));
        model.dispatch("project.archive").unwrap();
        let labels: Vec<String> = model.sidebar_sections().into_iter().map(|s| s.1).collect();
        assert!(!labels.iter().any(|l| l == "notes"), "{labels:?}");
    });
}

#[gpui::test]
fn round_two_results_are_visible_and_do_not_linger(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let repo = repo_with_change(&home);
    let now = 10_000_000;
    let (view, cx) = cx.add_window_view(|_window, _cx| {
        RootView::with_sessions(vec![codex_session("demo-codex-3", repo.to_str().unwrap(), false)])
    });
    view.update(cx, |model, _cx| {
        model.sidebar.now_ms = now;
        let at = model
            .list
            .sessions
            .iter()
            .position(|s| s.id.0 == "demo-codex-3")
            .unwrap();
        model.list.select(at);

        // フォルダのアクションの結果は画面の状態行に出る。
        model.palette.query = "hello echo ok-action".into();
        model.dispatch("action.add").unwrap();
        model.palette.query = "hello".into();
        model.dispatch("action.run").unwrap();
        let status = model.fill.status.clone().unwrap_or_default();
        assert!(status.contains("成功") && status.contains("ok-action"), "{status}");

        // 前のエラーは次の操作で消える。
        model.last_error = Some("前のエラー".into());
        model.live.last_error = Some("未選択".into());
        model.dispatch("thread.pin").unwrap();
        assert!(model.last_error.is_none());
        assert!(model.live.last_error.is_none());

        // 詳細カードは Esc（重なりを閉じる）で消える。
        model.dispatch("detail.cards").unwrap();
        assert!(model.fill.cards_for.is_some());
        let _ = model.handle_key("escape");
        assert!(model.fill.cards_for.is_none());

    });
}

#[gpui::test]
fn gaps_announcements_are_state_driven_and_hidden_from_the_panel(cx: &mut TestAppContext) {
    let _home = IsolatedHome::new();
    std::fs::create_dir_all("/tmp/demo/app").unwrap();
    let now = 10_000_000;
    let (view, cx) = cx.add_window_view(|_window, _cx| {
        use hisyocode_core::session::{ApprovalKind, ApprovalRequest};
        let mut waiting = session("waiting", "要対応", "/tmp/demo/app".into(), false);
        waiting.turns[0].status = TurnStatus::WaitingApproval;
        waiting.pending_approvals.push(ApprovalRequest {
            kind: ApprovalKind::Command,
            detail: "true".into(),
            requested_at: Some(now),
            call_id: "command".into(),
        });
        RootView::with_sessions(vec![
            codex_session("demo-codex-3", "/tmp/demo/app", false),
            codex_session("limited", "/tmp/demo/app", true),
            waiting,
        ])
    });
    view.update(cx, |model, _cx| {
        model.sidebar.now_ms = now;
        let id = |model: &RootView, key: &str| {
            model.list.sessions.iter().position(|s| s.id.0 == key).unwrap()
        };
        let at = id(model, "demo-codex-3");
        model.list.select(at);
        model.dispatch("thread.pin").unwrap();
        model.list.select(at);
        model.fill.announced_sel = None;
        model.sync_announce();
        assert!(model.fill.announcement.as_deref().unwrap().starts_with("選択: "));
        assert!(model.fill_panel_items().iter().all(|(id, _)| *id != "sr-announce"));

        // 結果の行（note）は案内を作らない。案内は状態が変わったときだけ。
        model.dispatch("detail.cards").unwrap();
        assert!(model.fill.announcement.is_none());
        assert!(model.fill_panel_items().iter().all(|(id, _)| *id != "sr-announce"));

        // 上限に達したスレッドを選ぶと、上限も案内する。
        let limited = model
            .list
            .sessions
            .iter()
            .position(|s| hisyocode::root::usage_limited(s))
            .expect("上限のスレッドがある");
        model.list.select(limited);
        model.sync_announce();
        let text = model.fill.announcement.clone().unwrap();
        assert!(text.contains("要対応 · 利用上限"), "{text}");

        // 承認待ちが増えたら案内する。
        let waiting = model.list.sessions.iter().position(|s| !s.pending_approvals.is_empty());
        if let Some(waiting) = waiting {
            model.list.select(waiting);
            model.sync_announce();
            let text = model.fill.announcement.clone().unwrap();
            assert!(text.contains("要対応 · 承認 1"), "{text}");
        }

        // 失敗した操作はエラーとして案内する。
        model.list.select(at);
        let _ = model.dispatch("thread.rollback");
        if let Some(err) = model.last_error.clone() {
            let text = model.fill.announcement.clone().unwrap_or_default();
            assert_eq!(text, format!("エラー: {err}"));
        }
    });
}

#[gpui::test]
fn gaps_plan_card_comes_before_detail_cards(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let mut session = session_with_plan();
    session.cwd = Some(repo_with_change(&home));
    let now = 10_000_000;
    let (view, cx) = cx.add_window_view(|_window, _cx| {
        RootView::with_sessions(vec![session])
    });
    view.update(cx, |model, _cx| {
        model.sidebar.now_ms = now;
        let at = model
            .list
            .sessions
            .iter()
            .position(|s| s.id.0 == "demo-codex-1")
            .unwrap();
        model.list.select(at);
        model.dispatch("detail.cards").unwrap();
        let items = model.fill_panel_items();
        let ids: Vec<&str> = items.iter().map(|(id, _)| *id).collect();
        let plan = ids.iter().position(|id| *id == "plan-card").expect("計画カード");
        let detail = ids.iter().position(|id| *id == "detail-cards").expect("詳細カード");
        assert!(plan < detail, "{ids:?}");
        assert!(items[detail].1.contains("README.md"));
        let text = &items[plan].1;
        assert!(text.contains("[完了] 誤字を探す"), "{text}");
        assert!(text.contains("[進行中] README を直す"), "{text}");
        assert!(text.contains("[未着手] 差分を見直す"), "{text}");
        assert!(text.contains("未着手 1 / 進行中 1 / 完了 1"), "{text}");
    });
}

#[gpui::test]
fn gaps_permission_levels_follow_the_provider(cx: &mut TestAppContext) {
    let _home = IsolatedHome::new();
    std::fs::create_dir_all("/tmp/demo/notes").unwrap();
    let now = 10_000_000;
    let (view, cx) = cx.add_window_view(|_window, _cx| {
        let mut other = session("other", "別のプロバイダー", "/tmp/demo/notes".into(), false);
        other.agent = AgentKind::Other("other".into());
        RootView::with_sessions(vec![
            codex_session("demo-codex-1", "/tmp/demo/notes", false),
            other,
        ])
    });
    view.update(cx, |model, _cx| {
        model.sidebar.now_ms = now;
        let at = model
            .list
            .sessions
            .iter()
            .position(|s| s.id.0 == "demo-codex-1")
            .unwrap();
        model.list.select(at);
        let summary = model.permission_summary();
        assert_eq!(summary, "選べる承認方法: 毎回確認 / 編集は自動 / 自動審査 / 自動判定 / 確認なし");
        let mut seen = Vec::new();
        for _ in 0..5 {
            model.dispatch("composer.cyclePermission").unwrap();
            seen.push(hisyocode::composer::permission_label(Some("codex"), &model.current_permission()));
        }
        assert_eq!(seen, vec!["編集は自動", "自動審査", "自動判定", "確認なし", "毎回確認"]);
        assert_eq!(model.fill.status.as_deref(), Some("承認方法: 毎回確認"));
        // 宣言の無いプロバイダーは監督のみ。偽装しない。
        let other = model
            .list
            .sessions
            .iter()
            .position(|s| matches!(s.agent, hisyocode_core::session::AgentKind::OpenCode | hisyocode_core::session::AgentKind::Other(_)))
            .unwrap_or(at);
        if other != at {
            model.list.select(other);
            assert!(model.permission_summary().contains("毎回確認"));
        }
    });
}

#[gpui::test]
fn gaps_key_list_and_repo_result_are_shown(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let project = home.dir.join("newrepo");
    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        // キー割り当ての一覧（コマンド）に、変更した割り当てが出る。
        model.palette.query = "ctrl-k settings.open".into();
        model.dispatch("keys.bind").unwrap();
        model.dispatch("keys.list").unwrap();
        let status = model.fill.status.clone().unwrap();
        assert!(status.starts_with("キー割り当て\n"), "{status}");
        assert!(status.contains("変更 Ctrl+K → 設定"), "{status}");
        // 既定のキーも一覧に載る。
        assert!(status.contains("Ctrl+N → 新規スレッド") || status.contains("⌘N → 新規スレッド"), "{status}");
        // コマンド ID で返す一覧にも変更が出る。
        let lines = hisyocode::keys::summary_lines(&hisyocode_core::sys::home_dir(), 5);
        assert_eq!(lines[0], "変更 ctrl-k → settings.open");
        model.dispatch("keys.reset").unwrap();
        let lines = hisyocode::keys::summary_lines(&hisyocode_core::sys::home_dir(), 0);
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with("ほか "));

        // 新規作成の結果が新規画面と結果の行に出る。
        model.palette.query = project.display().to_string();
        model.dispatch("repo.init").unwrap();
        assert!(model.is_fresh_thread());
        assert_eq!(model.active_cwd().as_deref(), Some(project.as_path()));
        let message = model.repo_message.clone().expect("新規画面に出す結果");
        assert!(message.starts_with("リポジトリを作りました: "), "{message}");
        assert_eq!(model.fill.status.as_deref(), Some(message.as_str()));
        // 新規を開くと前の結果は消える。
        model.dispatch("thread.new").unwrap();
        assert!(model.repo_message.is_none());
    });
}

/// 箱に無い外部ツールを、引数を記録する代用の実行ファイルに差し替える。
/// POSIX のシェルスクリプトなので Unix だけで使う。
#[cfg(unix)]
fn stub_tool(dir: &std::path::Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(unix)]
fn wait_for_calls(path: &std::path::Path, expected: &[&str]) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut calls = String::new();
    while std::time::Instant::now() < deadline {
        if let Ok(text) = std::fs::read_to_string(path) {
            calls = text;
            if expected.iter().all(|expected| calls.contains(expected)) {
                break;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    calls
}

#[cfg(unix)]
#[gpui::test]
fn gaps_external_tools_succeed_when_present(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let project = home.dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let bin = home.dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let log = home.dir.join("calls.log");
    let gh = stub_tool(
        &bin,
        "gh",
        &format!(
            r#"echo "gh $*" >> '{log}'
case "$1 $2" in
  "pr create") echo "https://example.invalid/pull/7" ;;
  "pr view") echo '{{"number":7,"title":"誤字を直す","baseRefName":"main","headRefName":"fix","headRefOid":"0123456789abcdef","url":"https://example.invalid/pull/7","state":"OPEN","reviewDecision":"REVIEW_REQUIRED","statusCheckRollup":[{{"__typename":"CheckRun","name":"cargo (ubuntu)","status":"COMPLETED","conclusion":"FAILURE","detailsUrl":"https://github.com/o/r/actions/runs/77/job/1"}}]}}' ;;
  "pr review") echo "レビューしました" ;;
  "pr merge") echo "マージしました" ;;
  "pr list") echo '[{{"number":7,"title":"A","baseRefName":"main","headRefName":"a","url":"u","state":"OPEN"}},{{"number":8,"title":"B","baseRefName":"a","headRefName":"b","url":"u","state":"OPEN"}}]' ;;
  "run view") echo 'failed log line one'; echo 'failed log line two' ;;
  "run rerun") echo 'rerun started' ;;
  "issue list") printf '#1 バグ\n#2 要望\n' ;;
  "issue create") echo "https://example.invalid/issues/3" ;;
esac"#,
            log = log.display()
        ),
    );
    let editor = stub_tool(&bin, "editor", &format!(r#"echo "editor $*" >> '{}'"#, log.display()));
    let claude = stub_tool(&bin, "claude", &format!(r#"echo "claude $*" >> '{}'"#, log.display()));
    let codex = stub_tool(&bin, "codex", &format!(r#"echo "codex $*" >> '{}'"#, log.display()));
    let file = project.join("README.md");
    std::fs::write(&file, "# demo\n").unwrap();

    let prev: Vec<(&str, Option<OsString>)> = ["HISYOCODE_GH", "HISYOCODE_EDITOR", "HISYOCODE_CLAUDE", "HISYOCODE_CODEX"]
        .into_iter()
        .map(|key| (key, std::env::var_os(key)))
        .collect();
    set_os_env("HISYOCODE_GH", gh.as_os_str());
    set_os_env("HISYOCODE_EDITOR", editor.as_os_str());
    set_os_env("HISYOCODE_CLAUDE", claude.as_os_str());
    set_os_env("HISYOCODE_CODEX", codex.as_os_str());

    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, cx| {
        model.open_folder_path(&project).unwrap();

        // PR: 状態・ログ・再実行・作成・レビュー・HEAD確認つきマージ・スタック
        model.dispatch("pr.status").unwrap();
        assert!(model.fill.status.as_deref().unwrap().contains("PR #7"));
        model.dispatch("pr.logs").unwrap();
        assert!(model.fill.status.as_deref().unwrap().contains("failed log line two"));
        model.dispatch("pr.rerun").unwrap();
        assert!(model.fill.status.as_deref().unwrap().contains("77"));
        model.palette.query = "誤字を直す".into();
        model.composer.draft = "説明".into();
        model.dispatch("pr.create").unwrap();
        assert_eq!(model.fill.status.as_deref(), Some("https://example.invalid/pull/7"));
        model.palette.query = "approve".into();
        model.composer.draft = "lgtm".into();
        model.dispatch("pr.review").unwrap();
        assert_eq!(model.fill.status.as_deref(), Some("レビューしました"));
        model.palette.query = "squash".into();
        model.dispatch("pr.merge").unwrap();
        let confirm = model.pending_confirm.clone().expect("確認が出る");
        assert!(confirm.detail.contains("PR #7") && confirm.detail.contains("main") && confirm.detail.contains("0123456"), "{}", confirm.detail);
        // 確認の前はマージを呼ばない。
        assert!(!std::fs::read_to_string(&log).unwrap().contains("pr merge"));
        model.dispatch("pr.merge.confirm").unwrap();
        assert_eq!(model.fill.status.as_deref(), Some("マージしました"));
        assert!(model.pending_confirm.is_none());
        let calls = std::fs::read_to_string(&log).unwrap();
        assert!(calls.contains("pr merge --squash --match-head-commit 0123456789abcdef"), "{calls}");
        assert!(calls.contains("run rerun 77 --failed"), "{calls}");
        model.dispatch("pr.stack").unwrap();
        let stack = model.fill.status.clone().unwrap();
        assert!(stack.contains("#7") && stack.contains("#8"), "{stack}");

        // 44 Issue: 一覧・作成
        model.dispatch("issue.list").unwrap();
        assert_eq!(model.fill.status.as_deref(), Some("#1 バグ\n#2 要望"));
        model.palette.query = "表示が崩れる".into();
        model.composer.draft = "再現手順".into();
        model.dispatch("issue.create").unwrap();
        assert_eq!(model.fill.status.as_deref(), Some("https://example.invalid/issues/3"));

        // 53 エディタで開く
        model.palette.query = file.display().to_string();
        model.dispatch("file.openEditor").unwrap();
        assert!(model.fill.status.clone().unwrap().starts_with("エディタで開きました: "));

        // 42 Git ホストのログイン: 公式 CLI を下部ターミナルのタブで起動する。
        model.dispatch("settings.open").unwrap();
        model.palette.query = "github".into();
        model.dispatch("git.login").unwrap();
        assert_eq!(wait_for_login_outcome(model, cx).unwrap(), "gh auth login を起動しました");
        assert!(!model.settings.open);
        assert_eq!(model.focus, Focus::Terminal);

        // プロバイダーのログインは対話端末を開くため、コマンド構築だけを確認する。
        let claude = hisyocode_core::provider_login::login_cmd(hisyocode_core::provider_login::ProviderLogin::Claude);
        let codex = hisyocode_core::provider_login::login_cmd(hisyocode_core::provider_login::ProviderLogin::Codex);
        assert_eq!(claude.args, ["auth", "login"]);
        assert_eq!(codex.args, ["login"]);
        assert!(!codex.args.iter().any(|arg| arg.contains("api-key")));
        for (_, mut child) in std::mem::take(&mut model.running_actions) {
            let _ = child.wait();
        }
    });
    let expected_calls = [
        "gh pr create --title 誤字を直す --body 説明",
        "gh pr review --approve --body lgtm",
        "gh pr merge --squash",
        "gh issue create --title 表示が崩れる --body 再現手順",
        "editor ",
        "gh auth login",
    ];
    let calls = wait_for_calls(&log, &expected_calls);
    for expected in expected_calls {
        assert!(calls.contains(expected), "{expected} が呼ばれていません:\n{calls}");
    }
    // トークンや認証ファイルの引数は渡さない。
    assert!(!calls.contains("--with-token") && !calls.contains("--with-api-key"), "{calls}");
    for (key, value) in prev {
        restore_os_env(key, &value);
    }
}

#[gpui::test]
fn gaps_live_rollback_resume_at_reset_and_restart_succeed(cx: &mut TestAppContext) {
    use hisyocode_core::agent::{
        AgentEvent, FakeScript, ItemKind, ItemPhase, ProviderId, RateLimitSnapshot, RateWindow, ThreadEvent,
        ThreadId, TurnOutcome, UsageState,
    };
    use hisyocode_core::event_replay::{self, ThreadMeta};

    let home = IsolatedHome::new();
    let folder = home.dir.join("proj");
    std::fs::create_dir_all(&folder).unwrap();
    event_replay::save_meta(
        &home.dir,
        &ThreadMeta {
            side_session: false,
            account_profile: None,
            thread_id: "h-owned-1".into(),
            agent: "codex".into(),
            cwd: Some(folder.display().to_string()),
            location: None,
            title: Some("作業".into()),
            native_session_id: Some("owned-1".into()),
            model: Some("demo".into()),
            parent: None,
        },
    )
    .unwrap();
    let ev = |seq, event| ThreadEvent {
        thread_id: ThreadId("h-owned-1".into()),
        seq,
        at_ms: 1000 + seq,
        event,
    };
    let mut seq = 0;
    let mut add = |event| {
        seq += 1;
        event_replay::append(&home.dir, &ev(seq, event)).unwrap();
    };
    add(AgentEvent::Started { native_session_id: "owned-1".into(), model: "demo".into() });
    for (turn, text) in [("t1", "一つ目"), ("t2", "二つ目")] {
        add(AgentEvent::TurnStarted { turn_id: turn.into() });
        add(AgentEvent::Item {
            turn_id: turn.into(),
            item_id: format!("u-{turn}"),
            phase: ItemPhase::Completed,
            kind: ItemKind::UserMessage,
            text: text.into(),
            exit_code: None,
            outcome: None,
        });
        add(AgentEvent::TurnCompleted { turn_id: turn.into(), outcome: TurnOutcome::Completed });
    }

    let (view, cx) = cx.add_window_view(|_window, _cx| RootView::new());
    view.update(cx, |model, _cx| {
        let mut script = FakeScript::new("owned-1");
        script.provider_id = Some("codex".into());
        model.live = hisyocode::live::LivePanel::fake(script);
        event_replay::persist_supervised(home.dir.clone(), &model.live.supervisor_handle().unwrap());
        model.list = hisyocode::session_list::load_list();
        model.list.select(0);
        assert_eq!(model.list.selected_session().unwrap().turns.len(), 2);

        // 28 リセット後の再開: 時刻の前は拒否、後は同じ会話を再開する。
        let usage = |reset: u64| {
            vec![(
                ProviderId("codex".into()),
                None,
                UsageState::Known {
                    snapshot: RateLimitSnapshot {
                        windows: vec![RateWindow {
                            label: "5h".into(),
                            used_percent: 100.0,
                            window_minutes: Some(300),
                            resets_at_ms: Some(reset),
                        }],
                        plan: None,
                    },
                    at_ms: 0,
                },
            )]
        };
        model.sidebar.now_ms = 1_000_000;
        model.live.usage = usage(1_000_000 + 10 * 60_000);
        let err = model.dispatch("thread.resumeAtReset").unwrap_err();
        assert_eq!(err, "まだリセットされていません（あと 10 分）");
        assert!(model.live.threads.is_empty());
        model.live.usage = usage(999_000);
        model.dispatch("thread.resumeAtReset").unwrap();
        assert_eq!(model.fill.status.as_deref(), Some("再開しました"));
        assert_eq!(model.live.threads.len(), 1);
        // 入力欄側の設定（フォルダ・再開用の番号）は書き換えない。
        assert!(model.live.cwd.is_empty() && model.live.resume_native_id.is_empty());
        // すでに起動しているスレッドを二重に起こさない。
        for _ in 0..200 {
            model.live.refresh();
            if model.live.threads.iter().any(|t| t.native_session_id.is_some()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(model.live.threads[0].native_session_id.as_deref(), Some("owned-1"));
        assert_eq!(model.live.threads[0].thread_id.0, "h-owned-1");
        let resumed = model.live.events_since(&ThreadId("h-owned-1".into()), seq).unwrap();
        assert!(resumed.events.iter().any(|event| event.seq > seq));
        assert!(resumed.events.iter().all(|event| event.thread_id.0 == "h-owned-1"));
        model.live.usage = usage(999_000);
        assert_eq!(model.dispatch("thread.resumeAtReset").unwrap_err(), "すでに起動しています");
        assert_eq!(model.live.threads.len(), 1);

        // 10 同じスレッドでやり直す: 同じ ThreadId のまま、スレッドは増えない。
        model.live.select_thread(0);
        let before = model.live.threads[0].thread_id.clone();
        model.dispatch("thread.restart").unwrap();
        assert_eq!(model.live.threads.len(), 1);
        assert_eq!(model.live.threads[0].thread_id, before);

        // 36 巻き戻し: 起動中の Codex の最後のターンを切り、自前履歴も切る。
        for _ in 0..200 {
            model.live.refresh();
            if model.live.threads.iter().any(|t| t.native_session_id.is_some()) {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        model.dispatch("thread.rollback").unwrap();
        let ids = event_replay::turn_ids(&hisyocode_core::sys::home_dir(), "h-owned-1");
        assert_eq!(ids, vec!["t1".to_string()]);
        assert_eq!(model.list.selected_session().unwrap().turns.len(), 1);
    });
}


#[gpui::test]
fn plan_lives_on_the_card_not_in_the_body(cx: &mut TestAppContext) {
    let home = IsolatedHome::new();
    let mut session = session_with_plan();
    session.cwd = Some(repo_with_change(&home));
    let now = 10_000_000;
    let (view, cx) = cx.add_window_view(|_window, _cx| {
        RootView::with_sessions(vec![session])
    });
    view.update(cx, |model, _cx| {
        model.sidebar.now_ms = now;
        let at = model
            .list
            .sessions
            .iter()
            .position(|s| s.id.0 == "demo-codex-1")
            .unwrap();
        model.list.select(at);
        let session = model.list.selected_session().unwrap();
        let plan_items: Vec<_> = session
            .turns
            .iter()
            .flat_map(|turn| turn.items.iter())
            .filter(|item| matches!(item, hisyocode_core::session::TurnItem::Plan { .. }))
            .collect();
        assert_eq!(plan_items.len(), 1, "fixture に計画がある");
        assert!(
            plan_items.iter().all(|item| !hisyocode::session_list::shows_in_detail(item)),
            "本文には出さない"
        );
        // 計画のあるスレッドを選ぶとカードが 1 枚出る。
        let items = model.fill_panel_items();
        let plans: Vec<_> = items.iter().filter(|(id, _)| *id == "plan-card").collect();
        assert_eq!(plans.len(), 1, "{items:?}");
        let text = &plans[0].1;
        assert!(text.contains("[完了] 誤字を探す"), "{text}");
        assert!(text.contains("[進行中] README を直す"), "{text}");
        assert!(text.contains("[未着手] 差分を見直す"), "{text}");
        assert!(text.contains("未着手 1 / 進行中 1 / 完了 1"), "{text}");
        // Esc で詳細カードは消えるが、計画カードは本文の代わりなので残す。
        model.dispatch("detail.cards").unwrap();
        assert!(model.fill_panel_items().iter().any(|(id, _)| *id == "detail-cards"));
        let _ = model.handle_key("escape");
        let after = model.fill_panel_items();
        assert!(after.iter().any(|(id, _)| *id == "plan-card"), "{after:?}");
        assert!(after.iter().all(|(id, _)| *id != "detail-cards"), "{after:?}");
    });
}
