#[cfg(test)]
#[path = "../../test_home.rs"]
mod test_home;

use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard};

use gpui::TestAppContext;
use hisyocode::session_list::{
    approval_lines, context_text, display_title, item_text, last_turn_status, model_text,
    pending_count, usage_text,
};
use hisyocode_core::session::{
    AgentKind, ApprovalKind, ApprovalRequest, ContextWindow, ErrorClass, ModelSelection, PlanStep,
    PlanStepStatus, ReasoningEffort, Session, SessionId, TokenUsage, Turn, TurnItem, TurnStatus,
};

#[gpui::test]
fn root_view_title(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_window, _cx| hisyocode::root::RootView::new());
    let (title, version) = view.read_with(cx, |model, _| {
        (model.title.as_str().to_string(), model.version.as_str().to_string())
    });
    assert_eq!(title, "hisyocode");
    assert_eq!(version, env!("CARGO_PKG_VERSION"));
}

#[gpui::test]
fn session_list_shows_fixture_rows(cx: &mut TestAppContext) {
    let sessions = vec![
        fixture_session("codex-1", AgentKind::Codex, "fix typo", TurnStatus::Completed),
        fixture_session("claude-1", AgentKind::Claude, "review pr", TurnStatus::Running),
    ];
    let (view, cx) =
        cx.add_window_view(|_window, _cx| hisyocode::root::RootView::with_sessions(sessions));
    view.read_with(cx, |model, _| {
        assert_eq!(model.list.sessions.len(), 2);
        let first = &model.list.sessions[0];
        let second = &model.list.sessions[1];
        assert_eq!(display_title(first), "fix typo");
        assert_eq!(first.agent, AgentKind::Codex);
        assert_eq!(last_turn_status(first), TurnStatus::Completed);
        assert_eq!(display_title(second), "review pr");
        assert_eq!(second.agent, AgentKind::Claude);
        assert_eq!(last_turn_status(second), TurnStatus::Running);
    });
}

#[gpui::test]
fn session_detail_shows_selected_turns(cx: &mut TestAppContext) {
    let sessions = vec![
        fixture_session_with_items(
            "codex-1",
            AgentKind::Codex,
            "fix typo",
            TurnStatus::Completed,
            vec![
                TurnItem::UserMessage {
                    text: "typo を直して".into(),
                },
                TurnItem::AssistantMessage {
                    text: "直しました".into(),
                },
            ],
        ),
        fixture_session_with_items(
            "claude-1",
            AgentKind::Claude,
            "review pr",
            TurnStatus::Running,
            vec![TurnItem::UserMessage {
                text: "PR を見て".into(),
            }],
        ),
    ];
    let (view, cx) =
        cx.add_window_view(|_window, _cx| hisyocode::root::RootView::with_sessions(sessions));

    view.read_with(cx, |model, _| {
        assert_eq!(model.list.selected, None);
        assert!(model.list.selected_session().is_none());
    });

    view.update(cx, |model, cx| {
        model.list.select(0);
        assert_eq!(model.list.selected, Some(0));
        let session = model.list.selected_session().unwrap();
        assert_eq!(display_title(session), "fix typo");
        assert_eq!(
            speech_texts(session),
            ["typo を直して".to_string(), "直しました".to_string()]
        );

        model.list.select(1);
        let session = model.list.selected_session().unwrap();
        assert_eq!(model.list.selected, Some(1));
        assert_eq!(display_title(session), "review pr");
        assert_eq!(
            session.turns[0].items.as_slice(),
            &[TurnItem::UserMessage {
                text: "PR を見て".into(),
            }]
        );

        model.list.select(99);
        assert_eq!(model.list.selected, Some(1));
        assert_eq!(
            display_title(model.list.selected_session().unwrap()),
            "review pr"
        );
        cx.notify();
    });
}

#[gpui::test]
fn session_detail_shows_usage_and_approvals(cx: &mut TestAppContext) {
    let mut session = fixture_session_with_items(
        "codex-1",
        AgentKind::Codex,
        "fix typo",
        TurnStatus::Completed,
        vec![TurnItem::UserMessage {
            text: "typo を直して".into(),
        }],
    );
    session.model = ModelSelection {
        model: Some("gpt-5".into()),
        effort: Some(ReasoningEffort::High),
        service_tier: Some("priority".into()),
        provider: None,
    };
    session.usage = TokenUsage {
        input: 100,
        cached_input: 50,
        cache_write: 0,
        output: 20,
        reasoning: 10,
    };
    session.context = Some(ContextWindow {
        used: 27,
        max: Some(128_000),
        auto_compact_threshold: None,
    });
    session.pending_approvals = vec![
        ApprovalRequest {
            kind: ApprovalKind::Command,
            detail: "ls".into(),
            requested_at: None,
            call_id: String::new(),
        },
        ApprovalRequest {
            kind: ApprovalKind::FilePatch,
            detail: "a.rs".into(),
            requested_at: None,
            call_id: String::new(),
        },
    ];

    let (view, cx) =
        cx.add_window_view(|_window, _cx| hisyocode::root::RootView::with_sessions(vec![session]));

    view.update(cx, |model, cx| {
        model.list.select(0);
        let session = model.list.selected_session().unwrap();
        assert_eq!(session.agent, AgentKind::Codex);
        assert_eq!(display_title(session), "fix typo");
        assert_eq!(
            session.cwd.as_deref(),
            Some(std::path::Path::new("/tmp/proj"))
        );
        let model_line = model_text(session, session.model.model.as_deref().unwrap_or_default()).to_ascii_lowercase();
        assert!(model_line.contains("gpt-5"), "{model_line}");
        assert!(model_line.contains("高"), "{model_line}");
        assert!(!model_line.contains("priority"), "{model_line}");
        let usage = usage_text(session);
        assert!(usage.contains("入力 100"), "{usage}");
        assert!(usage.contains("キャッシュ読込 50"), "{usage}");
        assert!(usage.contains("出力 20"), "{usage}");
        assert!(usage.contains("推論 10"), "{usage}");
        let context = context_text(session);
        assert!(context.contains("27"), "{context}");
        assert!(context.contains("128000"), "{context}");
        assert_eq!(pending_count(session), 2);
        let approvals = approval_lines(session);
        assert!(
            approvals
                .iter()
                .any(|line| line.contains("コマンド") && line.contains("ls")),
            "{approvals:?}"
        );
        assert!(
            approvals
                .iter()
                .any(|line| line.contains("ファイル") && line.contains("a.rs")),
            "{approvals:?}"
        );
        assert_eq!(speech_texts(session), ["typo を直して".to_string()]);
        cx.notify();
    });
}

#[gpui::test]
fn session_detail_shows_tools_plan_and_error(cx: &mut TestAppContext) {
    let session = fixture_session_with_items(
        "codex-1",
        AgentKind::Codex,
        "fix typo",
        TurnStatus::Completed,
        vec![
            TurnItem::UserMessage {
                text: "直して".into(),
            },
            TurnItem::Command {
                context: Default::default(),
                command: "ls -la".into(),
                exit_code: Some(0),
                output: Some("ok".into()),
            end: hisyocode_core::session::CommandEnd::Unspecified,
        },
            TurnItem::FileChange {
                path: PathBuf::from("src/main.rs"),
                additions: Some(3),
                deletions: Some(1),
            },
            TurnItem::Plan {
                steps: vec![
                    PlanStep {
                        text: "調べる".into(),
                        status: PlanStepStatus::InProgress,
                    },
                    PlanStep {
                        text: "直す".into(),
                        status: PlanStepStatus::Pending,
                    },
                ],
            },
            TurnItem::Error {
                class: ErrorClass::UsageLimit,
                message: "API Error: rate limit reached".into(),
            },
        ],
    );
    let (view, cx) =
        cx.add_window_view(|_window, _cx| hisyocode::root::RootView::with_sessions(vec![session]));

    view.update(cx, |model, cx| {
        model.list.select(0);
        let session = model.list.selected_session().unwrap();
        assert_eq!(session.agent, AgentKind::Codex);
        assert_eq!(display_title(session), "fix typo");
        assert_eq!(
            session.cwd.as_deref(),
            Some(std::path::Path::new("/tmp/proj"))
        );
        assert_eq!(session.turns[0].status, TurnStatus::Completed);
        let items = &session.turns[0].items;
        let user = item_text(&items[0]).unwrap();
        assert!(user.contains("直して"), "{user}");
        let command = item_text(&items[1]).unwrap();
        assert!(command.contains("ls -la"), "{command}");
        assert!(command.contains("exit 0"), "{command}");
        assert!(command.contains("ok"), "{command}");
        let file = item_text(&items[2]).unwrap();
        assert!(file.contains("src/main.rs"), "{file}");
        assert!(file.contains('3'), "{file}");
        assert!(file.contains('1'), "{file}");
        let plan = item_text(&items[3]).unwrap();
        assert!(plan.contains("計画"), "{plan}");
        assert!(plan.contains("調べる"), "{plan}");
        assert!(plan.contains("進行中"), "{plan}");
        assert!(plan.contains("直す"), "{plan}");
        assert!(plan.contains("未着手"), "{plan}");
        let error = item_text(&items[4]).unwrap();
        assert!(error.contains("usage_limit"), "{error}");
        assert!(error.contains("API Error: rate limit reached"), "{error}");
        cx.notify();
    });
}

#[gpui::test]
fn empty_composer_requires_a_provider_or_a_native_location(cx: &mut TestAppContext) {
    let (view, cx) = cx.add_window_view(|_, _| hisyocode::root::RootView::new());
    view.update(cx, |model, _| {
        model.composer.set_draft("hello from hisyocode");
        assert_eq!(model.dispatch("composer.send"), Err("選べるプロバイダーがありません".into()));
        assert_eq!(model.composer.draft, "hello from hisyocode");
    });
}

#[gpui::test]
fn composer_ignores_an_empty_message(cx: &mut TestAppContext) {
    let sessions = vec![fixture_session(
        "h-codex", AgentKind::Codex, "fix typo", TurnStatus::Completed,
    )];
    let (view, cx) =
        cx.add_window_view(|_, _| hisyocode::root::RootView::with_sessions(sessions));
    view.update(cx, |model, _| {
        model.list.select(0);
        // 空のまま送っても何も起きず、エラーも出さない。
        assert_eq!(model.dispatch("composer.send"), Ok(()));
        assert!(model.last_error.is_none());
        assert!(model.live.threads.is_empty());
    });
}

fn speech_texts(session: &Session) -> Vec<String> {
    session
        .turns
        .iter()
        .flat_map(|turn| &turn.items)
        .filter_map(|item| match item {
            TurnItem::UserMessage { .. }
            | TurnItem::AssistantMessage { .. }
            | TurnItem::Reasoning { .. } => item_text(item),
            _ => None,
        })
        .collect()
}

fn fixture_session(id: &str, agent: AgentKind, title: &str, status: TurnStatus) -> Session {
    fixture_session_with_items(id, agent, title, status, Vec::new())
}

fn fixture_session_with_items(
    id: &str,
    agent: AgentKind,
    title: &str,
    status: TurnStatus,
    items: Vec<TurnItem>,
) -> Session {
    Session {
        id: SessionId(id.to_string()),
        agent,
        title: Some(title.to_string()),
        title_from_provider: false,
        cwd: Some(PathBuf::from("/tmp/proj")),
        location: None,
        git: None,
        parent: None,
        model: ModelSelection {
            model: None,
            effort: None,
            service_tier: None,
            provider: None,
        },
        turns: vec![Turn {
            index: 0,
            status,
            started_at: None,
            completed_at: None,
            items,
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        }],
        pending_approvals: Vec::new(),
        usage: TokenUsage {
            input: 0,
            cached_input: 0,
            cache_write: 0,
            output: 0,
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

fn home_env_lock() -> MutexGuard<'static, ()> {
    static LOCK: Mutex<()> = Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

struct IsolatedHome {
    dir: PathBuf,
    prev_home: Option<OsString>,
    #[cfg(windows)]
    prev_userprofile: Option<OsString>,
    _lock: MutexGuard<'static, ()>,
}

impl IsolatedHome {
    fn new() -> Self {
        let lock = home_env_lock();
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("hisyocode-send-{}-{n}", std::process::id()));
        assert!(
            !dir.starts_with("/tmp/emptyhome"),
            "outbox home must not be the cargo HOME sandbox"
        );
        std::fs::create_dir_all(&dir).expect("create temp home");
        let prev_home = std::env::var_os("HOME");
        set_os_env("HOME", dir.as_os_str());
        #[cfg(windows)]
        let prev_userprofile = {
            let prev = std::env::var_os("USERPROFILE");
            set_os_env("USERPROFILE", dir.as_os_str());
            prev
        };
        Self {
            dir,
            prev_home,
            #[cfg(windows)]
            prev_userprofile,
            _lock: lock,
        }
    }
}

impl Drop for IsolatedHome {
    fn drop(&mut self) {
        restore_os_env("HOME", &self.prev_home);
        #[cfg(windows)]
        restore_os_env("USERPROFILE", &self.prev_userprofile);
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn set_os_env(key: &str, value: &OsStr) {
    // SAFETY: IsolatedHome holds home_env_lock and restores the previous value in Drop.
    unsafe { std::env::set_var(key, value) }
}

fn restore_os_env(key: &str, prev: &Option<OsString>) {
    // SAFETY: same lock as set_os_env. remove_var only when the variable was unset.
    unsafe {
        match prev {
            Some(value) => std::env::set_var(key, value),
            None => std::env::remove_var(key),
        }
    }
}
