use std::{
    cell::{OnceCell, RefCell},
    collections::HashMap,
    sync::Arc,
};

use gpui::{App, Context, SharedString};
use hisyocode_core::threads::ThreadKey;

use crate::{
    root::RootView,
    transcript_markdown::{self, Document},
};

type MessageKey = (u32, usize);
pub(crate) type SearchText = HashMap<MessageKey, Arc<Message>>;

pub(crate) struct Message {
    pub source: Arc<str>,
    pub document: Document,
}

struct Deferred {
    key: MessageKey,
    source: Arc<str>,
    previous: Option<Arc<Message>>,
}

#[derive(Default)]
pub(crate) struct MarkdownCache {
    thread: Option<ThreadKey>,
    generation: u64,
    models: Arc<SearchText>,
    busy: bool,
    mono: OnceCell<SharedString>,
}

#[derive(Default)]
pub(crate) struct Frame {
    bytes: usize,
    parses: usize,
    changed: bool,
    deferred: Vec<Deferred>,
}

impl MarkdownCache {
    pub(crate) fn monospace(&self, cx: &App) -> SharedString {
        self.mono
            .get_or_init(|| {
                let preferred = if cfg!(target_os = "windows") {
                    &["Consolas", "Cascadia Mono", "Courier New"][..]
                } else if cfg!(target_os = "macos") {
                    &["Menlo", "Monaco"][..]
                } else {
                    &[
                        "DejaVu Sans Mono",
                        "Liberation Mono",
                        "Noto Sans Mono",
                        "Noto Mono",
                    ][..]
                };
                let installed = cx.text_system().all_font_names();
                preferred
                    .iter()
                    .copied()
                    .find(|family| installed.iter().any(|name| name == family))
                    .unwrap_or_else(crate::theme::font_mono)
                    .into()
            })
            .clone()
    }

    pub(crate) fn begin(&mut self, thread: ThreadKey) -> Frame {
        if self.thread.as_ref() != Some(&thread) {
            self.thread = Some(thread);
            self.generation += 1;
            self.models = Arc::default();
            // At most one background batch even when switching threads during a parse.
        }
        Frame {
            bytes: 12 * 1024,
            parses: 32,
            changed: false,
            deferred: Vec::new(),
        }
    }

    pub(crate) fn retain_turns(&mut self, keep: impl Fn(u32) -> bool) {
        if self.models.keys().any(|&(turn, _)| !keep(turn)) {
            self.generation += 1;
            Arc::make_mut(&mut self.models).retain(|&(turn, _), _| keep(turn));
        }
    }

    pub(crate) fn search_text(&self, thread: &ThreadKey) -> Option<Arc<SearchText>> {
        (self.thread.as_ref() == Some(thread)).then(|| self.models.clone())
    }

    #[cfg(test)]
    pub(crate) fn display_text(&self, thread: &ThreadKey, key: MessageKey, source: &str) -> Option<&str> {
        (self.thread.as_ref() == Some(thread)).then(|| Self::search_display_text(&self.models, key, source)).flatten()
    }

    pub(crate) fn search_display_text<'a>(models: &'a SearchText, key: MessageKey, source: &str) -> Option<&'a str> {
        let model = models.get(&key)?;
        (*model.source == *source).then_some(&model.document.plain)
    }

    /// 仮想リストの行高さ無効化判定向けに、キャッシュ済み原文長だけを O(1) で返す。
    pub(crate) fn cached_source_len(&self, thread: &ThreadKey, key: MessageKey) -> Option<usize> {
        if self.thread.as_ref() != Some(thread) {
            return None;
        }
        self.models.get(&key).map(|model| model.source.len())
    }

    pub(crate) fn document(
        &mut self,
        frame: &mut Frame,
        key: MessageKey,
        source: &str,
    ) -> Option<Arc<Message>> {
        let current = self.models.get(&key);
        if let Some(model) = current.filter(|model| *model.source == *source) {
            return Some(model.clone());
        }
        if source.len() <= frame.bytes && frame.parses > 0 {
            frame.bytes -= source.len();
            frame.parses -= 1;
            frame.changed = true;
            let message = build(source.into());
            Arc::make_mut(&mut self.models).insert(key, message.clone());
            return Some(message);
        }
        if !self.busy && frame.deferred.len() < 8 {
            frame.deferred.push(Deferred {
                key,
                source: source.into(),
                previous: current.cloned(),
            });
        }
        current.cloned()
    }

    pub(crate) fn finish(
        cache: &RefCell<Self>,
        frame: Frame,
        finding: bool,
        cx: &mut Context<RootView>,
    ) {
        if frame.changed && finding {
            let root = cx.entity().downgrade();
            cx.defer(move |cx| {
                let _ = root.update(cx, |root, cx| {
                    if root.find.open {
                        root.refresh_find();
                        cx.notify();
                    }
                });
            });
        }
        if frame.deferred.is_empty() {
            return;
        }
        let mut cache = cache.borrow_mut();
        cache.busy = true;
        let generation = cache.generation;
        let job = cx.background_executor().spawn(async move {
            frame
                .deferred
                .into_iter()
                .map(|entry| (entry.key, build(entry.source), entry.previous))
                .collect::<Vec<_>>()
        });
        cx.spawn(async move |root, cx| {
            let completed = job.await;
            let _ = root.update(cx, |root, cx| {
                let cache = root.markdown_cache.get_mut();
                cache.busy = false;
                if generation == cache.generation {
                    for (key, message, previous) in completed {
                        let current = cache.models.get(&key);
                        let unchanged = match (previous.as_ref(), current) {
                            (Some(previous), Some(current)) => Arc::ptr_eq(previous, current),
                            (None, None) => true,
                            _ => false,
                        };
                        if unchanged {
                            Arc::make_mut(&mut cache.models).insert(key, message);
                        }
                    }
                }
                if root.find.open {
                    root.refresh_find();
                }
                cx.notify();
            });
        })
        .detach();
    }
}

pub(crate) fn build(source: Arc<str>) -> Arc<Message> {
    let _span = crate::ui_diagnostics::span("markdown.parse");
    let document = transcript_markdown::parse(&source);
    Arc::new(Message { source, document })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unchanged_messages_reuse_models_and_large_updates_defer() {
        let mut cache = MarkdownCache::default();
        let mut frame = cache.begin(ThreadKey("a".into()));
        let first = cache.document(&mut frame, (1, 0), "**first**").unwrap();
        let growing = cache.document(&mut frame, (1, 1), "short").unwrap();
        let mut frame = cache.begin(ThreadKey("a".into()));
        assert!(Arc::ptr_eq(
            &first,
            &cache.document(&mut frame, (1, 0), "**first**").unwrap()
        ));
        let long = "streaming ".repeat(2000);
        assert!(Arc::ptr_eq(
            &growing,
            &cache.document(&mut frame, (1, 1), &long).unwrap()
        ));
        assert_eq!(frame.deferred.len(), 1);
        assert_eq!(frame.deferred[0].key, (1, 1));
        let mut frame = cache.begin(ThreadKey("b".into()));
        assert!(cache.document(&mut frame, (1, 1), &long).is_none());
    }
}
