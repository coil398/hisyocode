//! ユーザーの価格と LiteLLM の公開料金表。公開料金表は別スレッドで取得する。

use std::path::PathBuf;
use std::sync::{Arc, Mutex, Once};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hisyocode_core::model_prefs::ModelPrefs;
use hisyocode_core::session::{ReportedUsage, Session, TokenUsage};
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
    model: Option<String>,
    tier: Option<String>,
    turns: Vec<TurnQuote>,
    prefs: ModelPrefs,
    rates: Option<Arc<Value>>,
}

struct TurnQuote {
    usage: Option<TokenUsage>,
    reported: Vec<ReportedUsage>,
    cumulative: CumulativePrice,
}

#[derive(Clone, Copy)]
enum CumulativePrice {
    Empty,
    Known(f64),
    Unknown,
}

impl PriceMemo {
    pub fn get(&mut self, session: &Session, prefs: ModelPrefs) -> Option<f64> {
        let rates = rates();
        let model = &session.model.model;
        let tier = &session.model.service_tier;
        let reusable = self.last.as_ref().is_some_and(|last| {
            let same_rates = match (&last.rates, &rates) {
                (Some(before), Some(after)) => Arc::ptr_eq(before, after),
                (None, None) => true,
                _ => false,
            };
            last.id == session.id.0 && &last.model == model && &last.tier == tier
                && last.prefs == prefs && same_rates
        });
        if !reusable {
            self.last = Some(Quote {
                id: session.id.0.clone(), model: model.clone(), tier: tier.clone(),
                turns: Vec::new(), prefs, rates,
            });
        }
        let quote = self.last.as_mut().unwrap();
        let unchanged = quote.turns.iter().zip(&session.turns)
            .take_while(|(cached, turn)| cached.usage == turn.usage && cached.reported == turn.reported_usage)
            .count();
        quote.turns.truncate(unchanged);
        let mut cumulative = quote.turns.last().map_or(CumulativePrice::Empty, |turn| turn.cumulative);
        for turn in &session.turns[unchanged..] {
            for (model, usage, reported) in hisyocode_core::usage::turn_usage_parts(turn, model.as_deref()) {
                if matches!(cumulative, CumulativePrice::Unknown) {
                    break;
                }
                let cost = model.and_then(|model| hisyocode_core::usage::price_usage(
                    quote.rates.as_deref(), model, &usage, tier.as_deref(), &quote.prefs, reported,
                ));
                cumulative = match (cumulative, cost) {
                    (CumulativePrice::Known(total), Some(cost)) => CumulativePrice::Known(total + cost),
                    (CumulativePrice::Empty, Some(cost)) => CumulativePrice::Known(cost),
                    _ => CumulativePrice::Unknown,
                };
            }
            quote.turns.push(TurnQuote {
                usage: turn.usage.clone(), reported: turn.reported_usage.clone(), cumulative,
            });
        }
        match cumulative {
            CumulativePrice::Known(cost) => Some(cost),
            _ => None,
        }
    }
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
        assert_eq!(memo.get(&session, prefs.clone()), Some(8.));

        append(usage(2_000_000));
        history.refresh().unwrap();
        history.set_window(0..2).unwrap();
        assert_eq!(memo.get(&history.snapshot(None).0, prefs.clone()), Some(9.));

        append(AgentEvent::TurnReverted { before_turn_id: "5".into(), native_session_id: None });
        history.refresh().unwrap();
        let (session, _) = history.snapshot(None);
        assert_eq!(session.usage.input, 5_000_000);
        assert_eq!(memo.get(&session, prefs), Some(5.));
    }
}
