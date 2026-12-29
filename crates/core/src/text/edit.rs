//! 「ここから編集」: 指定ターンのユーザー発話を返す。
//! 会話の巻き戻しは公式手順が無いときは拒否する。ファイル復元は worktree のみ。

use crate::agent::{AgentEvent, Capabilities, ThreadEvent};
use crate::git::rollback;
use crate::session::{Session, TurnItem};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditFromHere {
    pub text: String,
    pub turn: u32,
    pub conversation: Result<(), String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RollbackScope {
    ConversationAndFiles,
    ConversationOnly,
    FilesOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackEntry {
    pub turn: u32,
    pub text: String,
    pub summary: String,
    pub dropped_turns: usize,
    pub dropped_messages: Vec<String>,
    pub has_checkpoint: bool,
}

pub fn rollback_entries(session: &Session) -> Vec<RollbackEntry> {
    const MAX_MESSAGES: usize = 6;
    let mut turns: Vec<_> = session.turns.iter().collect();
    turns.sort_by_key(|turn| turn.index);
    let mut messages = std::collections::VecDeque::with_capacity(MAX_MESSAGES);
    let mut entries = Vec::new();
    for (i, turn) in turns.into_iter().rev().enumerate() {
        let mut user = None;
        for item in turn.items.iter().rev() {
            let (speaker, text) = match item {
                TurnItem::UserMessage { text } if !text.trim().is_empty() => {
                    user = Some(text);
                    ("自分", text)
                }
                TurnItem::AssistantMessage { text } if !text.trim().is_empty() => ("AI", text),
                _ => continue,
            };
            if messages.len() == MAX_MESSAGES {
                messages.pop_back();
            }
            messages.push_front(format!("{speaker}: {}", rollback_summary(text)));
        }
        if let Some(text) = user {
            entries.push(RollbackEntry {
                turn: turn.index,
                text: text.clone(),
                summary: rollback_summary(text),
                dropped_turns: i + 1,
                dropped_messages: messages.iter().cloned().collect(),
                has_checkpoint: turn.checkpoint.is_some(),
            });
        }
    }
    entries.reverse();
    entries
}

fn rollback_summary(text: &str) -> String {
    const MAX_CHARS: usize = 64;
    let mut chars = text.split_whitespace().flat_map(|word| " ".chars().chain(word.chars())).skip(1);
    let mut summary: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        summary.push('…');
    }
    summary
}

pub fn available_scopes(can_conversation: bool, can_files: bool) -> Vec<RollbackScope> {
    use RollbackScope::*;
    match (can_conversation, can_files) {
        (true, true) => vec![ConversationAndFiles, ConversationOnly, FilesOnly],
        (true, false) => vec![ConversationOnly],
        (false, true) => vec![FilesOnly],
        (false, false) => Vec::new(),
    }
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
    last.ok_or_else(|| "このターンまでにユーザー発話がありません".into())
}

/// 編集する発言と巻き戻しの可否を返す。
pub fn from_turn(
    session: &Session,
    turn: u32,
    caps: Capabilities,
    provider: &str,
) -> Result<EditFromHere, String> {
    let (turn, text) = user_text(session, turn)?;
    let conversation = rollback::conversation(caps, provider);
    Ok(EditFromHere {
        text,
        turn,
        conversation,
    })
}

/// Find the provider turn inside the replayed turn's event interval. Hook events
/// can precede TurnStarted; older Claude logs only have a TurnCompleted ID.
pub fn provider_turn(session: &Session, index: u32, events: &[ThreadEvent]) -> Option<String> {
    let pos = session.turns.iter().position(|turn| turn.index == index)?;
    let start = session.turns[pos].event_ids.turn?;
    let end = session.turns.get(pos + 1).and_then(|turn| turn.event_ids.turn);
    events.iter().filter(|event| event.seq >= start && end.is_none_or(|end| event.seq < end))
        .find_map(|event| match &event.event {
            AgentEvent::TurnStarted { turn_id } | AgentEvent::TurnCompleted { turn_id, .. } => Some(turn_id.clone()),
            _ => None,
        })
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
                provider: None,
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
                    user_message_sends: Default::default(), user_message_texts: Default::default(),
                    tool_updates: Default::default(),
                    event_ids: Default::default(),
                    reported_usage: Vec::new(),
                    item_times: Default::default(),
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
                    user_message_sends: Default::default(), user_message_texts: Default::default(),
                    tool_updates: Default::default(),
                    event_ids: Default::default(),
                    reported_usage: Vec::new(),
                    item_times: Default::default(),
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
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn rollback_entries_summarize_the_selected_turn_and_following_messages() {
        let text = format!("  相談\n{}  ", "続".repeat(70));
        let mut session = session_with(&text);
        session.turns[0].items.push(TurnItem::AssistantMessage { text: "最初の返答".into() });
        session.turns[1].items.insert(0, TurnItem::UserMessage { text: " \n ".into() });
        let mut last = session.turns[0].clone();
        last.index = 5;
        last.checkpoint = Some(crate::session::CheckpointRef { git_ref: "ref".into(), commit: "commit".into() });
        last.items = vec![TurnItem::UserMessage { text: "  次の話\nです ".into() }];
        last.items.extend((0..8).map(|i| TurnItem::AssistantMessage { text: format!("返答 {i}") }));
        session.turns.push(last);

        let entries = rollback_entries(&session);
        let summary = format!("相談 {}…", "続".repeat(61));
        assert_eq!(entries, [
            RollbackEntry {
                turn: 0, text, summary: summary.clone(), dropped_turns: 3, has_checkpoint: false,
                dropped_messages: [format!("自分: {summary}"), "AI: 最初の返答".into(), "AI: ok".into(),
                    "自分: 次の話 です".into(), "AI: 返答 0".into(), "AI: 返答 1".into()].to_vec(),
            },
            RollbackEntry {
                turn: 5, text: "  次の話\nです ".into(), summary: "次の話 です".into(), dropped_turns: 1,
                has_checkpoint: true,
                dropped_messages: std::iter::once("自分: 次の話 です".into())
                    .chain((0..5).map(|i| format!("AI: 返答 {i}"))).collect(),
            },
        ]);
    }

    #[test]
    fn rollback_available_scopes_cover_all_capabilities() {
        use RollbackScope::*;
        assert_eq!(available_scopes(true, true), [ConversationAndFiles, ConversationOnly, FilesOnly]);
        assert_eq!(available_scopes(true, false), [ConversationOnly]);
        assert_eq!(available_scopes(false, true), [FilesOnly]);
        assert!(available_scopes(false, false).is_empty());
    }

    #[test]
    fn fallback_uses_the_provider_id_from_the_selected_message_interval() {
        use crate::agent::{ThreadId, TurnOutcome};
        let mut session = session_with("編集する発言");
        session.turns[0].event_ids.turn = Some(10);
        session.turns[1].event_ids.turn = Some(20);
        let target = from_turn(&session, 1, Capabilities::all(), "codex").unwrap();
        let event = |seq, id: &str| ThreadEvent {
            thread_id: ThreadId("thread".into()), seq, at_ms: seq,
            event: AgentEvent::TurnCompleted { turn_id: id.into(), outcome: TurnOutcome::Completed },
        };
        let events = [event(9, "before"), event(18, "selected"), event(25, "next")];
        assert_eq!(provider_turn(&session, target.turn, &events).as_deref(), Some("selected"));
        assert_eq!(provider_turn(&session, target.turn, &events[2..]), None);
    }

    #[test]
    fn fills_text_and_refuses_unwired_conversation_without_dropping_history() {
        let mut session = session_with("fix typo in the recap");
        let got = from_turn(&mut session, 1, Capabilities::none(), "claude").unwrap();
        assert_eq!(got.text, "fix typo in the recap");
        assert_eq!(got.turn, 0);
        assert_eq!(
            got.conversation.unwrap_err(),
            "claude は会話の巻き戻しに対応していません"
        );
        assert_eq!(session.turns.len(), 2);

        let err = from_turn(&mut session, 1, Capabilities::all(), "fake")
            .unwrap()
            .conversation
            .unwrap_err();
        assert_eq!(
            err,
            "fake に公式の巻き戻し手順がありません"
        );
        assert_eq!(user_text(&session, 5).unwrap().1, "fix typo in the recap");
        assert!(user_text(&session_with(""), 0).is_err());
    }
}
