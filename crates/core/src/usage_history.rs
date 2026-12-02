//! 日別の使用量。ターンの累積スナップショットは、再生後の値を一度だけ集計する。

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::agent::location::Location;
use crate::agent::{AgentEvent, LocatedLimit, ProviderId, RateWindow, ThreadEvent, UsageState};
use crate::event_replay::{self, ThreadMeta};
use crate::model_prefs::ModelPrefs;
use crate::session::{Session, Timestamp, TokenUsage, Turn};
use crate::subagents::agy;
use crate::threads::ThreadKey;
use crate::usage::{self, PriceSource, UsageQuote};

const DAY_SECONDS: i64 = 86_400;

#[derive(Clone, PartialEq)]
pub struct UsageRecord {
    at_ms: Timestamp,
    model: Option<String>,
    usage: TokenUsage,
    cost_basis: Option<TokenUsage>,
    reported: Option<f64>,
}

impl UsageRecord {
    fn for_turn<'a>(turn: &'a Turn, model: Option<&'a str>, at_ms: Timestamp) -> impl Iterator<Item = Self> + 'a {
        let mut remaining = turn.usage.clone();
        usage::turn_usage_parts(turn, model).map(move |(model, usage, reported)| {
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
                cost_basis: (counted != usage).then_some(usage),
                usage: counted,
                reported,
            }
        })
    }

    pub fn quote(
        &self, provider: &str, tier: Option<&str>, prefs: &ModelPrefs, rates: Option<&Value>,
    ) -> Option<UsageQuote> {
        let model = self.model.as_deref().unwrap_or("不明");
        let tokens = self.cost_basis.as_ref().unwrap_or(&self.usage);
        if is_agy(provider) {
            let usd = usage::price_litellm(rates?, model, tokens)?;
            return Some(UsageQuote { usd, source: PriceSource::Table });
        }
        usage::quote_usage(rates, model, tokens, tier, prefs, self.reported)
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
    pub fn from_session(session: &Session, provider: &str, prefs: &ModelPrefs, rates: Option<&Value>) -> Self {
        let mut breakdown = Self::default();
        for turn in &session.turns {
            for record in UsageRecord::for_turn(turn, session.model.model.as_deref(), 0) {
                breakdown.add(&record, provider, session.model.service_tier.as_deref(), prefs, rates);
            }
        }
        breakdown
    }

    fn add(&mut self, record: &UsageRecord, provider: &str, tier: Option<&str>, prefs: &ModelPrefs, rates: Option<&Value>) {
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
        let mut records = Vec::new();
        for (turn, stamp) in session.turns.iter().zip(stamps) {
            let Some(stamp) = stamp.as_ref().filter(|stamp| stamp.event_index >= inherited) else {
                continue;
            };
            records.extend(UsageRecord::for_turn(turn, stamp.model.as_deref(), stamp.at_ms));
        }
        Self { records, limits: None }
    }

    pub fn breakdown(&self, provider: &str, tier: Option<&str>, prefs: &ModelPrefs, rates: Option<&Value>) -> ThreadBreakdown {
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
        &self, provider: &str, tier: Option<&str>, prefs: &ModelPrefs, rates: Option<&Value>,
    ) -> Totals {
        let mut totals = Totals::default();
        for record in &self.records {
            totals.add(&record.usage, record.quote(provider, tier, prefs, rates));
        }
        totals
    }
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

    /// Returns true when the persisted observation changes. Unknown results only affect the UI.
    pub fn merge(&mut self, remote: Option<&str>, location: &Location, provider: &str, account: Option<&str>, state: &UsageState) -> bool {
        let limits = match remote {
            Some(host) => self.remotes.entry(host.to_owned()).or_default(),
            None => &mut self.local,
        };
        let provider = if provider == "antigravity" { "agy" } else { provider };
        let at = limit_time(state);
        let current = limits.iter_mut().find(|limit| {
            limit.provider.as_str() == provider && limit.account.as_deref() == account && match (&limit.location, location) {
                (Location::Wsl { distro: saved }, Location::Wsl { distro }) => saved.eq_ignore_ascii_case(distro),
                (saved, location) => saved == location,
            }
        });
        match current {
            Some(limit) if at > limit_time(&limit.state) => limit.state = state.clone(),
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

fn limit_time(state: &UsageState) -> Option<Timestamp> {
    match state {
        UsageState::Known { snapshot, at_ms } if !snapshot.windows.is_empty() => Some(*at_ms),
        _ => None,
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
    let limits = events
        .iter()
        .filter_map(|record| match &record.event {
            AgentEvent::RateLimits { snapshot } => Some((record.at_ms, snapshot)),
            _ => None,
        })
        .max_by_key(|(at, _)| *at)
        .map(|(at_ms, snapshot)| UsageState::Known {
            snapshot: snapshot.clone(),
            at_ms,
        });
    usage.limits = limits;
    (session, usage)
}

pub(crate) fn inherited_by_fork(event: &AgentEvent) -> bool {
    !matches!(event, AgentEvent::RateLimits { .. } | AgentEvent::Subagent { .. }
        | AgentEvent::AvailableCommands { .. })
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
}

impl Totals {
    fn add(&mut self, tokens: &TokenUsage, quote: Option<UsageQuote>) {
        self.tokens.add(tokens);
        if let Some(quote) = quote {
            self.cost = Some(self.cost.unwrap_or_default() + quote.usd);
            self.estimated |= quote.source != PriceSource::Reported;
        } else {
            self.unpriced = true;
        }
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
        rates: Option<&Value>,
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
            .entry(model.unwrap_or("不明").to_owned())
            .or_default()
            .add(tokens, quote);
    }
}

#[derive(Default)]
pub struct Day {
    pub index: i64,
    pub total: Totals,
    pub providers: BTreeMap<String, Totals>,
}

#[derive(Default)]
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
        rates: Option<&Value>,
    ) -> Result<Self, Timestamp> {
        let day_at = |at_ms| local_day(at_ms, utc_offset(at_ms)).ok_or(at_ms);
        let end = day_at(now_ms)? + 1;
        let start = end.saturating_sub_unsigned(days);
        let mut report = Self {
            days: (start..end)
                .map(|index| Day {
                    index,
                    ..Day::default()
                })
                .collect(),
            ..Self::default()
        };
        for thread in threads {
            for record in &thread.usage.records {
                if record.at_ms > now_ms {
                    continue;
                }
                let day = day_at(record.at_ms)?;
                if !(start..end).contains(&day) {
                    continue;
                }
                let model = record.model.as_deref().unwrap_or("不明");
                let quote = record.quote(thread.provider, thread.tier, prefs, rates);
                let day = &mut report.days[(day - start) as usize];
                day.total.add(&record.usage, quote);
                day.providers
                    .entry(thread.provider.into())
                    .or_default()
                    .add(&record.usage, quote);
                report.total.add(&record.usage, quote);
                report
                    .providers
                    .entry(thread.provider.into())
                    .or_default()
                    .add(&record.usage, quote);
                report
                    .models
                    .entry((thread.provider.into(), model.into()))
                    .or_default()
                    .add(&record.usage, quote);
                report
                    .projects
                    .entry(thread.project.clone())
                    .or_default()
                    .add(&record.usage, quote);
                report
                    .threads
                    .entry(thread.key.clone())
                    .or_insert_with(|| (thread.title.into(), Totals::default()))
                    .1
                    .add(&record.usage, quote);
            }
        }
        Ok(report)
    }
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
    let reset = window.resets_at_ms.filter(|&at| at > now_ms).map(|at| {
        let minutes = (at - now_ms).div_ceil(60_000);
        let hours = minutes / 60;
        let remaining = if hours >= 24 {
            format!("{}日 {}時間", hours / 24, hours % 24)
        } else if hours > 0 {
            format!("{hours}時間 {}分", minutes % 60)
        } else if at - now_ms < 60_000 {
            "1分未満".to_string()
        } else {
            format!("{minutes}分")
        };
        format!("あと {remaining}")
    });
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
