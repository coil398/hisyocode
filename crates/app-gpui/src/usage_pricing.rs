//! ユーザーの価格と LiteLLM の公開料金表。公開料金表は別スレッドで取得する。

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hisyocode_core::model_prefs::ModelPrefs;
use hisyocode_core::session::Session;
use hisyocode_core::usage::UsageQuote;
use hisyocode_core::usage_history::{ThreadBreakdown, ThreadUsage, UsageRecord};
use serde_json::Value;

const URL: &str = "https://raw.githubusercontent.com/BerriAI/litellm/main/model_prices_and_context_window.json";
const API_URL: &str = "https://api.github.com/repos/BerriAI/litellm/contents/model_prices_and_context_window.json?ref=main";
const TTL: u64 = 24 * 60 * 60 * 1000;
const REFRESH_FLOOR: Duration = Duration::from_secs(60);

static START: Once = Once::new();
static RATES: Mutex<Option<Arc<Value>>> = Mutex::new(None);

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
    rates: Option<Arc<Value>>,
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

static PREFS: Mutex<Option<(std::time::Instant, Option<SystemTime>, Arc<ModelPrefs>)>> = Mutex::new(None);

/// 設定ファイルは1秒に1回だけ見て、変わるまで読み直さない価格設定。
fn prefs() -> Arc<ModelPrefs> {
    let home = hisyocode_core::sys::home_dir();
    let mut cache = PREFS.lock().unwrap_or_else(|error| error.into_inner());
    if let Some((_, _, prefs)) = cache.as_ref().filter(|(checked, _, _)| checked.elapsed() < std::time::Duration::from_secs(1)) {
        return prefs.clone();
    }
    let modified = std::fs::metadata(hisyocode_core::model_prefs::path(&home)).and_then(|meta| meta.modified()).ok();
    if let Some((checked, _, prefs)) = cache.as_mut().filter(|(_, cached, _)| *cached == modified) {
        *checked = std::time::Instant::now();
        return prefs.clone();
    }
    let prefs = Arc::new(hisyocode_core::model_prefs::load_from(&home));
    *cache = Some((std::time::Instant::now(), modified, prefs.clone()));
    prefs
}

/// ターンの費用（USD）。料金が分からないリクエストが一つでもあれば出さない。
pub(crate) fn turn_cost(session: &Session, turn: &hisyocode_core::session::Turn) -> Option<f64> {
    let provider = crate::session_list::runtime_name(&session.agent);
    if hisyocode_core::usage_history::is_agy(provider) {
        return None;
    }
    let rates = rates();
    let prefs = prefs();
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
            rates.as_deref(), model.unwrap_or(hisyocode_core::usage_history::UNKNOWN_MODEL), &usage, tier.or(thread_tier), &prefs, reported,
        )?;
        total += quote.usd;
        any = true;
    }
    any.then_some(total)
}

pub(crate) fn rates() -> Option<Arc<Value>> {
    RATES.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

fn refresh() {
    let path = hisyocode_core::sys::home_dir().join(".hisyocode").join("usage-model-rates.json");
    let now = now_ms();
    if let Some((fetched_at, document)) = read_cache(&path).filter(|(_, document)| has_rates(document)) {
        *RATES.lock().unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(document));
        if now.saturating_sub(fetched_at) < TTL { return; }
    }
    let client = match reqwest::blocking::Client::builder().timeout(Duration::from_secs(10)).build() {
        Ok(client) => client,
        Err(_) => return,
    };
    let fetched = get_document(&client, URL, "application/json")
        .or_else(|| get_document(&client, API_URL, "application/vnd.github.raw+json"));
    let Some(document) = fetched.filter(has_rates) else { return };
    *RATES.lock().unwrap_or_else(|error| error.into_inner()) = Some(Arc::new(document.clone()));
    let cache = serde_json::json!({ "fetchedAtMs": now, "document": document });
    if let Ok(contents) = serde_json::to_vec(&cache) {
        write_cache(&path, &contents);
    }
}

fn get_document(client: &reqwest::blocking::Client, url: &str, accept: &str) -> Option<Value> {
    let response = client.get(url).header(reqwest::header::ACCEPT, accept).send().ok()?
        .error_for_status().ok()?;
    serde_json::from_reader(response).ok()
}

fn has_rates(document: &Value) -> bool {
    document.as_object().is_some_and(|models| models.values().any(|entry| {
        entry.get("input_cost_per_token").and_then(Value::as_f64).is_some()
            && entry.get("output_cost_per_token").and_then(Value::as_f64).is_some()
    }))
}

fn read_cache(path: &PathBuf) -> Option<(u64, Value)> {
    let cache: Value = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    Some((cache.get("fetchedAtMs")?.as_u64()?, cache.get("document")?.clone()))
}

fn write_cache(path: &PathBuf, bytes: &[u8]) {
    let Some(parent) = path.parent() else { return };
    if std::fs::create_dir_all(parent).is_err() { return; }
    let temp = parent.join("usage-model-rates.json.tmp");
    if std::fs::write(&temp, bytes).is_ok() {
        let _ = std::fs::rename(temp, path);
    }
}

fn now_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|duration| duration.as_millis() as u64).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, ThreadEvent, ThreadId};
    use hisyocode_core::event_replay::{self, History};
    use hisyocode_core::session::TokenUsage;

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
