use std::{
    cell::{OnceCell, RefCell},
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
};

use gpui::{App, Context, SharedString};
use hisyocode_core::threads::ThreadKey;

use crate::{
    root::RootView,
    session_list::{AttachmentContext, PreparedAttachment},
    transcript::markdown::{self as transcript_markdown, Document},
};

type MessageKey = (u32, usize);
pub(crate) type SearchText = HashMap<MessageKey, Arc<Message>>;
const CACHE_ROWS: usize = 256;

pub(crate) struct Message {
    pub source: Arc<str>,
    pub document: Document,
    pub short: bool,
    pub previews: Vec<hisyocode_core::session::conversation_preview::Preview>,
    pub system_note: Option<(String, String)>,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key {
    Message(MessageKey),
    Attachments(MessageKey),
}

impl Key {
    fn turn(self) -> u32 {
        match self {
            Self::Message((turn, _)) | Self::Attachments((turn, _)) => turn,
        }
    }
}

#[derive(PartialEq, Eq)]
enum Input {
    Message { source: Arc<str>, claude_user: bool },
    Attachments { context: AttachmentContext, paths: Vec<PathBuf>, text: Option<Arc<str>> },
}

impl Input {
    fn prepare(&self) -> Prepared {
        match self {
            Self::Message { source, claude_user } => Prepared::Message(prepare_message(source.clone(), *claude_user)),
            Self::Attachments { context, paths, text } => {
                let mut paths = paths.clone();
                if let Some(text) = text {
                    crate::session_list::append_text_attachments(&mut paths, text);
                }
                Prepared::Attachments(context.prepare(&paths))
            }
        }
    }
}

#[derive(Clone)]
enum Prepared {
    Message(Arc<Message>),
    Attachments(Arc<[PreparedAttachment]>),
}

impl Prepared {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Message(a), Self::Message(b)) => Arc::ptr_eq(a, b),
            (Self::Attachments(a), Self::Attachments(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }
}

struct Entry {
    requested: Arc<Input>,
    ready: Option<(u64, Prepared)>,
    used: u64,
    /// Rows of the loaded history window stay ready while it is resident.
    loaded: bool,
}

/// Content prepared in the background for every row of a history window.
#[derive(Default)]
pub(crate) struct PreparedRows(HashMap<Key, (Arc<Input>, Prepared)>);

impl PreparedRows {
    fn insert(&mut self, previous: Option<&Self>, key: Key, input: Input) -> Arc<Input> {
        let (input, prepared) = previous.and_then(|rows| rows.0.get(&key))
            .filter(|(old, _)| **old == input).cloned()
            .unwrap_or_else(|| {
                let prepared = input.prepare();
                (Arc::new(input), prepared)
            });
        self.0.insert(key, (input.clone(), prepared));
        input
    }

    pub(crate) fn message(&mut self, previous: Option<&Self>, key: MessageKey, text: &str, claude_user: bool) -> Arc<str> {
        let input = self.insert(previous, Key::Message(key), Input::Message { source: text.into(), claude_user });
        let Input::Message { source, .. } = input.as_ref() else { unreachable!("message input") };
        source.clone()
    }

    pub(crate) fn messages(&self) -> impl Iterator<Item = (MessageKey, &Message)> {
        self.0.iter().filter_map(|(key, (_, prepared))| match (key, prepared) {
            (Key::Message(key), Prepared::Message(message)) => Some((*key, message.as_ref())),
            _ => None,
        })
    }

    pub(crate) fn attachments(
        &mut self, previous: Option<&Self>, key: MessageKey, context: AttachmentContext, paths: Vec<PathBuf>, text: Option<Arc<str>>,
    ) {
        self.insert(previous, Key::Attachments(key), Input::Attachments { context, paths, text });
    }
}

#[derive(Default)]
pub(crate) struct MarkdownCache {
    thread: Option<ThreadKey>,
    generation: u64,
    version: u64,
    use_seq: u64,
    entries: HashMap<Key, Entry>,
    models: Arc<SearchText>,
    queued: HashMap<Key, Arc<Input>>,
    scheduled: bool,
    busy: bool,
    mono: OnceCell<SharedString>,
    pub(crate) copied_code: Option<(crate::root::TextRegion, usize, std::time::Instant)>,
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

    pub(crate) fn begin(&mut self, thread: ThreadKey) {
        if self.thread.as_ref() != Some(&thread) {
            self.thread = Some(thread);
            self.generation += 1;
            self.entries = HashMap::new();
            self.queued = HashMap::new();
            self.models = Arc::default();
        }
    }

    /// Show a history window whose rows are already prepared.
    pub(crate) fn load(&mut self, thread: &ThreadKey, rows: &PreparedRows) {
        self.begin(thread.clone());
        for entry in self.entries.values_mut() {
            entry.loaded = false;
        }
        let models = Arc::make_mut(&mut self.models);
        for (&key, (input, prepared)) in &rows.0 {
            self.queued.remove(&key);
            let entry = self.entries.entry(key).or_insert_with(||
                Entry { requested: input.clone(), ready: None, used: 0, loaded: true });
            entry.loaded = true;
            if !Arc::ptr_eq(&entry.requested, input) && entry.requested != *input {
                entry.requested = input.clone();
            }
            if entry.ready.as_ref().is_none_or(|(_, ready)| !ready.same(prepared)) {
                self.version += 1;
                entry.ready = Some((self.version, prepared.clone()));
                if let (Key::Message(key), Prepared::Message(model)) = (key, prepared) {
                    models.insert(key, model.clone());
                }
            }
        }
    }

    pub(crate) fn trim(&mut self, limit: usize) -> usize {
        let excess = self.entries.values().filter(|entry| !entry.loaded).count().saturating_sub(limit);
        if excess == 0 {
            return 0;
        }
        let mut oldest: Vec<_> = self.entries.iter().filter(|(_, entry)| !entry.loaded).map(|(&key, entry)| (entry.used, key)).collect();
        oldest.sort_unstable_by_key(|&(used, _)| used);
        let models = Arc::make_mut(&mut self.models);
        for (_, key) in oldest.into_iter().take(excess) {
            self.entries.remove(&key);
            self.queued.remove(&key);
            if let Key::Message(key) = key {
                models.remove(&key);
            }
        }
        self.entries.shrink_to_fit();
        self.queued.shrink_to_fit();
        models.shrink_to_fit();
        excess
    }

    pub(crate) fn retain_turns(&mut self, keep: impl Fn(u32) -> bool) {
        self.entries.retain(|key, _| keep(key.turn()));
        self.queued.retain(|key, _| keep(key.turn()));
        if self.models.keys().any(|&(turn, _)| !keep(turn)) {
            Arc::make_mut(&mut self.models).retain(|&(turn, _), _| keep(turn));
        }
    }

    pub(crate) fn search_text(&self, thread: &ThreadKey) -> Option<Arc<SearchText>> {
        (self.thread.as_ref() == Some(thread)).then(|| self.models.clone())
    }

    pub(crate) fn search_display_text<'a>(models: &'a SearchText, key: MessageKey, source: &str) -> Option<&'a str> {
        let model = models.get(&key)?;
        (*model.source == *source).then_some(&model.document.plain)
    }

    #[cfg(test)]
    pub(crate) fn display_text(
        &self,
        thread: &ThreadKey,
        key: MessageKey,
        source: &str,
    ) -> Option<&str> {
        (self.thread.as_ref() == Some(thread))
            .then(|| Self::search_display_text(&self.models, key, source))
            .flatten()
    }

    fn ready(&self, thread: &ThreadKey, key: Key) -> Option<&(u64, Prepared)> {
        if self.thread.as_ref() != Some(thread) {
            return None;
        }
        self.entries.get(&key)?.ready.as_ref()
    }

    pub(crate) fn row_versions(&self, thread: &ThreadKey, key: MessageKey) -> (Option<u64>, Option<u64>) {
        (self.ready(thread, Key::Message(key)).map(|(version, _)| *version),
         self.ready(thread, Key::Attachments(key)).map(|(version, _)| *version))
    }

    /// Move a pending bubble's prepared content to the row that confirmed it.
    pub(crate) fn confirm(&mut self, pending: usize, row: MessageKey) {
        for (from, to) in [
            (Key::Message((u32::MAX, pending)), Key::Message(row)),
            (Key::Attachments((u32::MAX, pending)), Key::Attachments(row)),
        ] {
            self.queued.remove(&from);
            // The new row requests content that is still being prepared.
            if let Some(entry) = self.entries.remove(&from).filter(|entry| entry.ready.is_some()) {
                self.entries.entry(to).or_insert(entry);
            }
        }
        let models = Arc::make_mut(&mut self.models);
        if let Some(model) = models.remove(&(u32::MAX, pending)) {
            models.entry(row).or_insert(model);
        }
    }

    fn request(
        &mut self, key: Key, matches: impl FnOnce(&Input) -> bool, make: impl FnOnce() -> Input,
    ) -> Option<&Prepared> {
        self.use_seq += 1;
        let entry = match self.entries.entry(key) {
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if !matches(&entry.get().requested) {
                    let requested = Arc::new(make());
                    self.queued.insert(key, requested.clone());
                    entry.get_mut().requested = requested;
                }
                entry.into_mut()
            }
            std::collections::hash_map::Entry::Vacant(entry) => {
                let requested = Arc::new(make());
                self.queued.insert(key, requested.clone());
                entry.insert(Entry { requested, ready: None, used: self.use_seq, loaded: false })
            }
        };
        entry.used = self.use_seq;
        self.trim(CACHE_ROWS);
        self.entries.get(&key)?.ready.as_ref().map(|(_, prepared)| prepared)
    }

    pub(crate) fn document(&mut self, key: MessageKey, source: &str, claude_user: bool) -> Option<Arc<Message>> {
        let prepared = self.request(Key::Message(key),
            |input| matches!(input, Input::Message { source: old, claude_user: was_user }
                if old.as_ref() == source && *was_user == claude_user),
            || Input::Message { source: source.into(), claude_user },
        );
        match prepared {
            Some(Prepared::Message(message)) => Some(message.clone()),
            _ => None,
        }
    }

    pub(crate) fn attachments(
        &mut self, key: MessageKey, context: AttachmentContext, paths: Vec<PathBuf>, from_message: bool,
    ) -> Option<Arc<[PreparedAttachment]>> {
        let text = from_message.then(|| {
            let entry = self.entries.get(&Key::Message(key))?;
            let Input::Message { source, .. } = entry.requested.as_ref() else { return None };
            Some(source.clone())
        }).flatten();
        if paths.is_empty() && text.is_none() {
            self.entries.remove(&Key::Attachments(key));
            self.queued.remove(&Key::Attachments(key));
            return None;
        }
        let prepared = self.request(Key::Attachments(key),
            |input| matches!(input, Input::Attachments { context: old_context, paths: old_paths, text: old_text }
                if *old_context == context && *old_paths == paths
                    && *old_text == text),
            || Input::Attachments { context: context.clone(), paths: paths.clone(), text: text.clone() },
        );
        match prepared {
            Some(Prepared::Attachments(paths)) => Some(paths.clone()),
            _ => None,
        }
    }

    pub(crate) fn finish(cache: &RefCell<Self>, cx: &mut Context<RootView>) {
        let mut cache = cache.borrow_mut();
        if cache.busy || cache.scheduled || cache.queued.is_empty() {
            return;
        }
        cache.scheduled = true;
        let root = cx.weak_entity();
        // Collect all visible row requests before starting a batch.
        cx.defer(move |cx| { let _ = root.update(cx, Self::start); });
    }

    fn start(root: &mut RootView, cx: &mut Context<RootView>) {
        let target = root.displayed_key();
        let cache = root.markdown_cache.get_mut();
        cache.scheduled = false;
        if cache.queued.is_empty() {
            return;
        }
        cache.busy = true;
        let generation = cache.generation;
        let batch = std::mem::take(&mut cache.queued);
        let job = cx.background_executor().spawn(async move {
            let _span = hisyocode_core::dlog::slow("transcript.prepare");
            batch.into_iter().map(|(key, requested)| {
                let prepared = requested.prepare();
                (key, requested, prepared)
            }).collect::<Vec<_>>()
        });
        cx.spawn(async move |root, cx| {
            let completed = job.await;
            let _ = root.update(cx, |root, cx| {
                let current_target = root.displayed_key();
                let cache = root.markdown_cache.get_mut();
                cache.busy = false;
                let changed = if target == current_target {
                    cache.apply(generation, completed)
                } else {
                    // The batch can finish after selection changes but before another
                    // transcript renders. Let the old thread request its rows again.
                    for (key, requested, _) in completed {
                        if cache.entries.get(&key).is_some_and(|entry| Arc::ptr_eq(&entry.requested, &requested)) {
                            cache.entries.remove(&key);
                        }
                    }
                    false
                };
                if changed {
                    if root.find.open {
                        root.refresh_find();
                    }
                    cx.notify();
                }
                if !root.markdown_cache.get_mut().queued.is_empty() {
                    Self::start(root, cx);
                }
            });
        }).detach();
    }

    #[cfg(test)]
    pub(crate) fn prepare_for_test(&mut self, key: MessageKey, source: &str) {
        self.document(key, source, false);
        let key = Key::Message(key);
        let input = self.queued.remove(&key).unwrap();
        self.apply(self.generation, vec![(key, input, Prepared::Message(build(source.into())))]);
    }

    fn apply(&mut self, generation: u64, completed: Vec<(Key, Arc<Input>, Prepared)>) -> bool {
        if generation != self.generation {
            return false;
        }
        let mut changed = false;
        for (key, requested, prepared) in completed {
            if let Some(entry) = self.entries.get_mut(&key).filter(|entry|
                Arc::ptr_eq(&entry.requested, &requested))
            {
                self.version += 1;
                if let (Key::Message(key), Prepared::Message(model)) = (key, &prepared) {
                    Arc::make_mut(&mut self.models).insert(key, model.clone());
                }
                entry.ready = Some((self.version, prepared));
                changed = true;
            }
        }
        changed
    }
}

/// Keep the first paint and the prepared layout the same size for short plain prompts.
pub(crate) fn plain_preview(text: &str) -> Option<Message> {
    if text.len() > 160 || !crate::session_list::is_short_message(text)
        || text.contains(['*', '_', '~', '<', '>', '[', ']', '&', '\\'])
    {
        return None;
    }
    let line = transcript_markdown::Line { text: text.trim().into(), ..Default::default() };
    Some(Message {
        source: text.into(),
        document: Document {
            plain: format!("{}\n", line.text).into(),
            blocks: vec![transcript_markdown::Block::Text { heading: 0, lines: vec![Arc::new(line)] }],
        },
        short: true,
        previews: Vec::new(),
        system_note: None,
    })
}

#[cfg(test)]
fn build(source: Arc<str>) -> Arc<Message> {
    prepare_message(source, false)
}

fn prepare_message(source: Arc<str>, claude_user: bool) -> Arc<Message> {
    use hisyocode_core::scan::{decode_message_entities, injected_user_turn};
    let _span = hisyocode_core::dlog::slow("markdown.parse");
    let document = transcript_markdown::parse_message(&source);
    let short = matches!(document.blocks.as_slice(),
        [transcript_markdown::Block::Text { heading: 0, lines }] if lines.len() == 1)
        && crate::session_list::is_short_message(&source);
    let system_note = claude_user.then(|| injected_user_turn(&source)).flatten().map(|label| {
        let summary = source.split_once("<summary>").and_then(|(_, rest)| rest.split_once("</summary>"))
            .and_then(|(summary, _)| summary.trim().lines().next())
            .filter(|line| !line.is_empty())
            .map_or_else(|| label.to_owned(), |line| format!("{label} · {}", decode_message_entities(line)));
        (summary, decode_message_entities(&source).into_owned())
    });
    let previews = if claude_user { Vec::new() } else {
        hisyocode_core::session::conversation_preview::from_text(&source)
    };
    Arc::new(Message { source, document, short, system_note, previews })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_old_rows_and_their_search_models_then_reloads_on_demand() {
        let mut cache = MarkdownCache::default();
        let thread = ThreadKey("long-thread".into());
        cache.begin(thread.clone());
        for turn in 0..CACHE_ROWS as u32 {
            cache.prepare_for_test((turn, 0), "message");
        }
        assert!(cache.document((0, 0), "message", false).is_some());
        cache.prepare_for_test((CACHE_ROWS as u32, 0), "message");
        assert_eq!(cache.entries.len(), CACHE_ROWS);
        assert_eq!(cache.models.len(), CACHE_ROWS);
        assert!(cache.display_text(&thread, (0, 0), "message").is_some());
        assert!(cache.display_text(&thread, (1, 0), "message").is_none());
        cache.prepare_for_test((1, 0), "message");
        assert!(cache.display_text(&thread, (1, 0), "message").is_some());
        cache.begin(ThreadKey("next-thread".into()));
        assert!(cache.entries.is_empty() && cache.models.is_empty());
    }

    #[test]
    fn drops_superseded_and_previous_thread_results() {
        let mut cache = MarkdownCache::default();
        let thread = ThreadKey("a".into());
        let key = (1, 0);
        cache.begin(thread.clone());
        let generation = cache.generation;
        assert!(cache.document(key, "same length", false).is_none());
        let finish = |cache: &mut MarkdownCache, source: &str| {
            let key = Key::Message(key);
            (key, cache.queued.remove(&key).unwrap(), Prepared::Message(build(source.into())))
        };
        let previous = finish(&mut cache, "same length");
        assert!(cache.document(key, "new content", false).is_none());
        let latest = finish(&mut cache, "new content");
        assert!(cache.apply(generation, vec![latest]));
        assert!(!cache.apply(generation, vec![previous]));
        assert_eq!(cache.display_text(&thread, key, "new content"), Some("new content\n"));
        assert!(cache.document(key, "third", false).is_some());
        let late = finish(&mut cache, "third");
        cache.begin(ThreadKey("b".into()));
        cache.begin(thread.clone());
        assert!(!cache.apply(generation, vec![late]));
        assert!(cache.display_text(&thread, key, "third").is_none());
    }
}
