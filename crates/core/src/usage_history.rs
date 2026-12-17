//! 日別の使用量。ターンの累積スナップショットは、再生後の値を一度だけ集計する。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::agent::location::Location;
use crate::agent::{AgentEvent, DeltaStream, ItemKind, ItemOutcome, ItemPhase, LocatedLimit, ProviderId, RateWindow, ThreadEvent, ThreadId, UsageState};
use crate::event_replay::{self, ThreadMeta};

use crate::model_prefs::ModelPrefs;
use crate::session::{Session, Timestamp, TokenUsage, Turn};
use crate::subagents::agy;
use crate::threads::ThreadKey;
use crate::usage::{self, PriceSource, Rates, UsageQuote};

/// モデル名が記録されていない使用量の集計キー。画面には出さず「その他」に置き換える。
pub const UNKNOWN_MODEL: &str = "不明";

const DAY_SECONDS: i64 = 86_400;

#[derive(Clone, PartialEq)]
pub struct UsageRecord {
    at_ms: Timestamp,
    model: Option<String>,
    service_tier: Option<String>,
    usage: TokenUsage,
    cost_basis: Option<TokenUsage>,
    reported: Option<f64>,
}

impl UsageRecord {
    fn for_turn<'a>(turn: &'a Turn, model: Option<&'a str>, at_ms: Timestamp) -> impl Iterator<Item = Self> + 'a {
        let mut remaining = turn.usage.clone();
        usage::turn_usage_parts(turn, model).map(move |(model, usage, reported, service_tier)| {
            // ターン合計と個別リクエストの値が食い違う場合も、ヘッダーの合計に合わせる。
            let counted = if let Some(remaining) = &mut remaining {
                let next = remaining.saturating_sub(&usage);
                let counted = remaining.saturating_sub(&next);
                *remaining = next;
                counted
            } else {
                usage.clone()
            };
            Self {
                at_ms,
                model: model.map(str::to_owned),
                service_tier: service_tier.map(str::to_owned),
                cost_basis: (counted != usage).then_some(usage),
                usage: counted,
                reported,
            }
        })
    }

    pub fn quote(
        &self, provider: &str, thread_tier: Option<&str>, prefs: &ModelPrefs, rates: Option<&Rates>,
    ) -> Option<UsageQuote> {
        let model = self.model.as_deref().unwrap_or(UNKNOWN_MODEL);
        let tokens = self.cost_basis.as_ref().unwrap_or(&self.usage);
        if is_agy(provider) {
            let usd = usage::price_litellm(rates?, model, tokens)?;
            return Some(UsageQuote { usd, source: PriceSource::Table });
        }
        let tier = self.service_tier.as_deref();
        let thread_tier = thread_tier.filter(|tier| {
            matches!(*tier, "standard" | "default" | "fast" | "priority" | "ultrafast")
        });
        let mut quote = usage::quote_usage(rates, model, tokens, tier.or(thread_tier), prefs, self.reported)?;
        if quote.source == PriceSource::Table && tier.is_none() {
            if thread_tier.is_some() {
                quote.source = PriceSource::TableThreadTier;
            } else if matches!(provider, "claude" | "codex") {
                quote.source = PriceSource::TableUnknownTier;
            }
        }
        Some(quote)
    }
}

impl event_replay::UsageStamp {
    pub(crate) fn records<'a>(&'a self, turn: &'a Turn) -> impl Iterator<Item = UsageRecord> + 'a {
        UsageRecord::for_turn(turn, self.model.as_deref(), self.at_ms)
    }
}

#[derive(Default, PartialEq)]
pub struct ThreadUsage {
    pub records: Vec<UsageRecord>,
    pub limits: Option<UsageState>,
}

impl ThreadUsage {
    pub fn next_record_after(&self, at_ms: Timestamp) -> Option<Timestamp> {
        self.records.iter().map(|record| record.at_ms).filter(|&at| at > at_ms).min()
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct ThreadBreakdown {
    pub models: BTreeMap<Option<String>, Totals>,
    pub total: Totals,
}

impl ThreadBreakdown {
    pub fn from_session(session: &Session, provider: &str, prefs: &ModelPrefs, rates: Option<&Rates>) -> Self {
        let mut breakdown = Self::default();
        for turn in &session.turns {
            for record in UsageRecord::for_turn(turn, session.model.model.as_deref(), 0) {
                breakdown.add(&record, provider, session.model.service_tier.as_deref(), prefs, rates);
            }
        }
        breakdown
    }

    fn add(&mut self, record: &UsageRecord, provider: &str, tier: Option<&str>, prefs: &ModelPrefs, rates: Option<&Rates>) {
        self.add_quote(record, record.quote(provider, tier, prefs, rates));
    }

    pub fn add_quote(&mut self, record: &UsageRecord, quote: Option<UsageQuote>) {
        self.total.add(&record.usage, quote);
        self.models.entry(record.model.clone().filter(|model| !model.is_empty()))
            .or_default().add(&record.usage, quote);
    }
}

impl ThreadUsage {
    pub fn from_session(session: &Session) -> Self {
        let records = session.turns.iter()
            .flat_map(|turn| UsageRecord::for_turn(turn, session.model.model.as_deref(), 0))
            .collect();
        Self { records, limits: None }
    }

    pub(crate) fn from_stamps(
        session: &Session, stamps: &[Option<event_replay::UsageStamp>], inherited: usize,
    ) -> Self {
        let records = stamped_turns(session, stamps)
            .filter(|(_, stamp)| stamp.event_index >= inherited)
            .flat_map(|(turn, stamp)| stamp.records(turn))
            .collect();
        Self { records, limits: None }
    }

    pub fn breakdown(&self, provider: &str, tier: Option<&str>, prefs: &ModelPrefs, rates: Option<&Rates>) -> ThreadBreakdown {
        let mut breakdown = ThreadBreakdown::default();
        for record in &self.records {
            breakdown.add(record, provider, tier, prefs, rates);
        }
        breakdown
    }

    pub fn tokens(&self) -> TokenUsage {
        let mut tokens = TokenUsage::default();
        for record in &self.records {
            tokens.add(&record.usage);
        }
        tokens
    }

    pub fn totals(
        &self, provider: &str, tier: Option<&str>, prefs: &ModelPrefs, rates: Option<&Rates>,
    ) -> Totals {
        let mut totals = Totals::default();
        for record in &self.records {
            totals.add(&record.usage, record.quote(provider, tier, prefs, rates));
        }
        totals
    }
}

fn stamped_turns<'a>(
    session: &'a Session, stamps: &'a [Option<event_replay::UsageStamp>],
) -> impl Iterator<Item = (&'a Turn, &'a event_replay::UsageStamp)> {
    session.turns.iter().zip(stamps).filter_map(|(turn, stamp)| Some((turn, stamp.as_ref()?)))
}

pub fn is_agy(provider: &str) -> bool {
    matches!(provider, "agy" | "antigravity")
}

#[derive(Default)]
pub struct AgyCache {
    readers: BTreeMap<(PathBuf, Option<String>, String), (std::time::Instant, agy::Reader)>,
}

impl AgyCache {
    pub fn trim(&mut self, limit: usize) -> usize {
        let excess = self.readers.len().saturating_sub(limit);
        if excess != 0 {
            let mut oldest: Vec<_> = self.readers.iter().map(|(key, (used, _))| (*used, key.clone())).collect();
            oldest.sort_unstable_by_key(|(used, _)| *used);
            for (_, key) in oldest.into_iter().take(excess) {
                self.readers.remove(&key);
            }
        }
        excess
    }

    pub fn read(&mut self, home: &Path, location: &Location, native_id: &str) -> Vec<UsageRecord> {
        use std::collections::btree_map::Entry;
        let distro = match location {
            Location::Native => None,
            Location::Wsl { distro } => Some(distro.to_ascii_lowercase()),
        };
        let (used, reader) = match self.readers.entry((home.to_owned(), distro, native_id.to_owned())) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => match agy::Reader::open_usage(home, location, native_id) {
                Ok(reader) => entry.insert((std::time::Instant::now(), reader)),
                Err(error) => {
                    crate::dlog::err("agy.usage.open", &format!("conversation={native_id} {error}"));
                    return Vec::new();
                }
            },
        };
        *used = std::time::Instant::now();
        let mut records = Vec::new();
        reader.read_usage(|step| records.push(UsageRecord {
            at_ms: step.at_ms,
            model: step.model.clone(),
            service_tier: None,
            usage: step.tokens.clone(),
            cost_basis: None,
            reported: None,
        }));
        self.trim(64);
        records
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct LimitCache {
    pub local: Vec<LocatedLimit>,
    pub remotes: BTreeMap<String, Vec<LocatedLimit>>,
}

impl LimitCache {
    pub fn load(home: &Path) -> Self {
        let path = home.join(".hisyocode/usage-limits.json");
        let result = std::fs::read(path).and_then(|bytes| {
            serde_json::from_slice(&bytes).map_err(std::io::Error::from)
        });
        match result {
            Ok(cache) => cache,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    crate::dlog::err("app.usage.cache_read", &error.to_string());
                }
                Self::default()
            }
        }
    }

    pub fn save(mut self, home: &Path) -> Result<(), String> {
        self.local.retain(|limit| limit_time(&limit.state).is_some());
        self.remotes.retain(|_, limits| {
            limits.retain(|limit| limit_time(&limit.state).is_some());
            !limits.is_empty()
        });
        let dir = home.join(".hisyocode");
        std::fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let bytes = serde_json::to_vec(&self).map_err(|error| error.to_string())?;
        crate::events::save_atomic(&dir, &dir.join("usage-limits.json"), &bytes).map_err(str::to_owned)
    }

    /// local の 1 件を消す。消えたかを返す。
    pub fn remove_local(&mut self, location: &Location, provider: &str, account: Option<&str>) -> bool {
        let provider = if provider == "antigravity" { "agy" } else { provider };
        let before = self.local.len();
        self.local.retain(|limit| !limit_matches(limit, location, provider, account));
        self.local.len() != before
    }

    /// Returns true when the persisted observation changes. Unknown results only affect the UI.
    pub fn merge(&mut self, remote: Option<&str>, location: &Location, provider: &str, account: Option<&str>, state: &UsageState) -> bool {
        let limits = match remote {
            Some(host) => self.remotes.entry(host.to_owned()).or_default(),
            None => &mut self.local,
        };
        let provider = if provider == "antigravity" { "agy" } else { provider };
        let at = limit_time(state);
        let current = limits.iter_mut().find(|limit| limit_matches(limit, location, provider, account));
        match current {
            Some(limit) if at > limit_time(&limit.state) => {
                let mut next = state.clone();
                if provider == "claude" {
                    inherit_claude_details(&limit.state, &mut next);
                }
                limit.state = next;
            }
            Some(_) => return false,
            None => limits.push(LocatedLimit {
                location: location.clone(),
                provider: ProviderId(provider.to_owned()),
                account: account.map(str::to_owned),
                state: if at.is_some() { state.clone() } else { UsageState::Unknown },
            }),
        }
        at.is_some()
    }
}

fn limit_matches(limit: &LocatedLimit, location: &Location, provider: &str, account: Option<&str>) -> bool {
    limit.provider.as_str() == provider && limit.account.as_deref() == account && match (&limit.location, location) {
        (Location::Wsl { distro: saved }, Location::Wsl { distro }) => saved.eq_ignore_ascii_case(distro),
        (saved, location) => saved == location,
    }
}

/// 会話中の `rate_limit_event` にはプラン名が無く、最初のターンが終わるまでモデル別の週間枠も無い。
/// 取得済みの値から引き継ぐ。
fn inherit_claude_details(previous: &UsageState, next: &mut UsageState) {
    let (UsageState::Known { snapshot: before, .. }, UsageState::Known { snapshot, .. }) = (previous, next) else {
        return;
    };
    // プラン名がある値は問い合わせの結果で、枠もそろっている。
    if snapshot.plan.is_some() {
        return;
    }
    snapshot.plan.clone_from(&before.plan);
    let is_model = |window: &RateWindow| window.label.ends_with(" 週間");
    if !snapshot.windows.iter().any(is_model) {
        let scoped: Vec<_> = before.windows.iter().filter(|window| is_model(window)).cloned().collect();
        if !scoped.is_empty() {
            snapshot.windows.retain(|window| window.label != "7d-overage");
            snapshot.windows.extend(scoped);
        }
    }
}

fn limit_time(state: &UsageState) -> Option<Timestamp> {
    match state {
        UsageState::Known { snapshot, at_ms } if !snapshot.windows.is_empty() => Some(*at_ms),
        _ => None,
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct UsageFileStamp {
    len: u64,
    modified: std::time::SystemTime,
    identity: (u64, u64),
    #[cfg(unix)]
    changed: (i64, i64),
}

impl UsageFileStamp {
    pub fn read(path: &Path) -> io::Result<Self> {
        #[cfg(unix)]
        let (metadata, identity) = {
            use std::os::unix::fs::MetadataExt;
            let metadata = std::fs::metadata(path)?;
            let identity = (metadata.dev(), metadata.ino());
            (metadata, identity)
        };
        #[cfg(windows)]
        let (metadata, identity) = {
            let file = File::open(path)?;
            let metadata = file.metadata()?;
            let identity = event_replay::file_identity(&file, &metadata)?;
            (metadata, identity)
        };
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt;
        Ok(Self {
            len: metadata.len(),
            modified: metadata.modified()?,
            identity,
            #[cfg(unix)]
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }
}

/// Ordered event identities for fork comparison. Keeping these across refreshes
/// lets a new or changed fork compare with its parent without rereading its log.
#[derive(Clone, Default)]
pub struct ForkPrefix(Arc<[ForkEvent]>);

struct ForkEvent {
    at_ms: Timestamp,
    digest: [u8; 32],
    inherited: bool,
}

impl ForkPrefix {
    pub fn inherited_from(&self, parent: &Self) -> usize {
        self.0.iter().zip(parent.0.iter().filter(|event| event.inherited))
            .take_while(|(copy, source)| copy.at_ms == source.at_ms && copy.digest == source.digest)
            .count()
    }
}

pub struct UsageLog {
    events: Vec<ThreadEvent>,
    pub prefix: ForkPrefix,
}

impl UsageLog {
    /// Full replay keeps implicit/legacy turns, model changes, reverts and limits.
    /// Conversation bodies that cannot affect usage or the source title are elided.
    pub fn load(path: &Path, has_title: bool) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let mut encoded = Vec::new();
        let mut events = Vec::new();
        while reader.read_line(&mut line)? != 0 {
            if let Some((mut event, body)) = usage_event(&line) {
                encoded.clear();
                // Hash typed values so field order, legacy defaults and JSON escapes
                // have the same equality as the ordinary event reader.
                event.event.serialize(&mut serde_json::Serializer::with_formatter(
                    &mut encoded, EventFingerprintFormatter,
                ))?;
                let mut digest = Sha256::new();
                digest.update(&encoded);
                if let Some(body) = body {
                    digest.update(body.as_bytes());
                    // An older tool result can reuse a user item ID and update the
                    // prompt text. Keep that text when a title may be inferred.
                    if !has_title {
                        if let AgentEvent::Item { text, .. } = &mut event.event {
                            *text = body.into_owned();
                        }
                    }
                }
                let prefix = ForkEvent {
                    at_ms: event.at_ms,
                    digest: digest.finalize().into(),
                    inherited: inherited_by_fork(&event.event),
                };
                events.push((event, prefix));
            }
            line.clear();
        }
        events.sort_by_key(|(event, _)| event.seq);
        events.dedup_by(|(a, a_prefix), (b, b_prefix)| a.seq == b.seq && a_prefix.digest == b_prefix.digest);
        let (events, prefix): (Vec<_>, Vec<_>) = events.into_iter().unzip();
        Ok(Self { events, prefix: ForkPrefix(prefix.into()) })
    }

    pub fn replay(self, id: &str, meta: Option<&ThreadMeta>) -> (Session, StampedUsage) {
        let mut stamps = Vec::new();
        let session = event_replay::replay_events(id, meta, &self.events, Some(&mut stamps));
        let track_prefix = meta.is_some_and(|meta| meta.parent.is_some());
        let mut event_indices = Vec::new();
        let mut records = Vec::new();
        for (turn, stamp) in stamped_turns(&session, &stamps) {
            for record in stamp.records(turn) {
                records.push(record);
                if track_prefix {
                    event_indices.push(stamp.event_index);
                }
            }
        }
        let mut limits = None;
        for event in &self.events {
            observe_limits(&mut limits, event);
        }
        (session, StampedUsage { full: Arc::new(ThreadUsage { records, limits }), event_indices })
    }
}

pub struct StampedUsage {
    full: Arc<ThreadUsage>,
    // In turn order. A late usage update can stamp an earlier turn.
    event_indices: Vec<usize>,
}

impl StampedUsage {
    pub fn after_prefix(&self, inherited: usize) -> Arc<ThreadUsage> {
        if inherited == 0 || self.event_indices.iter().all(|&index| index >= inherited) {
            return self.full.clone();
        }
        Arc::new(ThreadUsage {
            records: self.full.records.iter().zip(&self.event_indices)
                .filter(|(_, index)| **index >= inherited)
                .map(|(record, _)| record.clone())
                .collect(),
            limits: self.full.limits.clone(),
        })
    }
}

// Borrow large strings from the JSONL line when they require no unescaping.
// Retain the event envelope: these events can create implicit turns in replay.
fn usage_event(line: &str) -> Option<(ThreadEvent, Option<Cow<'_, str>>)> {
    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct ContentRecord<'a> {
        thread_id: ThreadId,
        seq: u64,
        at_ms: Timestamp,
        #[serde(borrow)]
        event: ContentEvent<'a>,
    }

    #[derive(Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum ContentEvent<'a> {
        Delta {
            turn_id: String,
            item_id: String,
            stream: DeltaStream,
            #[serde(borrow)]
            text: Cow<'a, str>,
        },
        Item {
            turn_id: String,
            item_id: String,
            phase: ItemPhase,
            kind: ItemKind,
            #[serde(borrow)]
            text: Cow<'a, str>,
            exit_code: Option<i32>,
            outcome: Option<ItemOutcome>,
        },
    }

    let head = &line.as_bytes()[..line.len().min(256)];
    let contains = |tag: &[u8]| head.windows(tag.len()).any(|chunk| chunk == tag);
    if contains(b"\"event\":{\"type\":\"delta\"") || contains(b"\"name\":\"tool_result\"") {
        if let Ok(ContentRecord { thread_id, seq, at_ms, event }) = serde_json::from_str(line) {
            let (event, body) = match event {
                ContentEvent::Delta { turn_id, item_id, stream, text } => {
                    let (text, body) = if stream == DeltaStream::UserMessage {
                        (text.into_owned(), None)
                    } else {
                        (String::new(), Some(text))
                    };
                    (AgentEvent::Delta { turn_id, item_id, stream, text }, body)
                }
                ContentEvent::Item { turn_id, item_id, phase, kind, text, exit_code, outcome } => {
                    let (text, body) = if matches!(&kind, ItemKind::Other { name } if name == "tool_result") {
                        (String::new(), Some(text))
                    } else {
                        (text.into_owned(), None)
                    };
                    (AgentEvent::Item { turn_id, item_id, phase, kind, text, exit_code, outcome }, body)
                }
            };
            return Some((ThreadEvent { thread_id, seq, at_ms, event }, body));
        }
    }
    let mut event = serde_json::from_str::<ThreadEvent>(line).ok()?;
    let body = match &mut event.event {
        AgentEvent::Delta { stream, text, .. } if *stream != DeltaStream::UserMessage => {
            Some(Cow::Owned(std::mem::take(text)))
        }
        AgentEvent::Item { kind: ItemKind::Other { name }, text, .. } if name == "tool_result" => {
            Some(Cow::Owned(std::mem::take(text)))
        }
        _ => None,
    };
    Some((event, body))
}

struct EventFingerprintFormatter;
impl serde_json::ser::Formatter for EventFingerprintFormatter {
    // Typed event equality treats both spellings of floating-point zero alike.
    fn write_f32<W: io::Write + ?Sized>(&mut self, writer: &mut W, value: f32) -> io::Result<()> {
        serde_json::ser::CompactFormatter.write_f32(writer, if value == 0. { 0. } else { value })
    }

    fn write_f64<W: io::Write + ?Sized>(&mut self, writer: &mut W, value: f64) -> io::Result<()> {
        serde_json::ser::CompactFormatter.write_f64(writer, if value == 0. { 0. } else { value })
    }
}

pub fn from_events(
    id: &str,
    meta: Option<&ThreadMeta>,
    events: &[ThreadEvent],
    inherited: usize,
) -> (Session, ThreadUsage) {
    let mut stamps = Vec::new();
    let session = event_replay::replay_events(id, meta, events, Some(&mut stamps));
    let mut usage = ThreadUsage::from_stamps(&session, &stamps, inherited);
    for event in events {
        observe_limits(&mut usage.limits, event);
    }
    (session, usage)
}

pub(crate) fn inherited_by_fork(event: &AgentEvent) -> bool {
    !matches!(event, AgentEvent::RateLimits { .. } | AgentEvent::Subagent { .. }
        | AgentEvent::AvailableCommands { .. })
}

pub(crate) fn observe_limits(limits: &mut Option<UsageState>, event: &ThreadEvent) {
    if let AgentEvent::RateLimits { snapshot } = &event.event {
        if !matches!(limits, Some(UsageState::Known { at_ms, .. }) if *at_ms > event.at_ms) {
            *limits = Some(UsageState::Known { snapshot: snapshot.clone(), at_ms: event.at_ms });
        }
    }
}

/// フォークにコピーされた履歴は、元のログと一致する先頭部分で判別する。
pub fn inherited_prefix(events: &[ThreadEvent], parent: &[ThreadEvent]) -> usize {
    events
        .iter()
        .zip(parent.iter().filter(|record| inherited_by_fork(&record.event)))
        .take_while(|(copy, source)| copy.at_ms == source.at_ms && copy.event == source.event)
        .count()
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub tokens: TokenUsage,
    pub cost: Option<f64>,
    pub estimated: bool,
    pub unpriced: bool,
    pub thread_tier_estimated: bool,
}

impl Totals {
    fn add(&mut self, tokens: &TokenUsage, quote: Option<UsageQuote>) {
        self.tokens.add(tokens);
        if let Some(quote) = quote {
            self.cost = Some(self.cost.unwrap_or_default() + quote.usd);
            self.estimated |= quote.source != PriceSource::Reported;
            self.thread_tier_estimated |= quote.source == PriceSource::TableThreadTier;
        } else {
            self.unpriced = true;
        }
    }

    pub fn tier_note(&self) -> Option<&'static str> {
        self.thread_tier_estimated.then_some("スレッド区分で概算")
    }

    pub fn cached(&self) -> u64 {
        self.tokens
            .cached_input
            .saturating_add(self.tokens.cache_write)
    }

    pub fn token_count(&self) -> u64 {
        self.tokens
            .input
            .saturating_add(self.cached())
            .saturating_add(self.tokens.output)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Project {
    pub key: String,
    pub name: String,
    pub detail: Option<String>,
}

pub struct UsageThread<'a> {
    pub key: &'a ThreadKey,
    pub provider: &'a str,
    pub project: &'a Project,
    pub title: &'a str,
    pub tier: Option<&'a str>,
    pub usage: &'a ThreadUsage,
}

#[derive(Default)]
pub struct ModelSummary {
    pub total: Totals,
    pub models: BTreeMap<String, Totals>,
}

impl ModelSummary {
    pub fn collect<'a>(
        threads: impl IntoIterator<Item = UsageThread<'a>>,
        prefs: &ModelPrefs,
        rates: Option<&Rates>,
    ) -> Self {
        let mut summary = Self::default();
        for thread in threads {
            for record in &thread.usage.records {
                let quote = record.quote(thread.provider, thread.tier, prefs, rates);
                summary.add(record.model.as_deref(), &record.usage, quote);
            }
        }
        summary
    }

    pub fn add(&mut self, model: Option<&str>, tokens: &TokenUsage, quote: Option<UsageQuote>) {
        if *tokens == TokenUsage::default() && quote.is_none_or(|quote| quote.usd == 0.) {
            return;
        }
        self.total.add(tokens, quote);
        self.models
            .entry(model.unwrap_or(UNKNOWN_MODEL).to_owned())
            .or_default()
            .add(tokens, quote);
    }
}

#[derive(Default)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub struct Day {
    pub index: i64,
    pub total: Totals,
    pub providers: BTreeMap<String, Totals>,
}

#[derive(Default)]
#[cfg_attr(test, derive(Debug, PartialEq))]
pub struct UsageReport {
    pub total: Totals,
    pub days: Vec<Day>,
    pub providers: BTreeMap<String, Totals>,
    pub models: BTreeMap<(String, String), Totals>,
    pub projects: BTreeMap<Project, Totals>,
    pub threads: BTreeMap<ThreadKey, (String, Totals)>,
}

impl UsageReport {
    pub fn collect<'a>(
        threads: impl IntoIterator<Item = UsageThread<'a>>,
        days: u64,
        now_ms: Timestamp,
        utc_offset: impl Fn(Timestamp) -> Option<i32>,
        prefs: &ModelPrefs,
        rates: Option<&Rates>,
    ) -> Result<Self, Timestamp> {
        let day_at = |at_ms| local_day(at_ms, utc_offset(at_ms)).ok_or(at_ms);
        let end = day_at(now_ms)? + 1;
        let mut report = Self::for_days(days, end);
        for thread in threads {
            for record in &thread.usage.records {
                if record.at_ms > now_ms {
                    continue;
                }
                let day = day_at(record.at_ms)?;
                if let Some(index) = report.day_index(day) {
                    let quote = record.quote(thread.provider, thread.tier, prefs, rates);
                    report.add(index, &thread, record, quote);
                }
            }
        }
        Ok(report)
    }

    fn for_days(days: u64, end: i64) -> Self {
        Self {
            days: (end.saturating_sub_unsigned(days)..end)
                .map(|index| Day { index, ..Day::default() })
                .collect(),
            ..Self::default()
        }
    }

    fn day_index(&self, day: i64) -> Option<usize> {
        let index = usize::try_from(day.checked_sub(self.days.first()?.index)?).ok()?;
        (index < self.days.len()).then_some(index)
    }

    fn add(&mut self, index: usize, thread: &UsageThread<'_>, record: &UsageRecord, quote: Option<UsageQuote>) {
        let model = record.model.as_deref().unwrap_or(UNKNOWN_MODEL);
        let day = &mut self.days[index];
        day.total.add(&record.usage, quote);
        day.providers.entry(thread.provider.into()).or_default().add(&record.usage, quote);
        self.total.add(&record.usage, quote);
        self.providers.entry(thread.provider.into()).or_default().add(&record.usage, quote);
        self.models.entry((thread.provider.into(), model.into())).or_default().add(&record.usage, quote);
        self.projects.entry(thread.project.clone()).or_default().add(&record.usage, quote);
        self.threads.entry(thread.key.clone())
            .or_insert_with(|| (thread.title.into(), Totals::default()))
            .1.add(&record.usage, quote);
    }
}

/// Collect all-time model totals and both date ranges with one quote per record.
/// The next future record determines when an otherwise unchanged report expires.
pub fn collect_reports<'a>(
    threads: impl IntoIterator<Item = UsageThread<'a>>,
    now_ms: Timestamp,
    utc_offset: impl Fn(Timestamp) -> Option<i32>,
    prefs: &ModelPrefs,
    rates: Option<&Rates>,
) -> (ModelSummary, Result<[UsageReport; 2], Timestamp>, Option<Timestamp>) {
    let day_at = |at_ms| local_day(at_ms, utc_offset(at_ms)).ok_or(at_ms);
    let mut reports = day_at(now_ms).map(|day| [7, 30].map(|days| UsageReport::for_days(days, day + 1)));
    let mut summary = ModelSummary::default();
    let mut next_record: Option<Timestamp> = None;
    for thread in threads {
        for record in &thread.usage.records {
            let quote = record.quote(thread.provider, thread.tier, prefs, rates);
            summary.add(record.model.as_deref(), &record.usage, quote);
            if record.at_ms > now_ms {
                next_record = Some(next_record.map_or(record.at_ms, |next| next.min(record.at_ms)));
                continue;
            }
            if let Ok(ranges) = &mut reports {
                match day_at(record.at_ms) {
                    Ok(day) => {
                        for report in ranges {
                            if let Some(index) = report.day_index(day) {
                                report.add(index, &thread, record, quote);
                            }
                        }
                    }
                    Err(at_ms) => reports = Err(at_ms),
                }
            }
        }
    }
    (summary, reports, next_record)
}

pub fn local_day(at_ms: Timestamp, utc_offset: Option<i32>) -> Option<i64> {
    Some(((at_ms / 1_000) as i64 + i64::from(utc_offset?)).div_euclid(DAY_SECONDS))
}

/// ローカル日付の日番号を月日にする。
pub fn day_label(index: i64) -> String {
    let mut year = 1970 + 400 * index.div_euclid(146_097);
    let mut day = index.rem_euclid(146_097);
    let leap = |year| year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    loop {
        let days_in_year = 365 + i64::from(leap(year));
        if day < days_in_year {
            break;
        }
        day -= days_in_year;
        year += 1;
    }
    let months = [
        31,
        28 + i64::from(leap(year)),
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    for (month, days) in months.into_iter().enumerate() {
        if day < days {
            return format!("{}/{}", month + 1, day + 1);
        }
        day -= days;
    }
    unreachable!("day of year is within the calendar")
}

pub struct LimitDisplay {
    pub used_percent: f32,
    pub percent: String,
    pub reset: Option<String>,
}

pub fn limit_display(window: &RateWindow, now_ms: Timestamp) -> LimitDisplay {
    let used_percent = window.used_percent.max(0.);
    let reset = window.resets_at_ms.filter(|&at| at > now_ms).map(|at| crate::session::remaining_time(at, now_ms));
    LimitDisplay {
        used_percent,
        percent: usage::format_percent(f64::from(used_percent) / 100.0, 1),
        reset,
    }
}

/// 現在のプロセスと保存済み履歴のうち、新しい観測だけを採用する。
pub fn merge_limit(current: &mut UsageState, next: &UsageState) {
    if let UsageState::Known { at_ms, .. } = next {
        if !matches!(current, UsageState::Known { at_ms: since, .. } if *since > *at_ms) {
            *current = next.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::ThreadId;
    use serde_json::json;

    #[test]
    fn remove_local_drops_only_the_matching_entry() {
        let known = UsageState::Known {
            at_ms: 1,
            snapshot: crate::agent::RateLimitSnapshot {
                windows: vec![RateWindow { label: "7d".into(), used_percent: 1., window_minutes: None, resets_at_ms: None }],
                plan: None,
            },
        };
        let mut cache = LimitCache::default();
        cache.merge(None, &Location::Native, "codex", None, &known);
        cache.merge(None, &Location::Native, "codex", Some("work"), &known);
        assert!(cache.remove_local(&Location::Native, "codex", Some("work")));
        assert!(!cache.remove_local(&Location::Native, "codex", Some("work")));
        assert_eq!(cache.local.len(), 1);
        assert!(cache.local[0].account.is_none());
    }

    #[test]
    fn claude_limit_event_keeps_plan_and_model_windows_from_the_previous_value() {
        let window = |label: &str, used_percent| RateWindow { label: label.into(), used_percent, window_minutes: None, resets_at_ms: None };
        let known = |at_ms, plan: Option<&str>, windows| UsageState::Known {
            at_ms, snapshot: crate::agent::RateLimitSnapshot { windows, plan: plan.map(str::to_owned) },
        };
        let mut cache = LimitCache::default();
        cache.merge(None, &Location::Native, "claude", None, &known(1, Some("max"), vec![window("7d", 1.), window("Fable 週間", 5.)]));
        cache.merge(None, &Location::Native, "claude", None, &known(2, None, vec![window("5h", 2.), window("7d-overage", 3.)]));
        let UsageState::Known { snapshot, .. } = &cache.local[0].state else { panic!() };
        assert_eq!(snapshot.plan.as_deref(), Some("max"));
        let labels: Vec<_> = snapshot.windows.iter().map(|w| w.label.as_str()).collect();
        assert_eq!(labels, ["5h", "Fable 週間"]);
        cache.merge(None, &Location::Native, "claude", None, &known(3, Some("pro"), vec![window("7d", 4.)]));
        let UsageState::Known { snapshot, .. } = &cache.local[0].state else { panic!() };
        assert_eq!(snapshot.windows.iter().map(|w| w.label.as_str()).collect::<Vec<_>>(), ["7d"]);
        cache.merge(None, &Location::Native, "codex", None, &known(1, Some("Plus"), vec![window("Weekly", 1.)]));
        cache.merge(None, &Location::Native, "codex", None, &known(2, None, vec![window("Weekly", 2.)]));
        let UsageState::Known { snapshot, .. } = &cache.local[1].state else { panic!() };
        assert_eq!(snapshot.plan, None);
    }

    #[test]
    fn usage_history_combined_reports_match_the_separate_collectors() {
        let now = 40 * DAY_SECONDS as u64 * 1_000 + 12_000;
        let day = DAY_SECONDS as u64 * 1_000;
        let record = |at_ms, model: Option<&str>, input, reported| UsageRecord {
            at_ms, model: model.map(str::to_owned), service_tier: None,
            usage: TokenUsage { input, ..TokenUsage::default() }, cost_basis: None, reported,
        };
        let usage = ThreadUsage { records: vec![
            record(now - 31 * day, Some("priced"), 19, None),
            record(now + 20, Some("priced"), 7, None),
            record(now - 29 * day - 12_001, Some("priced"), 11, Some(0.1)),
            record(now - 6 * day - 12_001, Some("priced"), 5, Some(0.2)),
            record(now, None, 3, None),
            record(now + 1, Some("priced"), 23, None),
            record(now, Some("priced"), 2, Some(0.3)),
            record(now, None, 0, None),
        ], limits: None };
        let project = Project { key: "project".into(), name: "Project".into(), detail: Some("path".into()) };
        let keys = [ThreadKey("one".into()), ThreadKey("two".into())];
        let threads = || ["claude", "codex"].into_iter().zip(&keys).map(|(provider, key)| UsageThread {
            key, provider, project: &project, title: provider, tier: Some("fast"), usage: &usage,
        });
        let prefs = ModelPrefs::default();
        let rates = serde_json::from_value(json!({"priced": {"input_cost_per_token": 0.125}})).unwrap();
        let offset = |at| Some(if at >= now - 28 * day { 0 } else { 3_600 });
        let (summary, reports, next) = collect_reports(threads(), now, offset, &prefs, Some(&rates));
        let expected = ModelSummary::collect(threads(), &prefs, Some(&rates));
        assert_eq!(summary.models, expected.models);
        assert_eq!(summary.total, expected.total);
        assert_eq!(next, Some(now + 1));
        for (report, days) in reports.unwrap().into_iter().zip([7, 30]) {
            let expected = UsageReport::collect(threads(), days, now, offset, &prefs, Some(&rates)).unwrap();
            assert_eq!(report, expected);
            assert_eq!(report.days.last().unwrap().total.cost.map(f64::to_bits),
                expected.days.last().unwrap().total.cost.map(f64::to_bits));
        }
        let bad_day = now - 31 * day;
        let offset = |at| (at != bad_day).then_some(0);
        let (summary, reports, next) = collect_reports(threads(), now, offset, &prefs, Some(&rates));
        assert_eq!(reports.unwrap_err(), bad_day);
        assert_eq!(summary.total, expected.total);
        assert_eq!(next, Some(now + 1));
    }

    #[test]
    fn usage_history_compact_log_matches_full_replay_and_fork_prefix() {
        use crate::agent::{ItemPhase, TurnOutcome};
        let dir = tempfile::tempdir().unwrap();
        let id = "fork";
        let turn = |id: &str| id.to_owned();
        let usage = |input| AgentEvent::Usage { usage: TokenUsage { input, ..TokenUsage::default() } };
        let item = |kind, text: String| AgentEvent::Item {
            turn_id: turn("implicit"), item_id: "cmd".into(), phase: ItemPhase::Completed, kind, text,
            exit_code: None, outcome: None,
        };
        let events = [
            AgentEvent::Started { native_session_id: "native".into(), model: "first".into() },
            AgentEvent::RateLimits { snapshot: crate::agent::RateLimitSnapshot { windows: Vec::new(), plan: None } },
            AgentEvent::AvailableCommands { commands: Vec::new() },
            AgentEvent::Delta { turn_id: turn("implicit"), item_id: "cmd".into(),
                stream: DeltaStream::CommandOutput, text: "出力\n\"".repeat(8_000) },
            item(ItemKind::Other { name: "tool_result".into() }, "出力\n\"".repeat(8_000)),
            usage(10),
            AgentEvent::TurnCompleted { turn_id: turn("implicit"), outcome: TurnOutcome::Completed },
            AgentEvent::TurnStarted { turn_id: turn("throw-away") },
            usage(100),
            AgentEvent::TurnReverted { before_turn_id: turn("throw-away"), native_session_id: Some("rewound".into()) },
            AgentEvent::Started { native_session_id: "fork-native".into(), model: "second".into() },
            AgentEvent::Title { title: "Saved title".into() },
            AgentEvent::TurnStarted { turn_id: turn("new") },
            AgentEvent::ReportedUsage { records: vec![crate::session::ReportedUsage {
                request: None, model: "reported".into(), usage: TokenUsage { input: 12, ..TokenUsage::default() },
                cost_usd: Some(serde_json::Number::from_f64(0.25).unwrap()), service_tier: Some("fast".into()),
            }] },
            usage(8),
            AgentEvent::TurnCompleted { turn_id: turn("new"), outcome: TurnOutcome::Completed },
        ];
        let meta = ThreadMeta {
            thread_id: id.into(), agent: "claude".into(), title: Some("Meta title".into()), parent: Some("parent".into()),
            side_session: false, account_profile: None, cwd: None, location: None, native_session_id: None, model: None,
        };
        for (index, event) in events.into_iter().enumerate().rev() {
            let record = |thread: &str| ThreadEvent {
                thread_id: ThreadId(thread.into()), seq: index as u64 + 1, at_ms: 100 + index as u64, event: event.clone(),
            };
            if index < 7 {
                crate::events::append(dir.path(), &record("parent")).unwrap();
            }
            if index >= 7 || inherited_by_fork(&event) {
                crate::events::append(dir.path(), &record(id)).unwrap();
                if index == 4 {
                    crate::events::append(dir.path(), &record(id)).unwrap();
                }
            }
        }
        let full_parent = crate::events::load(dir.path(), "parent").unwrap();
        let full_child = crate::events::load(dir.path(), id).unwrap();
        let parent = UsageLog::load(&crate::events::log_path(dir.path(), "parent").unwrap(), false).unwrap();
        let child = UsageLog::load(&crate::events::log_path(dir.path(), id).unwrap(), true).unwrap();
        let inherited = inherited_prefix(&full_child, &full_parent);
        assert_eq!(inherited, 5);
        assert_eq!(child.prefix.inherited_from(&parent.prefix), inherited);
        let (full_session, full_usage) = from_events(id, Some(&meta), &full_child, inherited);
        let (session, usage) = child.replay(id, Some(&meta));
        assert_eq!(session.id, full_session.id);
        assert_eq!(session.title, full_session.title);
        assert_eq!(session.usage, full_session.usage);
        let compact = usage.after_prefix(inherited);
        assert!(compact.as_ref() == &full_usage);
        assert_eq!(compact.tokens().input, 8);
        assert_eq!(compact.totals("claude", None, &ModelPrefs::default(), None).cost, Some(0.25));
    }

    #[test]
    fn usage_history_prices_mixed_claude_speeds_and_marks_missing_tiers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.jsonl");
        std::fs::write(&path, r#"
{"type":"user","timestamp":1795780800000,"message":{"role":"user","content":"one"}}
{"type":"assistant","timestamp":1795780800001,"requestId":"r1","message":{"id":"m1","model":"claude-test","usage":{"input_tokens":8,"speed":"standard","service_tier":"standard"},"content":[{"type":"text","text":"one"}]}}
{"type":"assistant","timestamp":1795780800002,"requestId":"r1","message":{"id":"m1","model":"claude-test","usage":{"input_tokens":10},"content":[{"type":"text","text":"one"}]}}
{"type":"user","timestamp":1795780800003,"message":{"role":"user","content":"two"}}
{"type":"assistant","timestamp":1795780800004,"requestId":"r2","message":{"id":"m2","model":"claude-test","usage":{"input_tokens":10,"speed":"fast","service_tier":"standard"},"content":[{"type":"text","text":"two"}]}}
{"type":"user","timestamp":1795780800005,"message":{"role":"user","content":"three"}}
{"type":"assistant","timestamp":1795780800006,"requestId":"r3","message":{"id":"m3","model":"claude-test","usage":{"input_tokens":10,"speed":null,"service_tier":null},"content":[{"type":"text","text":"three"}]}}
"#).unwrap();
        let now = 1_795_780_800_010;
        let agent = crate::scan::parsers::parse_jsonl(&path, "claude", now.into(), now.into()).unwrap();
        let session = crate::session::from_agent(&agent);
        let prefs = ModelPrefs::default();
        let rates: Rates = serde_json::from_value(json!({"claude-test": {
            "input_cost_per_token": 0.125, "output_cost_per_token": 0.25,
            "provider_specific_entry": {"fast": 2}
        }})).unwrap();
        let usage = ThreadUsage::from_session(&session);
        assert_eq!(usage.records.len(), 3);
        assert_eq!(usage.records[0].usage.input, 10);
        assert_eq!(usage.records[1].usage.input, 10);
        let quote = |index: usize, thread_tier| {
            usage.records[index].quote("claude", thread_tier, &prefs, Some(&rates)).unwrap()
        };
        assert_eq!(quote(0, Some("fast")), UsageQuote { usd: 1.25, source: PriceSource::Table });
        assert_eq!(quote(1, Some("standard")), UsageQuote { usd: 2.5, source: PriceSource::Table });
        assert_eq!(quote(2, Some("fast")), UsageQuote { usd: 2.5, source: PriceSource::TableThreadTier });
        assert_eq!(quote(2, None), UsageQuote { usd: 1.25, source: PriceSource::TableUnknownTier });

        // 保存履歴でも日別、モデル別、スレッドの見積もりが一致する。
        let mut events = Vec::new();
        let mut push = |event| events.push(ThreadEvent {
            thread_id: ThreadId("mixed".into()),
            seq: events.len() as u64 + 1,
            at_ms: now,
            event,
        });
        push(AgentEvent::Started { native_session_id: "mixed".into(), model: "claude-test".into() });
        for turn in &session.turns {
            let turn_id = turn.index.to_string();
            push(AgentEvent::TurnStarted { turn_id: turn_id.clone() });
            if !turn.reported_usage.is_empty() {
                push(AgentEvent::ReportedUsage { records: turn.reported_usage.clone() });
            }
            push(AgentEvent::Usage { usage: turn.usage.clone().unwrap() });
            push(AgentEvent::TurnCompleted { turn_id, outcome: crate::agent::TurnOutcome::Completed });
        }
        let events = serde_json::from_slice::<Vec<ThreadEvent>>(&serde_json::to_vec(&events).unwrap()).unwrap();
        let (_, replayed) = from_events("mixed", None, &events, 0);
        let key = ThreadKey("mixed".into());
        let project = Project { key: "project".into(), name: "Project".into(), detail: None };
        let thread = || UsageThread {
            key: &key, provider: "claude", project: &project, title: "Mixed", tier: Some("fast"), usage: &replayed,
        };
        let report = UsageReport::collect([thread()], 1, now, |_| Some(0), &prefs, Some(&rates)).unwrap();
        let summary = ModelSummary::collect([thread()], &prefs, Some(&rates));
        let breakdown = replayed.breakdown("claude", Some("fast"), &prefs, Some(&rates));
        assert_eq!(report.total.tokens.input, 30);
        assert_eq!(report.days[0].total, report.total);
        assert_eq!(report.total, summary.total);
        assert_eq!(report.total, breakdown.total);
        assert_eq!(report.total.cost, Some(6.25));
        assert_eq!(report.total.tier_note(), Some("スレッド区分で概算"));
    }
}
