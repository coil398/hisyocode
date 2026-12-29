//! 予算付き handoff 抜粋と、フォーク / プロバイダー切替の方針。
//! 要約は作らない。ネイティブ fork が使えるときだけそれを選び、無ければ抜粋で新規起動する。

use std::path::PathBuf;

use crate::agent::Capabilities;
use crate::session::{Session, TurnItem};
use crate::threads::ThreadKey;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    pub max_bytes: usize,
}

impl Default for Budget {
    fn default() -> Self {
        Self { max_bytes: 8 * 1024 }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Clip {
    pub role: &'static str,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Excerpt {
    pub clips: Vec<Clip>,
    pub bytes: usize,
    pub truncated: bool,
}

/// 新しいターンから古いターンへ拾い、予算に収まるまで残す。結果は古い順。
pub fn select(session: &Session, budget: Budget) -> Excerpt {
    let mut clips = Vec::new();
    let mut bytes = 0usize;
    let mut truncated = false;
    for turn in session.turns.iter().rev() {
        let mut turn_clips = Vec::new();
        for item in &turn.items {
            if let Some(clip) = clip_of(item) {
                turn_clips.push(clip);
            }
        }
        for clip in turn_clips.into_iter().rev() {
            let add = clip_bytes(&clip);
            if bytes.saturating_add(add) > budget.max_bytes && !clips.is_empty() {
                truncated = true;
                continue;
            }
            if bytes.saturating_add(add) > budget.max_bytes {
                truncated = true;
                let mut clipped = clip;
                clipped.text = trim_to(clipped.text, budget.max_bytes.saturating_sub(bytes + clipped.role.len() + 2));
                let add = clip_bytes(&clipped);
                if add > 0 && bytes.saturating_add(add) <= budget.max_bytes {
                    bytes += add;
                    clips.push(clipped);
                }
                continue;
            }
            bytes += add;
            clips.push(clip);
        }
        if truncated {
            break;
        }
    }
    clips.reverse();
    Excerpt {
        clips,
        bytes,
        truncated,
    }
}

pub fn prompt(excerpt: &Excerpt) -> String {
    let mut out = String::new();
    for clip in &excerpt.clips {
        if !out.is_empty() {
            out.push_str("\n\n");
        }
        out.push_str(clip.role);
        out.push_str(":\n");
        out.push_str(&clip.text);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForkKind {
    Native,
    Handoff,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForkPlan {
    pub kind: ForkKind,
    pub provider: String,
    pub parent: ThreadKey,
    pub cwd: Option<PathBuf>,
    pub location: crate::agent::location::Location,
    pub fork_from_native_id: Option<String>,
    pub initial_prompt: Option<String>,
    pub excerpt: Excerpt,
}

/// ネイティブ fork が宣言されていればそれを使い、無ければ抜粋で新規起動する。
pub fn plan(session: &Session, provider: &str, caps: Capabilities, budget: Budget) -> ForkPlan {
    let excerpt = select(session, budget);
    let parent = ThreadKey::of(session);
    if caps.fork {
        ForkPlan {
            kind: ForkKind::Native,
            provider: provider.to_string(),
            parent,
            cwd: session.cwd.clone(),
            location: session.location.clone().unwrap_or_default(),
            fork_from_native_id: Some(session.id.0.clone()),
            initial_prompt: None,
            excerpt,
        }
    } else {
        let text = prompt(&excerpt);
        ForkPlan {
            kind: ForkKind::Handoff,
            provider: provider.to_string(),
            parent,
            cwd: session.cwd.clone(),
            location: session.location.clone().unwrap_or_default(),
            fork_from_native_id: None,
            initial_prompt: if text.is_empty() { None } else { Some(text) },
            excerpt,
        }
    }
}

fn clip_of(item: &TurnItem) -> Option<Clip> {
    match item {
        TurnItem::UserMessage { text } if !text.is_empty() => Some(Clip {
            role: "user",
            text: text.clone(),
        }),
        TurnItem::AssistantMessage { text } if !text.is_empty() => Some(Clip {
            role: "assistant",
            text: text.clone(),
        }),
        _ => None,
    }
}

fn clip_bytes(clip: &Clip) -> usize {
    clip.role.len().saturating_add(2).saturating_add(clip.text.len())
}

fn trim_to(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{
        AgentKind, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnStatus,
    };

    fn session(items: Vec<Vec<TurnItem>>) -> Session {
        let mut session = Session {
            id: SessionId("src".into()),
            agent: AgentKind::Codex,
            title: Some("src".into()),
            title_from_provider: false,
            cwd: Some(PathBuf::from("/tmp/example")),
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
            updated_at: Some(1),
        };
        for (index, items) in items.into_iter().enumerate() {
            session.turns.push(Turn {
                index: index as u32,
                status: TurnStatus::Completed,
                started_at: None,
                completed_at: None,
                items,
                usage: None,
                user_message_sends: Default::default(), user_message_texts: Default::default(),
                tool_updates: Default::default(),
                event_ids: Default::default(),
                reported_usage: Vec::new(),
                item_times: Default::default(),
                checkpoint: None,
            });
        }
        session
    }

    #[test]
    fn select_keeps_the_newest_clips_within_the_budget() {
        let session = session(vec![
            vec![TurnItem::UserMessage {
                text: "old".into(),
            }],
            vec![TurnItem::AssistantMessage {
                text: "answer".into(),
            },
            TurnItem::UserMessage {
                text: "new".into(),
            }],
        ]);
        let all = select(&session, Budget { max_bytes: 10_000 });
        assert_eq!(
            all.clips.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
            vec!["old", "answer", "new"]
        );
        assert!(!all.truncated);
        let tight = select(&session, Budget { max_bytes: 20 });
        assert!(tight.truncated);
        assert!(tight.clips.iter().any(|clip| clip.text == "new"));
        assert!(!tight.clips.iter().any(|clip| clip.text == "old"));
        let text = prompt(&tight);
        assert!(text.contains("user:\nnew"));
    }

    #[test]
    fn plan_uses_native_fork_only_when_declared() {
        let session = session(vec![vec![TurnItem::UserMessage {
            text: "hi".into(),
        }]]);
        let native = plan(&session, "fake", Capabilities::all(), Budget::default());
        assert_eq!(native.kind, ForkKind::Native);
        assert_eq!(native.fork_from_native_id.as_deref(), Some("src"));
        assert!(native.initial_prompt.is_none());
        let handoff = plan(&session, "codex", Capabilities::none(), Budget::default());
        assert_eq!(handoff.kind, ForkKind::Handoff);
        assert_eq!(handoff.fork_from_native_id, None);
        assert_eq!(handoff.initial_prompt.as_deref(), Some("user:\nhi"));
        assert_eq!(handoff.parent.0, "codex/src");
    }
}
