//! 選択中スレッド内の検索。

use hisyocode_core::search::{hits_in_session, snippet, Query, SessionHit, Term};
use hisyocode_core::session::{Session, TurnItem};
use hisyocode_core::threads::ThreadKey;

use crate::transcript_cache::MarkdownCache;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FindBar {
    pub open: bool,
    pub query: String,
    pub hits: Vec<SessionHit>,
    pub index: usize,
}

impl FindBar {
    pub fn open(&mut self, session: Option<&Session>) {
        self.open = true;
        self.refresh(session);
    }

    pub fn close(&mut self) {
        self.open = false;
    }

    pub fn insert(&mut self, text: &str, session: Option<&Session>) {
        let mut query = self.query.clone();
        query.push_str(text);
        self.set_query(query, session);
    }

    pub fn set_query(&mut self, query: String, session: Option<&Session>) {
        self.query = query;
        self.index = 0;
        self.refresh(session);
    }

    pub fn backspace(&mut self, session: Option<&Session>) {
        self.query.pop();
        self.index = 0;
        self.refresh(session);
    }

    pub fn refresh(&mut self, session: Option<&Session>) {
        self.refresh_with_cache(session, None);
    }

    pub(crate) fn refresh_with_cache(
        &mut self, session: Option<&Session>, cache: Option<&MarkdownCache>,
    ) {
        self.refresh_with_archived(session, cache, Vec::new());
    }

    pub(crate) fn refresh_with_archived(
        &mut self, session: Option<&Session>, cache: Option<&MarkdownCache>, archived: Vec<SessionHit>,
    ) {
        let query = Query::parse(&self.query);
        self.hits = match session {
            Some(session) if !query.terms.is_empty() => hits_in_session(session, &query),
            _ => Vec::new(),
        };
        if let Some((session, cache)) = session.zip(cache).filter(|_| !query.terms.is_empty()) {
            let thread = ThreadKey::of(session);
            for turn in &session.turns {
                for (item, entry) in turn.items.iter().enumerate() {
                    let (TurnItem::AssistantMessage { text } | TurnItem::UserMessage { text }) = entry else {
                        continue;
                    };
                    let key = (turn.index, item);
                    let Some(display) = cache.display_text(&thread, key, text) else { continue };
                    let lower = display.to_lowercase();
                    if query.terms.iter().all(|term| match term {
                        Term::Word(term) | Term::Phrase(term) => lower.contains(term),
                    }) {
                        let hit = SessionHit { turn: turn.index, item, snippet: snippet(display, &query, 80) };
                        if let Some(existing) = self.hits.iter_mut().find(|hit| (hit.turn, hit.item) == key) {
                            *existing = hit;
                        } else {
                            self.hits.push(hit);
                        }
                    }
                }
            }
        }
        self.hits.extend(archived);
        self.hits.sort_by_key(|hit| (hit.turn, hit.item));
        if self.hits.is_empty() {
            self.index = 0;
        } else if self.index >= self.hits.len() {
            self.index = self.hits.len() - 1;
        }
    }

    pub fn next(&mut self) {
        if !self.hits.is_empty() {
            self.index = (self.index + 1) % self.hits.len();
        }
    }

    pub fn prev(&mut self) {
        if !self.hits.is_empty() {
            self.index = (self.index + self.hits.len() - 1) % self.hits.len();
        }
    }

    pub fn current(&self) -> Option<&SessionHit> {
        self.hits.get(self.index)
    }

    pub fn status(&self) -> String {
        if self.query.trim().is_empty() {
            "スレッド内を検索".into()
        } else if self.hits.is_empty() {
            "0 件".into()
        } else {
            format!("{} / {}", self.index + 1, self.hits.len())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::{
        AgentKind, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnItem, TurnStatus,
    };

    fn session() -> Session {
        Session {
            id: SessionId("sess-find".into()),
            agent: AgentKind::Claude,
            title: Some("README".into()),
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
            },
            turns: vec![Turn {
                index: 0,
                status: TurnStatus::Completed,
                started_at: None,
                completed_at: None,
                items: vec![
                    TurnItem::UserMessage {
                        text: "README のセットアップ手順を更新".into(),
                    },
                    TurnItem::AssistantMessage {
                        text: "ミドルウェアを追加".into(),
                    },
                ],
                usage: None,
                tool_updates: Default::default(),
                reported_usage: Vec::new(),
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
            context_updated_at: None,
            started_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn searches_displayed_markdown_and_short_file_labels() {
        let mut session = session();
        let source = "a **bold** word in [source](file:///project/a.rs#L42)";
        session.turns[0].items.push(TurnItem::AssistantMessage { text: source.into() });
        let mut cache = MarkdownCache::default();
        let mut frame = cache.begin(ThreadKey::of(&session));
        cache.document(&mut frame, (0, 2), source).unwrap();

        let mut bar = FindBar::default();
        for query in [r#""a bold word""#, "a.rs:42"] {
            bar.query = query.into();
            bar.refresh_with_cache(Some(&session), Some(&cache));
            let hit = bar.current().unwrap();
            assert_eq!(hit.item, 2);
            assert!(hit.snippet.contains("a bold word in a.rs:42"));
        }
    }

    #[test]
    fn open_types_and_walks_hits() {
        let session = session();
        let mut bar = FindBar::default();
        bar.open(Some(&session));
        assert!(bar.open);
        assert_eq!(bar.status(), "スレッド内を検索");
        bar.insert("ミドルウェア", Some(&session));
        assert_eq!(bar.hits.len(), 1);
        assert_eq!(bar.status(), "1 / 1");
        bar.next();
        assert_eq!(bar.index, 0);
        bar.insert("zzz", Some(&session));
        assert!(bar.hits.is_empty());
        assert_eq!(bar.status(), "0 件");
        bar.close();
        assert!(!bar.open);
    }
}
