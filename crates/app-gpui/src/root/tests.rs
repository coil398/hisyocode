use super::*;

use hisyocode_core::session::{
    AgentKind, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnItem, TurnStatus,
};
use hisyocode_core::threads::ThreadKey;

mod approval;
mod archive;
mod composer;
mod git_actions;
mod header;
mod message_jump;
mod navigation;
mod provider_login;
mod queue;
mod scroll;
mod settings;
mod sidebar;
mod slash;
mod transcript;
mod work_log;

use approval::start_waiting_child;
pub(super) use archive::worktree_archive_repo;
use message_jump::transcript_rows_height;
use slash::{root_with_slash_commands, slash_command};
use work_log::work_log_test_root;

pub(crate) fn session(id: &str, title: &str, status: TurnStatus) -> Session {
    let mut session = Session {
        id: SessionId(id.to_string()),
        agent: AgentKind::Codex,
        title: Some(title.to_string()),
        title_from_provider: false,
        cwd: None,
        location: None,
        git: None,
        parent: None,
        model: ModelSelection {
            model: None,
            effort: None,
            service_tier: None,
            provider: None,
        },
        turns: Vec::new(),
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
        updated_at: Some(10),
    };
    session.turns.push(Turn {
        index: 0,
        status,
        started_at: None,
        completed_at: None,
        items: Vec::new(),
        usage: None,
        user_message_sends: Default::default(), user_message_texts: Default::default(),
        tool_updates: Default::default(),
        event_ids: Default::default(),
        reported_usage: Vec::new(),
        item_times: Default::default(),
        checkpoint: None,
    });
    session
}

pub(super) fn temp_home(name: &str) -> std::path::PathBuf {
    let suffix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    std::env::temp_dir().join(format!("hisyocode-{name}-{}-{suffix}", std::process::id()))
}

fn complete_palette_fixture(root: &mut RootView) {
    let mut items = crate::palette::collect_with(
        &root.palette.query, &root.list.sessions, root.sidebar.now_ms, Some(&root.sidebar.store), |_| None,
    );
    if root.palette.threads_only {
        items.retain(|item| item.thread_key.is_some());
    }
    assert!(root.palette.apply(root.palette.generation, items));
}

fn session_with_user(id: &str, text: &str) -> Session {
    let mut session = session(id, "title", TurnStatus::Completed);
    session.turns[0].items.push(TurnItem::UserMessage {
        text: text.to_string(),
    });
    session
}
