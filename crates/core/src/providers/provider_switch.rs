//! プロバイダーをまたいで続けた会話の対応と履歴。
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    path::Path,
};

use serde::{Deserialize, Serialize};

use crate::{
    session::handoff::{self, Budget},
    session::{AgentKind, Session, Timestamp, TurnItem},
    threads::ThreadKey,
};

const OPEN: &str = "<hisyocode_handoff>";
const CLOSE: &str = "</hisyocode_handoff>";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSwitchStore {
    pub version: u32,
    pub chains: BTreeMap<ThreadKey, SwitchChain>,
    #[serde(skip)]
    load_failed: bool,
}

impl Default for ProviderSwitchStore {
    fn default() -> Self {
        Self {
            version: 1,
            chains: BTreeMap::new(),
            load_failed: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchChain {
    pub anchor: ThreadKey,
    pub segments: Vec<SwitchSegment>,
    pub pending: Option<PendingSwitch>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SwitchSegment {
    pub key: ThreadKey,
    pub provider: String,
    pub model: Option<String>,
    pub started_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSwitch {
    pub provider: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub budget_bytes: usize,
    pub handoff_prompt: String,
    pub handoff_bytes: usize,
    pub handoff_clips: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnAttribution {
    pub provider: String,
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandoffPreview {
    pub prompt: String,
    pub bytes: usize,
    pub clips: usize,
    pub truncated: bool,
}

pub fn load(home: &Path) -> ProviderSwitchStore {
    let path = home.join(".hisyocode/provider_switches.json");
    let result = match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|error| error.to_string()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return ProviderSwitchStore::default();
        }
        Err(error) => Err(error.to_string()),
    };
    result.unwrap_or_else(|error| {
        crate::dlog::err("provider_switch.load", &error);
        ProviderSwitchStore { load_failed: true, ..ProviderSwitchStore::default() }
    })
}

pub fn save(home: &Path, store: &ProviderSwitchStore) -> Result<(), String> {
    if store.load_failed {
        return Err("切り替え履歴を読み込めなかったため、元のファイルを保持しました".into());
    }
    let dir = home.join(".hisyocode");
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let bytes = serde_json::to_vec_pretty(store).map_err(|error| error.to_string())?;
    crate::events::save_atomic(&dir, &dir.join("provider_switches.json"), &bytes)
        .map_err(str::to_owned)
}

impl ProviderSwitchStore {
    pub fn resolve_anchor(&self, key: &ThreadKey) -> ThreadKey {
        if self.chains.contains_key(key) {
            return key.clone();
        }
        self.chains
            .values()
            .find(|chain| {
                chain
                    .segments
                    .iter()
                    .skip(1)
                    .any(|segment| &segment.key == key)
            })
            .map_or_else(|| key.clone(), |chain| chain.anchor.clone())
    }

    pub fn active_segment(&self, anchor: &ThreadKey) -> Option<&SwitchSegment> {
        self.chains.get(anchor)?.segments.last()
    }

    pub fn hidden_segments(&self) -> BTreeSet<ThreadKey> {
        self.chains
            .values()
            .flat_map(|chain| chain.segments.iter().skip(1))
            .map(|segment| segment.key.clone())
            .collect()
    }
}

pub fn prepare_handoff(session: &Session, budget_bytes: usize) -> HandoffPreview {
    if budget_bytes == 0 {
        return HandoffPreview {
            prompt: String::new(),
            bytes: 0,
            clips: 0,
            truncated: false,
        };
    }
    let mut max_bytes = budget_bytes;
    loop {
        let excerpt = handoff::select(session, Budget { max_bytes });
        let prompt = handoff::prompt(&excerpt);
        let bytes = prompt.len();
        if bytes <= budget_bytes {
            return HandoffPreview {
                bytes,
                clips: excerpt.clips.len(),
                truncated: excerpt.truncated,
                prompt,
            };
        }
        // select counts each clip's role and text. The preview also includes separators.
        max_bytes = max_bytes.saturating_sub(bytes - budget_bytes);
    }
}

pub fn wrap_handoff_prompt(handoff_prompt: &str, user_message: &str) -> String {
    if handoff_prompt.is_empty() {
        user_message.to_owned()
    } else {
        format!("{OPEN}\n{handoff_prompt}\n{CLOSE}\n\n{user_message}")
    }
}

pub fn strip_handoff_prompt(text: &str) -> String {
    let Some((_, rest)) = text
        .strip_prefix(OPEN)
        .and_then(|body| body.split_once(CLOSE))
    else {
        return text.to_owned();
    };
    rest.strip_prefix("\n\n")
        .unwrap_or_else(|| rest.trim_start_matches(['\r', '\n']))
        .to_owned()
}

pub fn agent_kind(provider: &str) -> AgentKind {
    match provider {
        "codex" => AgentKind::Codex,
        "claude" => AgentKind::Claude,
        "cursor" => AgentKind::Cursor,
        "grok" => AgentKind::Grok,
        "opencode" => AgentKind::OpenCode,
        "devin" => AgentKind::Devin,
        "deepseek" => AgentKind::DeepSeek,
        "sakana" => AgentKind::Sakana,
        other => AgentKind::Other(other.into()),
    }
}

/// `segments` can include the anchor's persisted descriptor as its first entry.
pub fn compose_session(
    anchor: &Session,
    segments: &[(SwitchSegment, Option<&Session>)],
    pending: Option<&PendingSwitch>,
) -> (Session, Vec<TurnAttribution>) {
    let mut composed = anchor.clone();
    let anchor_key = ThreadKey::of(anchor);
    let anchor_segment = segments
        .first()
        .filter(|(segment, _)| segment.key == anchor_key);
    let mut attributions = Vec::new();
    composed.turns.clear();
    composed.usage = Default::default();
    let mut append = |session: &Session, segment: Option<&SwitchSegment>| {
        let attribution = TurnAttribution {
            provider: segment.map_or_else(
                || session.agent.runtime_name().into(),
                |segment| segment.provider.clone(),
            ),
            model: segment
                .and_then(|segment| segment.model.clone())
                .or_else(|| session.model.model.clone()),
        };
        for mut turn in session.turns.iter().cloned() {
            turn.index = composed.turns.len() as u32;
            for item in &mut turn.items {
                if let TurnItem::UserMessage { text } = item {
                    if text.starts_with(OPEN) {
                        *text = strip_handoff_prompt(text);
                    }
                }
            }
            composed.turns.push(turn);
            attributions.push(attribution.clone());
        }
        composed.usage.add(&session.usage);
        composed
            .pending_approvals
            .clone_from(&session.pending_approvals);
        composed.context.clone_from(&session.context);
        composed.context_updated_at = session.context_updated_at;
        composed.compacting_since = session.compacting_since;
        composed.goal.clone_from(&session.goal);
        composed.updated_at = session.updated_at;
        composed.model.clone_from(&session.model);
    };
    append(anchor, anchor_segment.map(|(segment, _)| segment));
    let following = &segments[usize::from(anchor_segment.is_some())..];
    for (segment, session) in following {
        if let Some(session) = session {
            append(session, Some(segment));
        }
    }
    if let Some((segment, session)) = following.last() {
        composed.agent = agent_kind(&segment.provider);
        if session.is_none() {
            composed.model = crate::session::ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
                provider: None,
            };
        }
        if segment.model.is_some() {
            composed.model.model.clone_from(&segment.model);
        }
    }
    if let Some(pending) = pending {
        composed.agent = agent_kind(&pending.provider);
        composed.model = crate::session::ModelSelection {
            model: pending.model.clone(),
            effort: pending.effort.as_deref().map(|effort| match effort {
                "minimal" => crate::session::ReasoningEffort::Minimal,
                "low" => crate::session::ReasoningEffort::Low,
                "medium" => crate::session::ReasoningEffort::Medium,
                "high" => crate::session::ReasoningEffort::High,
                "xhigh" => crate::session::ReasoningEffort::XHigh,
                other => crate::session::ReasoningEffort::Other(other.into()),
            }),
            service_tier: None,
            provider: None,
        };
    }
    (composed, attributions)
}

#[cfg(test)]
mod tests {
    #[test]
    fn provider_switch_corrupt_store_cannot_overwrite_the_original() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".hisyocode");
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("provider_switches.json");
        let corrupt = b"{invalid";
        fs::write(&path, corrupt).unwrap();

        let store = load(home.path());
        assert!(store.chains.is_empty());
        assert!(save(home.path(), &store.clone()).is_err());
        assert_eq!(fs::read(path).unwrap(), corrupt);
    }

    use super::*;
    use crate::session::{ModelSelection, SessionId, TurnStatus};

    fn session(id: &str, agent: AgentKind, items: Vec<TurnItem>) -> Session {
        let mut session = crate::event_replay::session_from_events(id, None, &[]);
        session.id = SessionId(id.into());
        session.agent = agent;
        session.model = ModelSelection {
            model: Some(format!("{id}-model")),
            effort: None,
            provider: None,
            service_tier: None,
        };
        session.turns.push(crate::session::Turn {
            index: 91,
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
        session
    }

    fn segment(session: &Session) -> SwitchSegment {
        SwitchSegment {
            key: ThreadKey::of(session),
            provider: session.agent.runtime_name().into(),
            model: None,
            started_at: None,
        }
    }

    fn pending(provider: &str) -> PendingSwitch {
        PendingSwitch {
            provider: provider.into(),
            model: Some("next".into()),
            effort: Some("high".into()),
            budget_bytes: 4096,
            handoff_prompt: "user:\n質問".into(),
            handoff_bytes: 12,
            handoff_clips: 1,
            truncated: true,
        }
    }

    #[test]
    fn store_round_trips_pending_and_resolves_segments() {
        let home = tempfile::tempdir().unwrap();
        assert_eq!(load(home.path()), ProviderSwitchStore::default());
        let anchor = segment(&session("base", AgentKind::Codex, vec![]));
        let second = segment(&session("next", AgentKind::Claude, vec![]));
        let third = segment(&session("again", AgentKind::Codex, vec![]));
        let mut store = ProviderSwitchStore::default();
        store.chains.insert(
            anchor.key.clone(),
            SwitchChain {
                anchor: anchor.key.clone(),
                segments: vec![anchor.clone(), second.clone(), third.clone()],
                pending: Some(pending("opencode")),
            },
        );
        save(home.path(), &store).unwrap();
        let restored = load(home.path());
        assert_eq!(restored, store);
        assert_eq!(restored.resolve_anchor(&second.key), anchor.key);
        assert_eq!(restored.resolve_anchor(&third.key), anchor.key);
        assert_eq!(restored.active_segment(&anchor.key), Some(&third));
        assert_eq!(
            restored.hidden_segments(),
            BTreeSet::from([second.key, third.key])
        );
        store.chains.get_mut(&anchor.key).unwrap().pending = None;
        save(home.path(), &store).unwrap();
        assert_eq!(load(home.path()), store);
    }

    #[test]
    fn budgets_apply_to_the_rendered_prompt_and_preserve_utf8() {
        let history = session(
            "base",
            AgentKind::Codex,
            vec![
                TurnItem::UserMessage {
                    text: "古".repeat(2000),
                },
                TurnItem::AssistantMessage {
                    text: "返".repeat(2000),
                },
                TurnItem::UserMessage {
                    text: "新しい質問".into(),
                },
            ],
        );
        let none = prepare_handoff(&history, 0);
        assert_eq!(
            (none.prompt.as_str(), none.bytes, none.clips, none.truncated),
            ("", 0, 0, false)
        );
        for budget in [4096, 8192, 16384] {
            let preview = prepare_handoff(&history, budget);
            assert_eq!(preview.bytes, preview.prompt.len());
            assert!(preview.bytes <= budget);
            assert!(preview.prompt.ends_with("新しい質問"));
            assert_eq!(preview.truncated, budget < 16384);
        }
        assert_eq!(prepare_handoff(&history, 16384).clips, 3);
    }

    #[test]
    fn wrapper_round_trip_preserves_user_text() {
        let user = "  続き\n";
        let wrapped = wrap_handoff_prompt("履歴", user);
        assert_eq!(
            wrapped,
            "<hisyocode_handoff>\n履歴\n</hisyocode_handoff>\n\n  続き\n"
        );
        assert_eq!(strip_handoff_prompt(&wrapped), user);
        assert_eq!(strip_handoff_prompt(&wrap_handoff_prompt("", user)), user);
        assert_eq!(
            strip_handoff_prompt("本文 <hisyocode_handoff>タグ"),
            "本文 <hisyocode_handoff>タグ"
        );
        assert_eq!(
            strip_handoff_prompt("<hisyocode_handoff>"),
            "<hisyocode_handoff>"
        );
    }

    #[test]
    fn composition_uses_latest_state_and_keeps_each_turns_attribution() {
        let mut anchor = session(
            "base",
            AgentKind::Codex,
            vec![TurnItem::UserMessage {
                text: "質問".into(),
            }],
        );
        anchor.usage.input = 30;
        anchor.updated_at = Some(2);
        let mut next = session(
            "next",
            AgentKind::Claude,
            vec![TurnItem::UserMessage {
                text: wrap_handoff_prompt("質問", "続き"),
            }],
        );
        next.usage.input = 40;
        next.usage.output = 5;
        next.updated_at = Some(9);
        next.context_updated_at = Some(8);
        next.goal = Some(crate::session::ThreadGoal::active("調べる".into()));
        let mut descriptor = segment(&next);
        descriptor.model = Some("selected-model".into());
        let missing = segment(&session("missing", AgentKind::OpenCode, vec![]));
        let (combined, attribution) = compose_session(
            &anchor,
            &[(descriptor.clone(), Some(&next)), (missing, None)],
            None,
        );
        assert_eq!(combined.id, anchor.id);
        assert_eq!(combined.agent, AgentKind::OpenCode);
        assert_eq!(
            combined
                .turns
                .iter()
                .map(|turn| turn.index)
                .collect::<Vec<_>>(),
            [0, 1]
        );
        assert_eq!(
            combined.turns[1].items,
            [TurnItem::UserMessage {
                text: "続き".into()
            }]
        );
        assert_eq!((combined.usage.input, combined.usage.output), (70, 5));
        assert_eq!(combined.updated_at, next.updated_at);
        assert_eq!(combined.context_updated_at, next.context_updated_at);
        assert_eq!(combined.goal, next.goal);
        assert_eq!(
            attribution,
            [
                TurnAttribution {
                    provider: "codex".into(),
                    model: Some("base-model".into())
                },
                TurnAttribution {
                    provider: "claude".into(),
                    model: Some("selected-model".into())
                },
            ]
        );
        let returning = pending("codex");
        let (combined, _) = compose_session(
            &anchor,
            &[(segment(&anchor), Some(&anchor)), (descriptor, Some(&next))],
            Some(&returning),
        );
        assert_eq!(combined.agent, AgentKind::Codex);
        assert_eq!(combined.model.model, returning.model);
        assert_eq!(
            combined.model.effort,
            Some(crate::session::ReasoningEffort::High)
        );
        let handoff = prepare_handoff(&combined, 4096);
        assert_eq!(handoff.prompt, "user:\n質問\n\nuser:\n続き");
    }
}
