//! 日別の使用量。ターンの累積スナップショットは、再生後の値を一度だけ集計する。

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::agent::location::Location;
use crate::agent::{AgentEvent, DeltaStream, ItemKind, ItemOutcome, ItemPhase, LocatedLimit, ProviderId, RateWindow, ThreadEvent, ThreadId, UsageState};
use crate::event_replay::{self, ThreadMeta};

use crate::providers::model_prefs::ModelPrefs;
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
        UsageRecord::for_turn(turn, self.model.as_deref(), self.at_ms).enumerate().map(|(i, mut record)| {
            if let Some(&(at_ms, _)) = self.requests.get(i) {
                record.at_ms = at_ms;
            }
            record
        })
    }

    fn record_index(&self, i: usize) -> usize {
        self.requests.get(i).map_or(self.event_index, |&(_, index)| index)
    }
}

#[derive(Default, PartialEq)]
pub struct ThreadUsage {
    pub records: Vec<UsageRecord>,
    pub limits: Option<UsageState>,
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
        let records = stamped_turns(&session.turns, stamps)
            .flat_map(|(turn, stamp)| stamp.records(turn).enumerate()
                .filter_map(move |(i, record)| (stamp.record_index(i) >= inherited).then_some(record)))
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
}

fn stamped_turns<'a>(
    turns: &'a [Turn], stamps: &'a [Option<event_replay::UsageStamp>],
) -> impl Iterator<Item = (&'a Turn, &'a event_replay::UsageStamp)> {
    turns.iter().zip(stamps).filter_map(|(turn, stamp)| Some((turn, stamp.as_ref()?)))
}

pub fn is_agy(provider: &str) -> bool {
    matches!(provider, "agy" | "antigravity")
}

const AGY_DISTRO_FAILURE_TTL: std::time::Duration = std::time::Duration::from_secs(30);
/// スレッドの記録が止まってから、Antigravity の記録が書き終わるまでの余裕。
const AGY_SETTLE: std::time::Duration = std::time::Duration::from_secs(30);
/// スレッドの記録が変わらない会話を見直す間隔。アプリの外で続けた会話はこの間隔で反映する。
const AGY_RECHECK: std::time::Duration = std::time::Duration::from_secs(600);

struct AgyEntry {
    used: std::time::Instant,
    reader: agy::Reader,
    records: Vec<UsageRecord>,
    /// 最後まで読めたときの時刻と、そのときのスレッドの記録。
    checked: Option<(std::time::Instant, UsageFileStamp)>,
}

impl AgyEntry {
    /// WSL 越しでは変化を確かめるだけでも 1 件に数十ミリ秒かかるので、変わりようのない会話は確かめない。
    fn is_current(&self, log: Option<&UsageFileStamp>, now: std::time::Instant) -> bool {
        self.checked.as_ref().is_some_and(|(at, checked)| {
            log == Some(checked) && now.saturating_duration_since(*at) < AGY_RECHECK
        })
    }
}

/// 会話ごとの読み取り位置と使用量。集計は毎回すべての会話を順に読むので、件数で古い順に捨てると
/// 上限を超えたときに全件を先頭から読み直すことになる。減らすのは `trim` を呼ぶ側が決める。
#[derive(Default)]
pub struct AgyCache {
    readers: BTreeMap<(PathBuf, Option<String>, String), AgyEntry>,
    failed_distros: BTreeMap<(PathBuf, String), std::time::Instant>,
}

impl AgyCache {
    pub fn trim(&mut self, limit: usize) -> usize {
        let excess = self.readers.len().saturating_sub(limit);
        if excess != 0 {
            let mut oldest: Vec<_> = self.readers.iter().map(|(key, entry)| (entry.used, key.clone())).collect();
            oldest.sort_unstable_by_key(|(used, _)| *used);
            for (_, key) in oldest.into_iter().take(excess) {
                self.readers.remove(&key);
            }
        }
        excess
    }

    /// `log` はこの会話を持つスレッドの記録。渡すと、記録が変わらない間は前に読んだ値を返す。
    pub fn read(
        &mut self, home: &Path, location: &Location, native_id: &str, log: Option<&UsageFileStamp>,
    ) -> Vec<UsageRecord> {
        self.read_with(
            home,
            location,
            native_id,
            log,
            std::time::Instant::now(),
            agy::Reader::open_usage,
            |error| crate::dlog::err("agy.usage.open", &format!("conversation={native_id} {error}")),
        )
    }

    fn read_with(
        &mut self,
        home: &Path,
        location: &Location,
        native_id: &str,
        log: Option<&UsageFileStamp>,
        now: std::time::Instant,
        open: impl FnOnce(&Path, &Location, &str) -> Result<agy::Reader, String>,
        on_error: impl FnOnce(&str),
    ) -> Vec<UsageRecord> {
        use std::collections::btree_map::Entry;
        let distro = match location {
            Location::Native => None,
            Location::Wsl { distro } => Some(distro.to_ascii_lowercase()),
        };
        let entry = match self.readers.entry((home.to_owned(), distro.clone(), native_id.to_owned())) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) => {
                let distro_key = distro.map(|distro| (home.to_owned(), distro));
                if let Some(ref distro_key) = distro_key {
                    if let Some(&failed_at) = self.failed_distros.get(distro_key) {
                        if now.saturating_duration_since(failed_at) < AGY_DISTRO_FAILURE_TTL {
                            return Vec::new();
                        }
                        self.failed_distros.remove(distro_key);
                    }
                }
                match open(home, location, native_id) {
                    Ok(reader) => {
                        if let Some(ref distro_key) = distro_key {
                            self.failed_distros.remove(distro_key);
                        }
                        entry.insert(AgyEntry { used: now, reader, records: Vec::new(), checked: None })
                    }
                    Err(error) => {
                        if let Some(distro_key) = distro_key {
                            if agy::is_conversation_id(native_id) {
                                self.failed_distros.retain(|_, failed_at| {
                                    now.saturating_duration_since(*failed_at) < AGY_DISTRO_FAILURE_TTL
                                });
                                self.failed_distros.insert(distro_key, now);
                            }
                        }
                        on_error(&error);
                        return Vec::new();
                    }
                }
            }
        };
        entry.used = now;
        if entry.is_current(log, now) {
            return entry.records.clone();
        }
        // 読み始める前に決める。読んでいる間に増えた分は次に読む。
        let settled = log.filter(|log| {
            std::time::SystemTime::now().duration_since(log.modified).is_ok_and(|age| age >= AGY_SETTLE)
        });
        let mut records = Vec::new();
        let complete = entry.reader.read_usage(|step| records.push(UsageRecord {
            at_ms: step.at_ms,
            model: step.model.clone(),
            service_tier: None,
            usage: step.tokens.clone(),
            cost_basis: None,
            reported: None,
        }));
        entry.checked = settled.filter(|_| complete).map(|log| (now, log.clone()));
        entry.records.clone_from(&records);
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
            Some(limit) if at > limit_time(&limit.state)
                && !(provider == "codex" && state.older_codex_week_than(&limit.state)) => {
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
pub struct ForkPrefix(Arc<Vec<ForkEvent>>);

#[derive(Clone)]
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

struct UsageLog {
    events: Vec<ThreadEvent>,
    prefix: ForkPrefix,
}

impl UsageLog {
    /// Full replay keeps implicit/legacy turns, model changes, reverts and limits.
    /// Conversation bodies that cannot affect usage or the source title are elided.
    fn load(path: &Path, has_title: bool) -> io::Result<Self> {
        let file = File::open(path)?;
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let mut encoded = Vec::new();
        let mut events = Vec::new();
        while reader.read_line(&mut line)? != 0 {
            events.extend(fingerprinted_event(&line, has_title, &mut encoded)?);
            line.clear();
        }
        crate::events::order_generations(
            &mut events,
            |(event, _)| event,
        );
        events.dedup_by(|(a, a_prefix), (b, b_prefix)| a.seq == b.seq && a_prefix.digest == b_prefix.digest);
        let (events, prefix): (Vec<_>, Vec<_>) = events.into_iter().unzip();
        Ok(Self { events, prefix: ForkPrefix(Arc::new(prefix)) })
    }

    fn replay(self, id: &str, meta: Option<&ThreadMeta>) -> (Session, StampedUsage) {
        let mut stamps = Vec::new();
        let session = event_replay::replay_events(id, meta, &self.events, Some(&mut stamps));
        let mut limits = None;
        for event in &self.events {
            observe_limits(&mut limits, event);
        }
        let usage = StampedUsage::new(&session.turns, &stamps, limits, meta);
        (session, usage)
    }
}

fn fingerprinted_event(
    line: &str, has_title: bool, encoded: &mut Vec<u8>,
) -> io::Result<Option<(ThreadEvent, ForkEvent)>> {
    let Some((mut event, body)) = usage_event(line) else { return Ok(None) };
    encoded.clear();
    // Hash typed values so field order, legacy defaults and JSON escapes
    // have the same equality as the ordinary event reader.
    event.event.serialize(&mut serde_json::Serializer::with_formatter(
        &mut *encoded, EventFingerprintFormatter,
    ))?;
    let mut digest = Sha256::new();
    digest.update(&*encoded);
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
    Ok(Some((event, prefix)))
}

/// 本文を捨てる間隔。長い会話の本文をすべてメモリに載せないため。
const FORGET_EVERY: usize = 4_096;
const TAIL_ANCHOR: usize = 128;

/// スレッド 1 件の記録を読む。実行中の Codex の記録は数百 MB まで伸びるので、増えた分だけを読む。
#[derive(Default)]
pub struct UsageReader {
    pub prefix: ForkPrefix,
    tail: Option<UsageTail>,
}

struct UsageTail {
    replay: event_replay::UsageReplay,
    identity: (u64, u64),
    offset: u64,
    /// `offset` の直前の内容。書き換えられた記録を続きから読まないように照合する。
    anchor: Vec<u8>,
    last_seq: Option<u64>,
}

impl UsageReader {
    /// `resume` はスレッドの情報が前回から変わっていないとき。読めなければ `prefix` は前の値を保つ。
    pub fn read(
        &mut self, path: &Path, id: &str, meta: Option<&ThreadMeta>, resume: bool,
    ) -> io::Result<(Session, StampedUsage)> {
        let tail = self.tail.take().filter(|_| resume);
        let has_title = meta.is_some_and(|meta| meta.title.is_some());
        if let Some(meta) = meta.filter(|meta| has_title && meta.agent == "codex") {
            let mut file = File::open(path)?;
            let identity = event_replay::file_identity(&file, &file.metadata()?)?;
            let read = match tail {
                Some(mut tail) if tail.identity == identity && tail.anchor_matches(&mut file)? => {
                    let prefix = Arc::make_mut(&mut self.prefix.0);
                    tail.read(&mut file, prefix)?.then_some(tail)
                }
                _ => {
                    file.seek(SeekFrom::Start(0))?;
                    let mut tail = UsageTail {
                        replay: event_replay::UsageReplay::new(id, meta), identity, offset: 0,
                        anchor: Vec::new(), last_seq: None,
                    };
                    let mut prefix = Vec::new();
                    tail.read(&mut file, &mut prefix)?.then(|| {
                        self.prefix = ForkPrefix(Arc::new(prefix));
                        tail
                    })
                }
            };
            if let Some(tail) = read {
                let replay = &tail.replay;
                let usage = StampedUsage::new(replay.turns(), &replay.stamps, replay.limits.clone(), Some(meta));
                let session = replay.header();
                self.tail = Some(tail);
                return Ok((session, usage));
            }
        }
        let log = UsageLog::load(path, has_title)?;
        self.prefix = log.prefix.clone();
        Ok(log.replay(id, meta))
    }
}

impl UsageTail {
    fn anchor_matches(&self, file: &mut File) -> io::Result<bool> {
        if file.metadata()?.len() < self.offset {
            return Ok(false);
        }
        let mut bytes = vec![0; self.anchor.len()];
        file.seek(SeekFrom::Start(self.offset - bytes.len() as u64))?;
        file.read_exact(&mut bytes)?;
        Ok(bytes == self.anchor)
    }

    /// `file` の今の位置から終わりまで読む。並べ替えが要る記録なら `false`。
    fn read(&mut self, file: &mut File, prefix: &mut Vec<ForkEvent>) -> io::Result<bool> {
        let mut reader = BufReader::new(file);
        let mut line = String::new();
        let mut encoded = Vec::new();
        let mut applied = 0;
        while reader.read_line(&mut line)? != 0 {
            let event = fingerprinted_event(&line, true, &mut encoded)?;
            // 書きかけの行は、書き終わってから読む。
            if event.is_none() && !line.ends_with('\n') {
                break;
            }
            if let Some((event, fork)) = event {
                if self.last_seq.is_some_and(|last| event.seq < last) {
                    return Ok(false);
                }
                let repeated = self.last_seq == Some(event.seq)
                    && prefix.last().is_some_and(|last| last.digest == fork.digest);
                if !repeated {
                    self.replay.apply(&event);
                    self.last_seq = Some(event.seq);
                    prefix.push(fork);
                    applied += 1;
                    if applied % FORGET_EVERY == 0 {
                        self.replay.forget_items();
                    }
                }
            }
            self.offset += line.len() as u64;
            let tail = &line.as_bytes()[line.len().saturating_sub(TAIL_ANCHOR)..];
            let discard = (self.anchor.len() + tail.len()).saturating_sub(TAIL_ANCHOR);
            self.anchor.drain(..discard);
            self.anchor.extend_from_slice(tail);
            line.clear();
        }
        self.replay.forget_items();
        Ok(true)
    }
}

pub struct StampedUsage {
    full: Arc<ThreadUsage>,
    // In turn order. A late usage update can stamp an earlier turn.
    event_indices: Vec<usize>,
}

impl StampedUsage {
    fn new(
        turns: &[Turn], stamps: &[Option<event_replay::UsageStamp>], limits: Option<UsageState>,
        meta: Option<&ThreadMeta>,
    ) -> Self {
        let track_prefix = meta.is_some_and(|meta| meta.parent.is_some());
        let mut event_indices = Vec::new();
        let mut records = Vec::new();
        for (turn, stamp) in stamped_turns(turns, stamps) {
            for (i, record) in stamp.records(turn).enumerate() {
                records.push(record);
                if track_prefix {
                    event_indices.push(stamp.record_index(i));
                }
            }
        }
        Self { full: Arc::new(ThreadUsage { records, limits }), event_indices }
    }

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

#[cfg(test)]
mod tests;

#[cfg(test)]
mod agy_cache_tests {
    use super::*;

    #[test]
    fn agy_cache_keeps_every_conversation_between_passes() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = AgyCache::default();
        let mut opens = 0;
        for _ in 0..2 {
            for n in 0..200 {
                cache.read_with(
                    home.path(), &Location::Native, &format!("00000000-0000-0000-0000-{n:012}"), None,
                    std::time::Instant::now(),
                    |home, location, id| {
                        opens += 1;
                        agy::Reader::open_usage(home, location, id)
                    },
                    |error| panic!("{error}"),
                );
            }
        }
        assert_eq!(opens, 200);
        assert_eq!(cache.trim(4), 196);
    }

    #[test]
    fn agy_cache_skips_conversations_whose_thread_log_is_unchanged() {
        const ID: &str = "00000000-0000-0000-0000-000000000001";
        let home = tempfile::tempdir().unwrap();
        let logs = home.path().join(".gemini/antigravity-cli/brain").join(ID).join(".system_generated/logs");
        std::fs::create_dir_all(&logs).unwrap();
        let transcript = logs.join("transcript.jsonl");
        let step = |output: u32| format!(
            "{{\"type\":\"PLANNER_RESPONSE\",\"created_at\":\"2026-11-29T00:06:00Z\",\"model\":\"m\",\"output_tokens\":{output}}}\n"
        );
        let append = |output| {
            use std::io::Write;
            std::fs::OpenOptions::new().create(true).append(true).open(&transcript).unwrap()
                .write_all(step(output).as_bytes()).unwrap();
        };
        let thread = home.path().join("thread.jsonl");
        let stamp = |text: &str, age: std::time::Duration| {
            std::fs::write(&thread, text).unwrap();
            std::fs::File::options().write(true).open(&thread).unwrap()
                .set_modified(std::time::SystemTime::now() - age).unwrap();
            UsageFileStamp::read(&thread).unwrap()
        };
        let mut cache = AgyCache::default();
        let t0 = std::time::Instant::now();
        let mut count = |log: &UsageFileStamp, now| cache.read_with(
            home.path(), &Location::Native, ID, Some(log), now, agy::Reader::open_usage, |error| panic!("{error}"),
        ).len();

        // 記録が止まった直後は、遅れて書かれる分があるので毎回確かめる。
        let running = stamp("a", std::time::Duration::ZERO);
        append(1);
        assert_eq!(count(&running, t0), 1);
        append(2);
        assert_eq!(count(&running, t0), 2);

        // 止まってから時間がたったスレッドは、間隔が来るまで確かめない。
        let idle = stamp("ab", AGY_SETTLE * 2);
        assert_eq!(count(&idle, t0), 2);
        append(3);
        assert_eq!(count(&idle, t0 + AGY_RECHECK / 2), 2);
        assert_eq!(count(&idle, t0 + AGY_RECHECK), 3);

        // スレッドの記録が変わったら、すぐ確かめる。
        append(4);
        let resumed = stamp("abc", AGY_SETTLE * 2);
        assert_eq!(count(&resumed, t0 + AGY_RECHECK), 4);
    }

    #[test]
    fn agy_cache_deduplicates_failed_wsl_distro_opens_within_ttl() {
        let home = tempfile::tempdir().unwrap();
        let mut cache = AgyCache::default();
        let ubuntu = Location::Wsl { distro: "Ubuntu".into() };
        let ubuntu_lower = Location::Wsl { distro: "ubuntu".into() };
        let debian = Location::Wsl { distro: "Debian".into() };
        let id_a = "00000000-0000-0000-0000-000000000001";
        let id_b = "00000000-0000-0000-0000-000000000002";
        let t0 = std::time::Instant::now();
        let mut opens = 0;
        let mut errors = 0;

        for (location, id) in [(&ubuntu, id_a), (&ubuntu_lower, id_b)] {
            assert!(cache.read_with(
                home.path(),
                location,
                id,
                None,
                t0,
                |_, _, _| {
                    opens += 1;
                    Err("wsl.exe timed out".into())
                },
                |_| errors += 1,
            ).is_empty());
        }
        assert_eq!((opens, errors), (1, 1));

        // Invalid conversation ID does not poison another distro.
        assert!(cache.read_with(
            home.path(),
            &debian,
            "not-a-uuid",
            None,
            t0,
            |_, _, _| {
                opens += 1;
                Err("invalid uuid".into())
            },
            |_| errors += 1,
        ).is_empty());
        assert_eq!((opens, errors), (2, 2));
        assert!(cache.read_with(
            home.path(),
            &debian,
            id_a,
            None,
            t0,
            |_, _, _| {
                opens += 1;
                Err("debian down".into())
            },
            |_| errors += 1,
        ).is_empty());
        assert_eq!((opens, errors), (3, 3));

        // After TTL expires, the distro is retried and cleared on success.
        let t1 = t0 + AGY_DISTRO_FAILURE_TTL;
        assert!(cache.read_with(
            home.path(),
            &ubuntu,
            id_a,
            None,
            t1,
            |home, _, id| {
                opens += 1;
                agy::Reader::open_usage(home, &Location::Native, id)
            },
            |_| errors += 1,
        ).is_empty());
        assert_eq!((opens, errors), (4, 3));
        assert!(!cache.failed_distros.contains_key(&(home.path().to_owned(), "ubuntu".to_owned())));
    }
}
