//! サブエージェント（子セッション）と、同じ cwd のサイドチャット。

use crate::session::{ApprovalRequest, Session, SessionId, Timestamp, TurnItem};
use serde::{Deserialize, Serialize};

#[path = "agy_subagents.rs"]
pub mod agy;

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

pub fn reports(session: &Session) -> impl Iterator<Item = &Report> {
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

pub fn parent<'a>(sessions: &'a [Session], child: &Session) -> Option<&'a Session> {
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

pub fn side_chats<'a>(sessions: &'a [Session], session: &Session) -> Vec<&'a Session> {
    let Some(cwd) = session.cwd.as_ref() else {
        return Vec::new();
    };
    sessions
        .iter()
        .filter(|other| {
            other.id != session.id
                && other.cwd.as_ref() == Some(cwd)
                && other.parent.as_ref() != Some(&session.id)
                && session.parent.as_ref() != Some(&other.id)
                && !named_child(session, &other.id)
                && !named_child(other, &session.id)
        })
        .collect()
}

/// 親自身と子の未処理承認。親が先。
pub fn aggregated_pending<'a>(
    sessions: &'a [Session],
    parent: &'a Session,
) -> Vec<(&'a Session, &'a ApprovalRequest)> {
    let mut out = Vec::new();
    for request in &parent.pending_approvals {
        out.push((parent, request));
    }
    for child in children(sessions, parent) {
        for request in &child.pending_approvals {
            out.push((child, request));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        AgentKind, ApprovalKind, ModelSelection, TokenUsage, Turn, TurnStatus,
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
    fn children_side_chats_and_aggregated_pending() {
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
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        parent.pending_approvals.push(ApprovalRequest {
            kind: ApprovalKind::Command,
            detail: "parent cmd".into(),
            requested_at: None,
            call_id: String::new(),
        });
        let mut child = session("c", Some("p"), Some("/tmp/example"));
        child.pending_approvals.push(ApprovalRequest {
            kind: ApprovalKind::Command,
            detail: "child cmd".into(),
            requested_at: None,
            call_id: String::new(),
        });
        let named = session("named", None, Some("/tmp/example"));
        let side = session("side", None, Some("/tmp/example"));
        let other = session("other", None, Some("/tmp/elsewhere"));
        let sessions = vec![parent.clone(), child, named, side, other];
        let kids = children(&sessions, &sessions[0]);
        assert_eq!(
            kids.iter().map(|s| s.id.0.as_str()).collect::<Vec<_>>(),
            vec!["c", "named"]
        );
        let chats = side_chats(&sessions, &sessions[0]);
        assert_eq!(
            chats.iter().map(|s| s.id.0.as_str()).collect::<Vec<_>>(),
            vec!["side"]
        );
        let pending = aggregated_pending(&sessions, &sessions[0]);
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].1.detail, "parent cmd");
        assert_eq!(pending[1].1.detail, "child cmd");
    }
}
