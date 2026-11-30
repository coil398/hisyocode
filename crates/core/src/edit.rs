//! 「ここから編集」: 指定ターンのユーザー発話を返す。
//! 会話の巻き戻しは公式手順が無いときは拒否する。ファイル復元は worktree のみ。

use crate::agent::Capabilities;
use crate::checkpoint::{self, RestoreReport};
use crate::rollback;
use crate::session::{Session, TurnItem};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditFromHere {
    pub text: String,
    pub turn: u32,
    /// チェックポイントが無い、または worktree でないときは `Ok(None)`。
    pub files: Result<Option<RestoreReport>, String>,
    pub conversation: Result<(), String>,
}

/// `turn` のユーザー発話を取り出す。無ければそのターンより前の最後の発話。
pub fn user_text(session: &Session, turn: u32) -> Result<(u32, String), String> {
    let mut last = None;
    for item in &session.turns {
        if item.index > turn {
            break;
        }
        for entry in &item.items {
            if let TurnItem::UserMessage { text } = entry {
                if !text.trim().is_empty() {
                    last = Some((item.index, text.clone()));
                }
            }
        }
    }
    last.ok_or_else(|| "このターンまでにユーザー発話がない".into())
}

/// 本文は必ず返す。会話ロールバックは先に試し、無理なら Err を載せる（履歴は消さない）。
/// ファイルはチェックポイントがある linked worktree だけ復元する。
pub fn from_turn(
    session: &mut Session,
    turn: u32,
    caps: Capabilities,
    provider: &str,
) -> Result<EditFromHere, String> {
    let (turn, text) = user_text(session, turn)?;
    let conversation = rollback::conversation(caps, provider);
    let files = restore_if_possible(session, turn);
    Ok(EditFromHere {
        text,
        turn,
        files,
        conversation,
    })
}

fn restore_if_possible(
    session: &mut Session,
    turn: u32,
) -> Result<Option<RestoreReport>, String> {
    let has_checkpoint = session
        .turns
        .iter()
        .any(|item| item.index == turn && item.checkpoint.is_some());
    if !has_checkpoint {
        return Ok(None);
    }
    match checkpoint::restore_files(session, turn) {
        Ok(report) => Ok(Some(report)),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        AgentKind, ModelSelection, SessionId, TokenUsage, Turn, TurnStatus,
    };

    fn session_with(user: &str) -> Session {
        Session {
            id: SessionId("s".into()),
            agent: AgentKind::Codex,
            title: None,
            title_from_provider: false,
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
            },
            turns: vec![
                Turn {
                    index: 0,
                    status: TurnStatus::Completed,
                    started_at: None,
                    completed_at: None,
                    items: vec![TurnItem::UserMessage {
                        text: user.into(),
                    }],
                    usage: None,
                    user_message_sends: Default::default(),
                    tool_updates: Default::default(),
                    event_ids: Default::default(),
                    reported_usage: Vec::new(),
                    checkpoint: None,
                },
                Turn {
                    index: 1,
                    status: TurnStatus::Completed,
                    started_at: None,
                    completed_at: None,
                    items: vec![TurnItem::AssistantMessage {
                        text: "ok".into(),
                    }],
                    usage: None,
                    user_message_sends: Default::default(),
                    tool_updates: Default::default(),
                    event_ids: Default::default(),
                    reported_usage: Vec::new(),
                    checkpoint: None,
                },
            ],
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            context_updated_at: None,
            started_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn fills_text_and_refuses_unwired_conversation_without_dropping_history() {
        let mut session = session_with("fix typo in the recap");
        let got = from_turn(&mut session, 1, Capabilities::none(), "claude").unwrap();
        assert_eq!(got.text, "fix typo in the recap");
        assert_eq!(got.turn, 0);
        assert_eq!(got.files, Ok(None));
        assert_eq!(
            got.conversation.unwrap_err(),
            "claude は会話の巻き戻しに対応していない"
        );
        assert_eq!(session.turns.len(), 2);

        let err = from_turn(&mut session, 1, Capabilities::all(), "fake")
            .unwrap()
            .conversation
            .unwrap_err();
        assert_eq!(
            err,
            "fake に公式の巻き戻し手順がない"
        );
        assert_eq!(user_text(&session, 5).unwrap().1, "fix typo in the recap");
        assert!(user_text(&session_with(""), 0).is_err());
    }
}
