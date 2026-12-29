//! 観察型セッションの全文検索。`hisyocode_core::search` をそのまま載せる。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use hisyocode_core::search::{self, Field, Hit, Query, Recents};
use hisyocode_core::session::Session;
use hisyocode_core::threads::MetaStore;

use crate::{fail, json_ok, RpcResponse};

const SNIPPET_WIDTH: usize = 120;

#[derive(Debug, Deserialize)]
struct SearchBody {
    q: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchHitRow {
    session_id: String,
    agent: String,
    title: String,
    field: &'static str,
    turn: Option<u32>,
    item: Option<usize>,
    rank: u32,
    snippet: String,
}

#[derive(Debug, Serialize)]
struct SearchBodyOut {
    metadata: Vec<SearchHitRow>,
    messages: Vec<SearchHitRow>,
}

pub fn dispatch(
    sessions: &[Session],
    now_ms: u64,
    id: String,
    body: Value,
    store: Option<&MetaStore>,
) -> RpcResponse {
    let incoming = match serde_json::from_value::<SearchBody>(body) {
        Ok(incoming) => incoming,
        Err(_) => return fail(id, "invalid request"),
    };
    let query = Query::parse(&incoming.q);
    let results = search::search_in(sessions, &query, &Recents::default(), now_ms, store);
    let body = SearchBodyOut {
        metadata: results
            .metadata
            .iter()
            .filter_map(|hit| row(sessions, &query, hit))
            .collect(),
        messages: results
            .messages
            .iter()
            .filter_map(|hit| row(sessions, &query, hit))
            .collect(),
    };
    json_ok(id, body)
}

fn row(sessions: &[Session], query: &Query, hit: &Hit) -> Option<SearchHitRow> {
    let session = sessions.get(hit.session)?;
    let (field, turn, item, source) = match hit.field {
        Field::Title => (
            "title",
            None,
            None,
            session.title.clone().unwrap_or_default(),
        ),
        Field::Cwd => (
            "cwd",
            None,
            None,
            session
                .cwd
                .as_ref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
        ),
        Field::Branch => (
            "branch",
            None,
            None,
            session
                .git
                .as_ref()
                .and_then(|git| git.branch.clone())
                .unwrap_or_default(),
        ),
        Field::Pr => (
            "pr",
            None,
            None,
            String::new(),
        ),
        Field::Project => (
            "project",
            None,
            None,
            session
                .cwd
                .as_ref()
                .and_then(|path| path.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
        ),
        Field::Message { turn, item } => (
            "message",
            Some(turn),
            Some(item),
            message_text(session, turn, item).unwrap_or_default(),
        ),
    };
    Some(SearchHitRow {
        session_id: session.id.0.clone(),
        agent: search::agent_label(&session.agent).to_string(),
        title: session
            .title
            .clone()
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| "無題".to_string()),
        field,
        turn,
        item,
        rank: hit.rank,
        snippet: search::snippet(&source, query, SNIPPET_WIDTH),
    })
}

fn message_text(session: &Session, turn: u32, item: usize) -> Option<String> {
    let turn = session.turns.iter().find(|entry| entry.index == turn)?;
    match turn.items.get(item)? {
        hisyocode_core::session::TurnItem::UserMessage { text }
        | hisyocode_core::session::TurnItem::AssistantMessage { text } => Some(text.clone()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::{fixture_session, MemoryBackend};
    use crate::{Loopback, RpcRequest};
    use hisyocode_core::session::{AgentKind, GitContext, Turn, TurnItem, TurnStatus};
    use serde_json::json;
    use std::path::PathBuf;

    fn request(id: &str, method: &str, body: Value) -> RpcRequest {
        RpcRequest {
            id: id.into(),
            method: method.into(),
            body,
        }
    }

    #[test]
    fn search_finds_title_and_message() {
        let mut session = fixture_session("s1", "fix typo", AgentKind::Codex);
        session.cwd = Some(PathBuf::from("/tmp/example"));
        session.git = Some(GitContext {
            branch: Some("topic".into()),
            worktree: None,
        });
        session.turns.push(Turn {
            index: 0,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: vec![
                TurnItem::UserMessage {
                    text: "please typo".into(),
                },
                TurnItem::AssistantMessage {
                    text: "done".into(),
                },
            ],
            usage: None,
            user_message_sends: Default::default(), user_message_texts: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        let mut backend = MemoryBackend::new();
        backend.insert_session(session);
        let mut loopback = Loopback::new(backend);
        let titled = loopback.call(request("s", "search", json!({ "q": "typo" })));
        assert_eq!(titled.error, None, "{titled:?}");
        let body = titled.body.expect("body");
        assert_eq!(body["metadata"][0]["sessionId"], "s1");
        assert_eq!(body["metadata"][0]["field"], "title");
        assert!(body["messages"].as_array().unwrap().is_empty());

        let message = loopback.call(request("m", "search", json!({ "q": "please" })));
        assert_eq!(message.error, None, "{message:?}");
        let body = message.body.expect("body");
        assert!(body["metadata"].as_array().unwrap().is_empty());
        assert_eq!(body["messages"][0]["field"], "message");
        assert_eq!(body["messages"][0]["snippet"], "please typo");
        assert_eq!(body["messages"][0]["sessionId"], "s1");
    }

    #[test]
    fn missing_query_is_invalid() {
        let mut loopback = Loopback::new(MemoryBackend::new());
        let response = loopback.call(request("s", "search", json!({})));
        assert_eq!(response.error.as_deref(), Some("invalid request"));
    }
}
