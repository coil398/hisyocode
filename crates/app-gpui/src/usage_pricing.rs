//! ユーザーの価格と LiteLLM の公開料金表。公開料金表は別スレッドで取得する。

use hisyocode_core::sys::now_ms;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, Instant, SystemTime};

use hisyocode_core::providers::model_prefs::ModelPrefs;
use hisyocode_core::session::Session;
use hisyocode_core::usage::UsageQuote;
use hisyocode_core::usage::Rates;
use hisyocode_core::usage::usage_history::{ThreadBreakdown, ThreadUsage, UsageRecord};
use serde::{Deserialize, Serialize};

const URL: &str = "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const API_URL: &str = "https://api.github.com/repos/BerriAI/litellm/contents/model_prices_and_context_window.json?ref=main";
const TTL: u64 = 24 * 60 * 60 * 1000;
const REFRESH_FLOOR: Duration = Duration::from_secs(60);

static START: Once = Once::new();
static RATES: Mutex<Option<Arc<Rates>>> = Mutex::new(None);
static CACHE_STATE: Mutex<Option<CacheState>> = Mutex::new(None);

#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheFingerprint {
    len: u64,
    modified: SystemTime,
}

#[derive(Clone, Copy)]
struct CacheState {
    fingerprint: CacheFingerprint,
    fetched_at: u64,
}

#[derive(Serialize)]
struct RatesCache<'a> {
    #[serde(rename = "fetchedAtMs")]
    fetched_at_ms: u64,
    document: &'a Rates,
}

#[derive(Deserialize)]
struct RatesCacheOwned {
    #[serde(rename = "fetchedAtMs")]
    fetched_at_ms: u64,
    document: Rates,
}

pub fn start_refresh() {
    START.call_once(|| {
        std::thread::spawn(|| loop {
            refresh();
            std::thread::sleep(REFRESH_FLOOR);
        });
    });
}

#[derive(Default)]
pub(crate) struct PriceMemo {
    last: Option<Quote>,
}

struct Quote {
    id: String,
    provider: String,
    tier: Option<String>,
    records: Vec<(UsageRecord, Option<UsageQuote>)>,
    prefs: ModelPrefs,
    rates: Option<Arc<Rates>>,
    breakdown: Arc<ThreadBreakdown>,
}

impl PriceMemo {
    pub fn get(&mut self, session: &Session, history: Option<Arc<ThreadUsage>>, prefs: ModelPrefs) -> Arc<ThreadBreakdown> {
        let rates = rates();
        let tier = &session.model.service_tier;
        let provider = crate::session_list::runtime_name(&session.agent);
        let reusable = self.last.as_ref().is_some_and(|last| {
            let same_rates = match (&last.rates, &rates) {
                (Some(before), Some(after)) => Arc::ptr_eq(before, after),
                (None, None) => true,
                _ => false,
            };
            last.id == session.id.0 && last.provider == provider && &last.tier == tier
                && last.prefs == prefs && same_rates
        });
        if !reusable {
            self.last = Some(Quote {
                id: session.id.0.clone(), provider: provider.to_owned(), tier: tier.clone(),
                records: Vec::new(), prefs, rates, breakdown: Arc::default(),
            });
        }
        let quote = self.last.as_mut().unwrap();
        let history = history.unwrap_or_else(|| Arc::new(ThreadUsage::from_session(session)));
        let unchanged = quote.records.iter().zip(&history.records)
            .take_while(|((previous, _), next)| previous == *next).count();
        if unchanged == quote.records.len() && unchanged == history.records.len() {
            return quote.breakdown.clone();
        }
        quote.records.truncate(unchanged);
        quote.records.extend(history.records[unchanged..].iter().map(|record| {
            let cost = record.quote(provider, tier.as_deref(), &quote.prefs, quote.rates.as_deref());
            (record.clone(), cost)
        }));
        let mut breakdown = ThreadBreakdown::default();
        for (record, cost) in &quote.records {
            breakdown.add_quote(record, *cost);
        }
        quote.breakdown = Arc::new(breakdown);
        quote.breakdown.clone()
    }
}

#[derive(Default)]
struct TurnPrices {
    current: Option<(Option<CacheFingerprint>, Arc<ModelPrefs>)>,
    checked: Option<Instant>,
    loading: bool,
}

impl gpui::Global for TurnPrices {}

/// 描画は最後に取得した価格を使い、初回は価格が届いてから費用を出す。
fn prefs(home: &std::path::Path, cx: &mut gpui::Context<crate::root::RootView>) -> Option<Arc<ModelPrefs>> {
    let now = cx.background_executor().now();
    let cache = cx.default_global::<TurnPrices>();
    let current = cache.current.as_ref().map(|(_, prefs)| prefs.clone());
    if cache.loading || cache.checked.is_some_and(|checked| now - checked < Duration::from_secs(1)) {
        return current;
    }
    cache.loading = true;
    let previous = cache.current.as_ref().map(|(stamp, _)| *stamp);
    let home = home.to_owned();
    let read = cx.background_executor().spawn(async move {
        let _span = hisyocode_core::dlog::slow("usage.turn_prices");
        let stamp = cache_file_state(&hisyocode_core::providers::model_prefs::path(&home));
        (previous != Some(stamp)).then(|| (stamp, Arc::new(hisyocode_core::providers::model_prefs::load_from(&home))))
    });
    let view = cx.entity_id();
    cx.spawn(async move |_, cx| {
        let update = read.await;
        let _ = cx.update(|cx| {
            let now = cx.background_executor().now();
            let cache = cx.global_mut::<TurnPrices>();
            cache.loading = false;
            cache.checked = Some(now);
            if let Some(update) = update {
                cache.current = Some(update);
                cx.notify(view);
            }
        });
    }).detach();
    current
}

/// ターンの費用（USD）。料金が分からないリクエストが一つでもあれば出さない。
pub(crate) fn turn_cost(
    session: &Session, turn: &hisyocode_core::session::Turn, cx: &mut gpui::Context<crate::root::RootView>,
) -> Option<f64> {
    let provider = crate::session_list::runtime_name(&session.agent);
    if hisyocode_core::usage::usage_history::is_agy(provider) {
        return None;
    }
    let rates = rates();
    let prefs = prefs(&hisyocode_core::sys::home_dir(), cx)?;
    let thread_tier = session.model.service_tier.as_deref().filter(|tier| {
        matches!(*tier, "standard" | "default" | "fast" | "priority" | "ultrafast")
    });
    let mut total = 0.;
    let mut any = false;
    for (model, usage, reported, tier) in hisyocode_core::usage::turn_usage_parts(turn, session.model.model.as_deref()) {
        if usage == hisyocode_core::session::TokenUsage::default() && reported.is_none() {
            continue;
        }
        let quote = hisyocode_core::usage::quote_usage(
            rates.as_deref(), model.unwrap_or(hisyocode_core::usage::usage_history::UNKNOWN_MODEL), &usage, tier.or(thread_tier), &prefs, reported,
        )?;
        total += quote.usd;
        any = true;
    }
    any.then_some(total)
}

pub(crate) fn rates() -> Option<Arc<Rates>> {
    RATES.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

fn refresh() {
    let path = hisyocode_core::sys::home_dir().join(".hisyocode").join("usage-model-rates.json");
    let now = now_ms();
    let file_state = cache_file_state(&path);
    let previous = *CACHE_STATE.lock().unwrap_or_else(|error| error.into_inner());
    let unchanged = file_state.zip(previous).is_some_and(|(file, previous)| {
        file == previous.fingerprint
    });
    let fetched_at = previous.map(|state| state.fetched_at);
    if unchanged && fetched_at.is_some_and(|fetched_at| now.saturating_sub(fetched_at) < TTL) {
        return;
    }
    if !unchanged {
        if let Some((cache_fetched_at, document)) = read_cache(&path).filter(|(_, document)| document.has_rates()) {
            *RATES.lock().unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(document));
            if let Some(file) = file_state {
                *CACHE_STATE.lock().unwrap_or_else(|error| error.into_inner()) = Some(CacheState { fingerprint: file, fetched_at: cache_fetched_at });
            }
            if now.saturating_sub(cache_fetched_at) < TTL { return; }
        }
    }
    let client = match reqwest::blocking::Client::builder().timeout(Duration::from_secs(10)).build() {
        Ok(client) => client,
        Err(_) => return,
    };
    let fetched = get_document(&client, URL, "application/json")
        .or_else(|| get_document(&client, API_URL, "application/vnd.github.raw+json"));
    let Some(document) = fetched.filter(Rates::has_rates) else { return };
    if let Ok(contents) = serde_json::to_vec(&RatesCache { fetched_at_ms: now, document: &document }) {
        write_cache(&path, &contents);
    }
    let state = cache_file_state(&path).or(file_state).map(|fingerprint| CacheState { fingerprint, fetched_at: now });
    *RATES.lock().unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(document));
    *CACHE_STATE.lock().unwrap_or_else(|error| error.into_inner()) = state;
}

fn get_document(client: &reqwest::blocking::Client, url: &str, accept: &str) -> Option<Rates> {
    let response = client.get(url).header(reqwest::header::ACCEPT, accept).send().ok()?
        .error_for_status().ok()?;
    serde_json::from_reader(response).ok()
}

fn cache_file_state(path: &PathBuf) -> Option<CacheFingerprint> {
    let metadata = std::fs::metadata(path).ok()?;
    Some(CacheFingerprint { len: metadata.len(), modified: metadata.modified().ok()? })
}

fn read_cache(path: &PathBuf) -> Option<(u64, Rates)> {
    let cache: RatesCacheOwned = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some((cache.fetched_at_ms, cache.document))
}

fn write_cache(path: &PathBuf, bytes: &[u8]) {
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() { return; }
    let temp = parent.join("usage-model-rates.json.tmp");
    if std::fs::write(&temp, bytes).is_ok() {
        let _ = std::fs::rename(temp, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, ThreadEvent, ThreadId};
    use hisyocode_core::event_replay::{self, History};
    use hisyocode_core::session::TokenUsage;

    #[gpui::test]
    fn message_prices_use_the_last_result_while_the_settings_file_is_loading(cx: &mut gpui::TestAppContext) {
        use gpui::AppContext;
        use hisyocode_core::providers::model_prefs::set_price;

        let home = tempfile::tempdir().unwrap();
        let view = cx.new(|_| crate::root::RootView::with_sessions(Vec::new()));
        let prices = |cx: &mut gpui::TestAppContext| view.update(cx, |_, cx| prefs(home.path(), cx));
        let first = set_price(home.path(), "example", "1", "2", None, None).unwrap();
        assert!(prices(cx).is_none());
        cx.run_until_parked();
        assert_eq!(prices(cx).as_deref(), Some(&first));

        let next = set_price(home.path(), "example", "100", "200", None, None).unwrap();
        cx.executor().advance_clock(Duration::from_secs(2));
        assert_eq!(prices(cx).as_deref(), Some(&first));
        cx.run_until_parked();
        assert_eq!(prices(cx).as_deref(), Some(&next));
    }

    #[test]
    fn rates_deserialization_keeps_only_prices_and_fast_multiplier() {
        let document = serde_json::json!({
            "claude-fixture": {
                "input_cost_per_token": 0.00001,
                "output_cost_per_token": 0.00002,
                "cache_read_input_token_cost": 0.000003,
                "cache_creation_input_token_cost": 0.000012,
                "input_cost_per_token_priority": 0.00003,
                "output_cost_per_token_priority": 0.00004,
                "input_cost_per_token_ultrafast": 0.00005,
                "output_cost_per_token_ultrafast": 0.00006,
                "provider_specific_entry": { "fast": 1.5, "irrelevant": true },
                "max_tokens": 200000,
                "litellm_provider": "anthropic",
                "supports_vision": true
            },
            "empty-entry": { "max_tokens": 4096 },
            "not-an-object": 7
        });
        let rates: Rates = serde_json::from_value(document).unwrap();
        let usage = TokenUsage { input: 10, cached_input: 20, cache_write: 30, output: 40, ..Default::default() };
        assert!(rates.has_rates());
        assert!(hisyocode_core::usage::price_litellm(&rates, "claude-fixture", &usage).is_some());
        for tier in ["priority", "ultrafast"] {
            assert!(hisyocode_core::usage::price_litellm_tier(&rates, "claude-fixture", &usage, Some(tier)).is_some());
        }
        let serialized = serde_json::to_value(&rates).unwrap();
        let model = serialized["claude-fixture"].as_object().unwrap();
        assert!(!model.contains_key("max_tokens"));
        assert!(!model.contains_key("litellm_provider"));
        assert!(!model.contains_key("supports_vision"));
        assert_eq!(serialized["empty-entry"], serde_json::json!({}));
        assert!(!serialized.as_object().unwrap().contains_key("not-an-object"));
    }

    #[test]
    fn incremental_price_survives_eviction_replacement_and_revert() {
        let home = tempfile::tempdir().unwrap();
        let id = "price-test";
        let mut seq = 0;
        let mut append = |event| {
            seq += 1;
            event_replay::append(home.path(), &ThreadEvent {
                thread_id: ThreadId(id.into()), seq, at_ms: seq, event,
            }).unwrap();
        };
        let prefs: ModelPrefs = serde_json::from_value(serde_json::json!({
            "prices": {"fixture-price": {"input": "1", "output": "2"}}
        })).unwrap();
        append(AgentEvent::Started { native_session_id: id.into(), model: "fixture-price".into() });
        let usage = |input| AgentEvent::Usage { usage: TokenUsage { input, ..Default::default() } };
        for index in 0..8 {
            append(AgentEvent::TurnStarted { turn_id: index.to_string() });
            append(usage(1_000_000));
        }
        let mut history = History::new(home.path(), id);
        history.refresh().unwrap();
        history.set_window(0..0).unwrap();
        let (session, stubs) = history.snapshot(None);
        assert!(stubs.contains_key(&0));
        let mut memo = PriceMemo::default();
        assert_eq!(memo.get(&session, Some(Arc::new(history.thread_usage())), prefs.clone()).total.cost, Some(8.));

        append(usage(2_000_000));
        history.refresh().unwrap();
        history.set_window(0..2).unwrap();
        assert_eq!(memo.get(&history.snapshot(None).0, Some(Arc::new(history.thread_usage())), prefs.clone()).total.cost, Some(9.));

        append(AgentEvent::TurnReverted { before_turn_id: "5".into(), native_session_id: None });
        history.refresh().unwrap();
        let (session, _) = history.snapshot(None);
        assert_eq!(session.usage.input, 5_000_000);
        assert_eq!(memo.get(&session, Some(Arc::new(history.thread_usage())), prefs).total.cost, Some(5.));
    }
}
