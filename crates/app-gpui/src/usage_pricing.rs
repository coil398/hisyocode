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
    usage: Vec<(Option<TokenUsage>, Vec<ReportedUsage>)>,
    prefs: ModelPrefs,
    rates: Option<Arc<Value>>,
    price: Option<f64>,
}

impl PriceMemo {
    pub fn get(&mut self, session: &Session, prefs: ModelPrefs) -> Option<f64> {
        let rates = RATES.lock().unwrap_or_else(|error| error.into_inner()).clone();
        let model = &session.model.model;
        let tier = &session.model.service_tier;
        if let Some(last) = &self.last {
            let same_rates = match (&last.rates, &rates) {
                (Some(before), Some(after)) => Arc::ptr_eq(before, after),
                (None, None) => true,
                _ => false,
            };
            if last.id == session.id.0 && &last.model == model && &last.tier == tier
                && last.prefs == prefs && same_rates && last.usage.len() == session.turns.len()
                && last.usage.iter().zip(&session.turns).all(|((usage, reported), turn)| {
                    usage == &turn.usage && reported == &turn.reported_usage
                })
            {
                return last.price;
            }
        }
        let price = price(session, &prefs, rates.as_deref());
        self.last = Some(Quote {
            id: session.id.0.clone(), model: model.clone(), tier: tier.clone(),
            usage: session.turns.iter().map(|turn| (turn.usage.clone(), turn.reported_usage.clone())).collect(),
            prefs, rates, price,
        });
        price
    }
}

fn price(session: &Session, prefs: &ModelPrefs, rates: Option<&Value>) -> Option<f64> {
    let model = session.model.model.as_deref();
    let tier = session.model.service_tier.as_deref();
    let mut total = 0.0;
    let mut found = false;
    let mut price_usage = |model, usage: &TokenUsage, reported| {
        total += hisyocode_core::usage::price_usage(rates, model, usage, tier, prefs, reported)?;
        found = true;
        Some(())
    };
    for turn in &session.turns {
        let mut remaining = turn.usage.clone().unwrap_or_default();
        for request in &turn.reported_usage {
            remaining = remaining.saturating_sub(&request.usage);
            price_usage(&request.model, &request.usage, request.cost_usd.as_f64())?;
        }
        if turn.usage.is_some() && (turn.reported_usage.is_empty() || remaining != TokenUsage::default()) {
            price_usage(model?, &remaining, None)?;
        }
    }
    found.then_some(total)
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
