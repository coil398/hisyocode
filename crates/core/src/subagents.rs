//! サブエージェント（子セッション）と、同じ cwd のサイドチャット。

use crate::session::{Session, SessionId, Timestamp, TurnItem};
use serde::{Deserialize, Serialize};

pub mod agy;
pub mod agy_swarm;

pub mod external;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Running,
    Attention,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub id: String,
    pub title: Option<String>,
    pub status: Status,
    pub summary: String,
    pub started_at: Option<Timestamp>,
    pub updated_at: Timestamp,
}

#[cfg(test)]
pub(crate) fn reports(session: &Session) -> impl Iterator<Item = &Report> {
    session.turns.iter().flat_map(|turn| &turn.items).filter_map(|item| match item {
        TurnItem::ProviderSubagent(report) => Some(report),
        _ => None,
    })
}

pub fn children<'a>(sessions: &'a [Session], parent: &Session) -> Vec<&'a Session> {
    let mut children: Vec<_> = sessions.iter()
        .filter(|session| session.id != parent.id && is_child(session, parent))
        .collect();
    children.sort_by_key(|session| std::cmp::Reverse(session.updated_at));
    children
}

#[cfg(test)]
pub(crate) fn parent<'a>(sessions: &'a [Session], child: &Session) -> Option<&'a Session> {
    child.parent.as_ref().and_then(|id| {
        sessions.iter().find(|session| session.id == *id && session.id != child.id)
    }).or_else(|| {
        sessions.iter().find(|session| session.id != child.id && named_child(session, &child.id))
    })
}

fn is_child(session: &Session, parent: &Session) -> bool {
    session.parent.as_ref().map_or_else(|| named_child(parent, &session.id), |id| *id == parent.id)
}

fn named_child(parent: &Session, child: &SessionId) -> bool {
    parent.turns.iter().flat_map(|turn| &turn.items).any(|item| {
        matches!(item, TurnItem::Subagent { child: id } if id == child)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        AgentKind, ModelSelection, TokenUsage, Turn, TurnStatus,
    };
    use std::path::PathBuf;

    fn session(id: &str, parent: Option<&str>, cwd: Option<&str>) -> Session {
        Session {
            id: SessionId(id.into()),
            agent: AgentKind::Codex,
            title: Some(id.into()),
            title_from_provider: false,
            cwd: cwd.map(PathBuf::from),
            location: None,
            git: None,
            parent: parent.map(|id| SessionId(id.into())),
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
            updated_at: Some(1),
        }
    }

    #[test]
    fn children_include_linked_and_named_sessions() {
        let mut parent = session("p", None, Some("/tmp/example"));
        parent.turns.push(Turn {
            index: 0,
            status: TurnStatus::Completed,
            started_at: None,
            completed_at: None,
            items: vec![TurnItem::Subagent {
                child: SessionId("named".into()),
            }],
            usage: None,
            user_message_sends: Default::default(), user_message_texts: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        let child = session("c", Some("p"), Some("/tmp/example"));
        let named = session("named", None, Some("/tmp/example"));
        let side = session("side", None, Some("/tmp/example"));
        let other = session("other", None, Some("/tmp/elsewhere"));
        let sessions = vec![parent.clone(), child, named, side, other];
        let kids = children(&sessions, &sessions[0]);
        assert_eq!(
            kids.iter().map(|s| s.id.0.as_str()).collect::<Vec<_>>(),
            vec!["c", "named"]
        );
    }
}
