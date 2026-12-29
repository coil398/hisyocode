//! 選択中スレッド内の検索。

use std::{collections::BTreeMap, sync::Arc, time::Duration};

use gpui::Context;
use hisyocode_core::search::{hits_in_session, snippet, Query, SessionHit, Term};
use hisyocode_core::session::{Session, TurnItem};
use hisyocode_core::threads::ThreadKey;

use crate::root::{RootView, TranscriptRevision};
use crate::transcript::cache::{MarkdownCache, SearchText};

#[derive(Default)]
pub struct FindBar {
    pub open: bool,
    pub query: String,
    pub hits: Vec<SessionHit>,
    pub index: usize,
    generation: u64,
    dirty: bool,
    debounce: bool,
    target: Option<(ThreadKey, TranscriptRevision)>,
    source: Option<Arc<Session>>,
    job: Option<gpui::Task<()>>,
}

impl FindBar {
    pub fn close(&mut self) {
        self.open = false;
        self.job = None;
        self.source = None;
    }

    fn invalidate(&mut self, clear: bool) {
        self.generation += 1;
        self.job = None;
        self.dirty = self.open && !self.query.trim().is_empty();
        if clear || !self.dirty {
            self.hits.clear();
            self.index = 0;
        }
    }

    fn apply(&mut self, generation: u64, hits: Vec<SessionHit>) -> Vec<SessionHit> {
        if !self.open || self.generation != generation {
            return hits;
        }
        self.index = self.current()
            .and_then(|current| hits.binary_search_by_key(&(current.turn, current.item), |hit| (hit.turn, hit.item)).ok())
            .unwrap_or_else(|| self.index.min(hits.len().saturating_sub(1)));
        std::mem::replace(&mut self.hits, hits)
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
        if self.hits.is_empty() {
            String::new()
        } else {
            format!("{} / {}", self.index + 1, self.hits.len())
        }
    }
}

impl RootView {
    pub(crate) fn refresh_find(&mut self) {
        let target = self.find.open.then(|| self.transcript_target()).flatten();
        let clear = self.find.target.as_ref().map(|(key, _)| key) != target.as_ref().map(|(key, _)| key);
        if self.find.target != target {
            self.find.source = None;
        }
        self.find.target = target;
        self.find.invalidate(clear);
    }

    pub(crate) fn set_find_query(&mut self, query: String) {
        self.find.query = query;
        self.find.index = 0;
        self.find.debounce = true;
        self.find.invalidate(true);
    }

    pub(crate) fn sync_find(&mut self, cx: &mut Context<Self>) {
        if self.find.open && self.find.target != self.transcript_target() {
            self.refresh_find();
        }
        if !std::mem::take(&mut self.find.dirty) || !self.find.open {
            return;
        }
        let generation = self.find.generation;
        let debounce = self.find.debounce;
        let target = self.find.target.clone();
        self.find.job = Some(cx.spawn(async move |root, cx| {
            if debounce {
                cx.background_executor().timer(Duration::from_millis(40)).await;
            }
            let Ok(Some((session, display, query, archived))) = root.update(cx, |root, _| {
                if !root.find.open || root.find.generation != generation || root.transcript_target() != target {
                    return None;
                }
                root.find.debounce = false;
                if root.find.source.is_none() {
                    root.find.source = root.transcript_snapshot();
                }
                let session = root.find.source.clone()?;
                let display = root.markdown_cache.borrow().search_text(&ThreadKey::of(&session));
                let archived = root.archived_find_hits();
                Some((session, display, root.find.query.clone(), archived))
            }) else { return };
            let hits = cx.background_executor().spawn(async move {
                search(&session, display.as_deref(), &query, &archived)
            }).await;
            let _ = root.update(cx, |root, cx| {
                if !root.find.open || root.find.generation != generation {
                    return;
                }
                if root.transcript_target() == target {
                    let previous = root.find.apply(generation, hits);
                    root.find.job = None;
                    if !previous.is_empty() {
                        cx.background_executor().spawn(async move { drop(previous); }).detach();
                    }
                } else {
                    root.refresh_find();
                }
                cx.notify();
            });
        }));
    }
}

fn search(session: &Session, display: Option<&SearchText>, raw: &str, archived: &[SessionHit]) -> Vec<SessionHit> {
    let _span = hisyocode_core::dlog::slow("transcript.find");
    let query = Query::parse(raw);
    if query.terms.is_empty() {
        return Vec::new();
    }
    let mut hits: BTreeMap<_, _> = hits_in_session(session, &query).into_iter()
        .map(|hit| ((hit.turn, hit.item), hit)).collect();
    if let Some(display) = display {
        for turn in &session.turns {
            for (item, entry) in turn.items.iter().enumerate() {
                let (TurnItem::AssistantMessage { text } | TurnItem::UserMessage { text }) = entry else {
                    continue;
                };
                let key = (turn.index, item);
                let Some(display) = MarkdownCache::search_display_text(display, key, text) else { continue };
                let lower = display.to_lowercase();
                if query.terms.iter().all(|term| match term {
                    Term::Word(term) | Term::Phrase(term) => lower.contains(term),
                }) {
                    hits.insert(key, SessionHit { turn: turn.index, item, snippet: snippet(display, &query, 80) });
                }
            }
        }
    }
    let mut hits: Vec<_> = hits.into_values().collect();
    hits.extend_from_slice(archived);
    hits.sort_by_key(|hit| (hit.turn, hit.item));
    hits
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext;
    use hisyocode_core::session::{
        AgentKind, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnItem, TurnStatus,
    };

    fn session() -> Session {
        Session {
            id: SessionId("sess-find".into()),
            agent: AgentKind::Claude,
            title: Some("README".into()),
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
                user_message_sends: Default::default(), user_message_texts: Default::default(),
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

    #[gpui::test]
    fn find_debounces_edits_and_rejects_results_from_the_previous_thread(cx: &mut gpui::TestAppContext) {
        let first = session();
        let mut second = session();
        second.id.0 = "second".into();
        second.turns[0].items.reverse();
        let second_key = ThreadKey::of(&second);
        let clock = cx.executor();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![first, second]);
            root.list.select(0);
            root.dispatch("find.open").unwrap();
            root
        });
        view.update(cx, |root, cx| {
            root.set_find_query("README".into());
            root.sync_find(cx);
        });
        cx.run_until_parked();
        let old_generation = view.update(cx, |root, cx| {
            let old = root.find.generation;
            root.set_find_query("ミドルウェア".into());
            root.select_key(&second_key);
            root.sync_find(cx);
            assert!(root.find.current().is_none());
            old
        });
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        view.update(cx, |root, _| {
            assert_eq!(root.find.current().unwrap().item, 0);
            let rejected = root.find.apply(old_generation, vec![SessionHit {
                turn: 0, item: 1, snippet: "old result".into(),
            }]);
            assert_eq!(rejected[0].snippet, "old result");
            assert_eq!(root.find.current().unwrap().item, 0);
        });
    }

    #[gpui::test]
    fn find_input_timing_with_long_history(cx: &mut gpui::TestAppContext) {
        use std::time::Instant;

        let mut session = session();
        session.turns[0].items = (0..20_000).map(|index| TurnItem::AssistantMessage {
            text: format!("fragment {index:05} {}", "本文とコードの説明 ".repeat(8)),
        }).collect();
        let lines = 20_000;
        let queries: Vec<_> = (0..31).map(|index| format!("fragment {index:05}")).collect();
        let mut before = Vec::new();
        for query in &queries {
            let started = Instant::now();
            assert_eq!(hits_in_session(&session, &Query::parse(query)).len(), 1);
            before.push(started.elapsed());
        }
        let clock = cx.executor();
        let view = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![session.clone()]);
            root.list.select(0);
            root.list.set_detail(session);
            root.dispatch("find.open").unwrap();
            root
        });
        let mut after = Vec::new();
        for query in queries {
            view.update(cx, |root, cx| {
                let started = Instant::now();
                root.set_find_query(query);
                root.sync_find(cx);
                assert!(root.find.current().is_none());
                after.push(started.elapsed());
            });
        }
        cx.run_until_parked();
        clock.advance_clock(Duration::from_millis(40));
        cx.run_until_parked();
        view.update(cx, |root, _| {
            assert_eq!(root.find.hits.len(), 1);
            assert_eq!(root.find.current().unwrap().item, 30);
        });
        before.sort_unstable();
        after.sort_unstable();
        eprintln!("find foreground items={lines} n=31 sync_p50={:?} sync_p95={:?} queued_p50={:?} queued_p95={:?}",
            before[15], before[29], after[15], after[29]);
    }

    #[test]
    fn searches_displayed_markdown_and_short_file_labels() {
        let mut session = session();
        let source = "a **bold** word in [source](file:///project/a.rs#L42)";
        session.turns[0].items.push(TurnItem::AssistantMessage { text: source.into() });
        let mut cache = MarkdownCache::default();
        cache.begin(ThreadKey::of(&session));
        cache.prepare_for_test((0, 2), source);

        let mut bar = FindBar::default();
        for query in [r#""a bold word""#, "a.rs:42"] {
            bar.query = query.into();
            bar.open = true;
            let display = cache.search_text(&ThreadKey::of(&session));
            let hits = search(&session, display.as_deref(), &bar.query, &[]);
            bar.apply(bar.generation, hits);
            let hit = bar.current().unwrap();
            assert_eq!(hit.item, 2);
            assert!(hit.snippet.contains("a bold word in a.rs:42"));
        }
    }

    #[test]
    fn open_types_and_walks_hits() {
        let session = session();
        let mut bar = FindBar { open: true, ..Default::default() };
        assert!(bar.open);
        assert_eq!(bar.status(), "");
        bar.query = "ミドルウェア".into();
        let hits = search(&session, None, &bar.query, &[]);
        bar.apply(bar.generation, hits);
        assert_eq!(bar.hits.len(), 1);
        assert_eq!(bar.status(), "1 / 1");
        bar.next();
        assert_eq!(bar.index, 0);
        bar.query.push_str("zzz");
        bar.invalidate(true);
        let hits = search(&session, None, &bar.query, &[]);
        bar.apply(bar.generation, hits);
        assert!(bar.hits.is_empty());
        assert_eq!(bar.status(), "");
        bar.close();
        assert!(!bar.open);
    }
}
