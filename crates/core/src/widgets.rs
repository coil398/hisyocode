use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const ALL: [&str; 10] = ["home", "weather", "market", "news", "calendar", "mail", "notion", "slack", "fleet", "nodes"];

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct WidgetCfg {
    #[serde(default = "default_order")]
    pub order: Vec<String>,
    #[serde(default)]
    pub off: Vec<String>,
    #[serde(default)]
    pub notion: String,
    #[serde(default)]
    pub notion_refresh: String,
    #[serde(default)]
    pub google_client_id: String,
    #[serde(default)]
    pub google_client_secret: String,
    #[serde(default)]
    pub google_refresh: String,
    #[serde(default)]
    pub google_access: String,
    #[serde(default)]
    pub google_exp: u64,
    #[serde(default)]
    pub google_mac: bool,
    #[serde(default)]
    pub rss: String,
    #[serde(default)]
    pub slack: String,
    #[serde(default)]
    pub slack_refresh: String,
    #[serde(default)]
    pub slack_team: String,
    #[serde(default)]
    pub slack_exp: u64,
    #[serde(default = "default_tickers")]
    pub tickers: Vec<Ticker>,
    #[serde(default)]
    pub widget_v: u32,
    #[serde(default)]
    pub wx_lat: f64,
    #[serde(default)]
    pub wx_lon: f64,
    #[serde(default)]
    pub wx_name: String,
    #[serde(default)]
    pub wx_geo: bool,
    #[serde(default = "default_true")]
    pub wx_pressure: bool,
    #[serde(default = "default_wx_range")]
    pub wx_range: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Ticker {
    pub symbol: String,
    pub name: String,
    #[serde(default)]
    pub chart: bool,
}

fn default_true() -> bool {
    true
}

fn default_wx_range() -> String {
    "hour".into()
}

fn default_tickers() -> Vec<Ticker> {
    vec![
        ticker("^N225", "日経"),
        ticker("USDJPY=X", "ドル円"),
        ticker("^GSPC", "S&P"),
        ticker("^IXIC", "NASDAQ"),
        ticker("BTC-USD", "BTC"),
    ]
}

fn ticker(symbol: &str, name: &str) -> Ticker {
    Ticker {
        symbol: symbol.into(),
        name: name.into(),
        chart: false,
    }
}

fn default_order() -> Vec<String> {
    ALL.iter().map(|s| (*s).into()).collect()
}

impl Default for WidgetCfg {
    fn default() -> Self {
        Self {
            order: default_order(),
            off: vec![],
            notion: String::new(),
            notion_refresh: String::new(),
            google_client_id: String::new(),
            google_client_secret: String::new(),
            google_refresh: String::new(),
            google_access: String::new(),
            google_exp: 0,
            google_mac: false,
            rss: String::new(),
            slack: String::new(),
            slack_refresh: String::new(),
            slack_team: String::new(),
            slack_exp: 0,
            tickers: default_tickers(),
            widget_v: 1,
            wx_lat: 0.0,
            wx_lon: 0.0,
            wx_name: String::new(),
            wx_geo: false,
            wx_pressure: true,
            wx_range: default_wx_range(),
        }
    }
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct WidgetState {
    pub cfg: WidgetCfg,
    pub weather: Weather,
    pub news: Vec<NewsItem>,
    pub market: Vec<Quote>,
    pub calendar: Vec<CalItem>,
    pub mail: MailBox,
    pub notion: Vec<NotionItem>,
    pub slack: Vec<SlackItem>,
    pub gmail: Vec<MailItem>,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct Weather {
    pub temp: String,
    pub text: String,
    pub ok: bool,
    #[serde(default)]
    pub code: i64,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub lat: f64,
    #[serde(default)]
    pub lon: f64,
    #[serde(default)]
    pub humidity: String,
    #[serde(default)]
    pub pressure: String,
    #[serde(default)]
    pub pressure_delta: String,
    #[serde(default)]
    pub pressure_hist: Vec<f64>,
    #[serde(default)]
    pub hourly: Vec<WxSlot>,
    #[serde(default)]
    pub daily: Vec<WxDay>,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct WxSlot {
    pub label: String,
    pub temp: String,
    pub code: i64,
    pub pop: String,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct WxDay {
    pub label: String,
    pub tmax: String,
    pub tmin: String,
    pub code: i64,
    pub pop: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct WxPlace {
    pub name: String,
    pub detail: String,
    pub lat: f64,
    pub lon: f64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Quote {
    pub name: String,
    pub symbol: String,
    pub price: String,
    pub change: String,
    pub up: bool,
    #[serde(default)]
    pub spark: Vec<f64>,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct NewsItem {
    pub title: String,
    pub url: String,
    #[serde(default)]
    pub at: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct CalItem {
    pub title: String,
    pub when: String,
    #[serde(default)]
    pub at: u64,
}

#[derive(Serialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct MailBox {
    pub unread: u32,
    pub items: Vec<MailItem>,
    pub via: String,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MailItem {
    pub title: String,
    pub from: String,
    #[serde(default)]
    pub at: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct NotionItem {
    pub title: String,
    pub when: String,
    #[serde(default)]
    pub at: u64,
}

#[derive(Serialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SlackItem {
    pub title: String,
    pub from: String,
    pub when: String,
    pub url: String,
    #[serde(default)]
    pub at: u64,
}

struct Cache {
    at: Instant,
    state: WidgetState,
}

static CACHE: Mutex<Option<Cache>> = Mutex::new(None);
static NEWS_C: Mutex<Option<(Instant, Vec<NewsItem>)>> = Mutex::new(None);
static WX_C: Mutex<Option<(Instant, Weather)>> = Mutex::new(None);
static MKT_C: Mutex<Option<(Instant, Vec<Quote>)>> = Mutex::new(None);

fn bust() {
    if let Ok(mut g) = CACHE.lock() {
        *g = None;
    }
    if let Ok(mut g) = NEWS_C.lock() {
        *g = None;
    }
    if let Ok(mut g) = WX_C.lock() {
        *g = None;
    }
    if let Ok(mut g) = MKT_C.lock() {
        *g = None;
    }
}

pub fn notion_token() -> String {
    load_cfg().notion.trim().to_string()
}

pub fn slack_token() -> String {
    slack_access(&load_cfg())
}

fn path() -> PathBuf {
    let home = crate::sys::home_dir();
    PathBuf::from(home).join(".hisyocode/widgets.json")
}

fn load_cfg() -> WidgetCfg {
    let raw = fs::read_to_string(path()).unwrap_or_default();
    let mut c: WidgetCfg = serde_json::from_str(&raw).unwrap_or_default();
    if c.order.is_empty() {
        c.order = default_order();
    }
    for id in ALL {
        if !c.order.iter().any(|x| x == id) {
            c.order.push((*id).into());
        }
    }
    if c.tickers.is_empty() && c.widget_v == 0 {
        c.tickers = default_tickers();
    }
    if c.widget_v < 1 {
        for id in c.order.clone() {
            if id.starts_with("plugin:") && !c.off.iter().any(|x| x == &id) {
                c.off.push(id);
            }
        }
        c.widget_v = 1;
        let _ = save_cfg(&c);
    }
    if c.widget_v < 2 {
        if !c.order.iter().any(|x| x == "notion") {
            let at = c
                .order
                .iter()
                .position(|x| x == "mail")
                .map(|p| p + 1)
                .unwrap_or(c.order.len());
            c.order.insert(at, "notion".into());
        }
        c.off.retain(|x| x != "notion");
        c.widget_v = 2;
        let _ = save_cfg(&c);
    }
    c
}

fn save_cfg(c: &WidgetCfg) -> Result<(), String> {
    if let Some(d) = path().parent() {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    fs::write(path(), serde_json::to_string_pretty(c).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

pub fn save(cfg: WidgetCfg) -> Result<WidgetCfg, String> {
    let mut c = cfg;
    c.tickers = normalize_tickers(c.tickers);
    if c.widget_v < 1 {
        c.widget_v = 1;
    }
    save_cfg(&c)?;
    bust();
    Ok(load_cfg())
}

pub fn reset() -> Result<WidgetCfg, String> {
    let c = save(WidgetCfg::default())?;
    bust();
    Ok(c)
}

pub fn state() -> WidgetState {
    if let Ok(g) = CACHE.lock() {
        if let Some(c) = g.as_ref() {
            if c.at.elapsed() < Duration::from_secs(15) {
                return c.state.clone();
            }
        }
    }
    let cfg = load_cfg();
    let weather = weather(&cfg);
    let news = news();
    let market = market(&cfg);
    let mut calendar = calendar();
    let gcal = google_calendar(&cfg);
    if !gcal.is_empty() {
        calendar = merge_cal(gcal, calendar);
    }
    let mut mail = mail_app();
    let gmail = gmail(&cfg);
    if mail.items.is_empty() && !gmail.is_empty() {
        mail.items = gmail.clone();
        mail.unread = gmail.len() as u32;
        mail.via = "gmail".into();
    }
    let notion = notion(&cfg);
    let slack = slack(&cfg);
    let st = WidgetState {
        cfg,
        weather,
        news,
        market,
        calendar,
        mail,
        notion,
        slack,
        gmail,
    };
    if let Ok(mut g) = CACHE.lock() {
        *g = Some(Cache {
            at: Instant::now(),
            state: st.clone(),
        });
    }
    st
}

fn http_get(url: &str, headers: &[(&str, &str)]) -> Result<String, String> {
    let mut cmd = crate::sys::cmd("curl");
    cmd.args(["-fsSL", "--max-time", "8", "-A", "Mozilla/5.0 HISYOCODE", url]);
    for (k, v) in headers {
        cmd.args(["-H", &format!("{k}: {v}")]);
    }
    let out = cmd.output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(String::from_utf8_lossy(&out.stderr).into());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into())
}

fn weather(cfg: &WidgetCfg) -> Weather {
    let (lat, lon, name) = wx_point(cfg);
    if let Ok(g) = WX_C.lock() {
        if let Some((at, v)) = g.as_ref() {
            if at.elapsed() < Duration::from_secs(600) && (v.lat - lat).abs() < 0.01 && (v.lon - lon).abs() < 0.01 {
                return v.clone();
            }
        }
    }
    let url = format!(
        "https://api.open-meteo.com/v1/forecast?latitude={lat:.4}&longitude={lon:.4}&current=temperature_2m,weather_code,relative_humidity_2m,surface_pressure&hourly=temperature_2m,weather_code,precipitation_probability,surface_pressure&daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max&forecast_days=7&timezone=auto"
    );
    let wx = if let Ok(raw) = http_get(&url, &[]) {
        parse_weather(&raw, lat, lon, &name)
    } else {
        Weather {
            name,
            lat,
            lon,
            ..Weather::default()
        }
    };
    if let Ok(mut g) = WX_C.lock() {
        *g = Some((Instant::now(), wx.clone()));
    }
    wx
}

fn wx_point(cfg: &WidgetCfg) -> (f64, f64, String) {
    if cfg.wx_lat.abs() > 0.05 || cfg.wx_lon.abs() > 0.05 {
        let name = if cfg.wx_name.trim().is_empty() {
            "指定".into()
        } else {
            cfg.wx_name.trim().into()
        };
        (cfg.wx_lat, cfg.wx_lon, name)
    } else {
        (35.6812, 139.7671, "東京".into())
    }
}

fn parse_weather(raw: &str, lat: f64, lon: f64, name: &str) -> Weather {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::json!({}));
    let cur = v.get("current").cloned().unwrap_or(serde_json::json!({}));
    let temp = cur.get("temperature_2m").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let code = cur.get("weather_code").and_then(|x| x.as_i64()).unwrap_or(0);
    let hum = cur.get("relative_humidity_2m").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let pres = cur.get("surface_pressure").and_then(|x| x.as_f64()).unwrap_or(0.0);
    let hourly = v.get("hourly").cloned().unwrap_or(serde_json::json!({}));
    let times = hourly.get("time").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let ht = hourly.get("temperature_2m").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let hc = hourly.get("weather_code").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let hp = hourly.get("precipitation_probability").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let hs = hourly.get("surface_pressure").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let now_key = cur.get("time").and_then(|x| x.as_str()).unwrap_or("");
    let mut start = times.iter().position(|t| t.as_str() == Some(now_key)).unwrap_or(0);
    if start >= times.len() {
        start = 0;
    }
    let mut slots = Vec::new();
    let mut hist = Vec::new();
    let from = start.saturating_sub(6);
    for i in from..times.len().min(start + 12) {
        if let Some(p) = hs.get(i).and_then(|x| x.as_f64()) {
            hist.push((p * 10.0).round() / 10.0);
        }
        if i < start {
            continue;
        }
        if slots.len() >= 8 {
            continue;
        }
        let label = times
            .get(i)
            .and_then(|x| x.as_str())
            .and_then(|s| s.split('T').nth(1))
            .map(|s| format!("{}時", s.get(..2).unwrap_or("")))
            .unwrap_or_default();
        let t = ht.get(i).and_then(|x| x.as_f64()).unwrap_or(0.0);
        let c = hc.get(i).and_then(|x| x.as_i64()).unwrap_or(0);
        let pop = hp.get(i).and_then(|x| x.as_f64()).unwrap_or(0.0);
        slots.push(WxSlot {
            label,
            temp: format!("{:.0}℃", t),
            code: c,
            pop: if pop > 0.0 { format!("{:.0}%", pop) } else { String::new() },
        });
    }
    let mut delta = String::new();
    if hist.len() >= 2 {
        let a = hist[0];
        let b = *hist.last().unwrap_or(&a);
        let d = b - a;
        if d.abs() >= 0.3 {
            delta = format!("{:+.0}hPa", d);
        } else {
            delta = "横ばい".into();
        }
    }
    let daily = v.get("daily").cloned().unwrap_or(serde_json::json!({}));
    let dt = daily.get("time").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let dmax = daily.get("temperature_2m_max").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let dmin = daily.get("temperature_2m_min").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let dc = daily.get("weather_code").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let dp = daily.get("precipitation_probability_max").and_then(|x| x.as_array()).cloned().unwrap_or_default();
    let mut days = Vec::new();
    for i in 0..dt.len().min(7) {
        let iso = dt.get(i).and_then(|x| x.as_str()).unwrap_or("");
        days.push(WxDay {
            label: weekday_ja(iso, i),
            tmax: format!("{:.0}℃", dmax.get(i).and_then(|x| x.as_f64()).unwrap_or(0.0)),
            tmin: format!("{:.0}℃", dmin.get(i).and_then(|x| x.as_f64()).unwrap_or(0.0)),
            code: dc.get(i).and_then(|x| x.as_i64()).unwrap_or(0),
            pop: {
                let p = dp.get(i).and_then(|x| x.as_f64()).unwrap_or(0.0);
                if p > 0.0 { format!("{:.0}%", p) } else { String::new() }
            },
        });
    }
    Weather {
        temp: format!("{:.0}℃", temp),
        text: weather_ja(code),
        ok: true,
        code,
        name: name.into(),
        lat,
        lon,
        humidity: if hum > 0.0 { format!("{:.0}%", hum) } else { String::new() },
        pressure: if pres > 0.0 { format!("{:.0}hPa", pres) } else { String::new() },
        pressure_delta: delta,
        pressure_hist: hist,
        hourly: slots,
        daily: days,
    }
}

fn weekday_ja(iso: &str, i: usize) -> String {
    if i == 0 {
        return "今日".into();
    }
    if i == 1 {
        return "明日".into();
    }
    let w = ["日", "月", "火", "水", "木", "金", "土"];
    if let Some(ms) = parse_when_ms(&format!("{iso}T00:00:00")) {
        let day = ((ms / 86_400_000) + 4) % 7;
        return w[day as usize].into();
    }
    iso.get(5..).unwrap_or(iso).replace('-', "/")
}

pub fn search_place(q: &str) -> Result<Vec<WxPlace>, String> {
    let q = q.trim();
    if q.is_empty() {
        return Ok(vec![]);
    }
    let url = format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count=6&language=ja&format=json",
        crate::oauth::urlenc(q)
    );
    let raw = http_get(&url, &[])?;
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::json!({}));
    let mut out = Vec::new();
    if let Some(arr) = v.get("results").and_then(|x| x.as_array()) {
        for r in arr {
            let name = r.get("name").and_then(|x| x.as_str()).unwrap_or("").to_string();
            if name.is_empty() {
                continue;
            }
            let admin = r.get("admin1").and_then(|x| x.as_str()).unwrap_or("");
            let country = r.get("country").and_then(|x| x.as_str()).unwrap_or("");
            let detail = [admin, country].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
            out.push(WxPlace {
                name,
                detail,
                lat: r.get("latitude").and_then(|x| x.as_f64()).unwrap_or(0.0),
                lon: r.get("longitude").and_then(|x| x.as_f64()).unwrap_or(0.0),
            });
        }
    }
    Ok(out)
}

fn weather_ja(code: i64) -> String {
    match code {
        0 => "晴れ".into(),
        1 | 2 => "くもり時々晴れ".into(),
        3 => "くもり".into(),
        45 | 48 => "霧".into(),
        51 | 53 | 55 | 61 | 63 | 65 | 80 | 81 | 82 => "雨".into(),
        71 | 73 | 75 | 77 | 85 | 86 => "雪".into(),
        95 | 96 | 99 => "雷".into(),
        _ => "空模様".into(),
    }
}

fn news() -> Vec<NewsItem> {
    let prev = NEWS_C.lock().ok().and_then(|g| g.clone());
    if let Some((at, v)) = &prev {
        if at.elapsed() < Duration::from_secs(90) && !v.is_empty() {
            return v.clone();
        }
    }
    let cfg = load_cfg();
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for feed in news_feeds(&cfg) {
        let raw = http_get(&feed, &[]).unwrap_or_default();
        if raw.contains("<item>") || raw.contains("<entry>") {
            push_rss(&raw, &mut out, &mut seen);
        } else {
            push_dig(&raw, &mut out, &mut seen);
        }
        if out.len() >= 10 {
            break;
        }
    }
    if out.len() < 10 {
        for page in [
            "https://newsdig.tbs.co.jp/",
            "https://newsdig.tbs.co.jp/list/latest",
        ] {
            let raw = http_get(page, &[]).unwrap_or_default();
            push_dig(&raw, &mut out, &mut seen);
            if out.len() >= 10 {
                break;
            }
        }
    }
    if out.is_empty() {
        if let Some((_, v)) = prev {
            return v;
        }
    }
    if let Ok(mut g) = NEWS_C.lock() {
        *g = Some((Instant::now(), out.clone()));
    }
    out
}

const DIG_RSS: &str =
    "https://news.google.com/rss/search?q=site:newsdig.tbs.co.jp&hl=ja&gl=JP&ceid=JP:ja";

fn news_feeds(cfg: &WidgetCfg) -> Vec<String> {
    let s = cfg.rss.trim();
    if s.is_empty() {
        return vec![DIG_RSS.into()];
    }
    s.lines()
        .map(|l| l.trim().to_string())
        .filter(|l| l.starts_with("http://") || l.starts_with("https://"))
        .collect()
}

fn push_dig(raw: &str, out: &mut Vec<NewsItem>, seen: &mut std::collections::BTreeSet<String>) {
    let mut rest = raw;
    while out.len() < 10 {
        let Some(i) = rest.find("/articles/-/") else {
            break;
        };
        rest = &rest[i + 12..];
        let id: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
        if id.len() < 4 {
            continue;
        }
        let url = format!("https://newsdig.tbs.co.jp/articles/-/{id}");
        if !seen.insert(url.clone()) {
            continue;
        }
        let after = rest.find('>').map(|j| &rest[j + 1..]).unwrap_or(rest);
        let title = dig_title(after.get(..1800).unwrap_or(after));
        if title.is_empty() {
            seen.remove(&url);
            continue;
        }
        out.push(NewsItem {
            title,
            url,
            at: epoch_ms().saturating_sub(out.len() as u64 * 1000),
        });
    }
}

fn dig_title(window: &str) -> String {
    let mut skip = false;
    let mut buf = String::new();
    for c in window.chars() {
        match c {
            '<' => {
                let t = collapse_ws(&buf);
                if good_title(&t) {
                    return unescape_html(&t);
                }
                buf.clear();
                skip = true;
            }
            '>' => skip = false,
            _ if !skip => buf.push(c),
            _ => {}
        }
    }
    let t = collapse_ws(&buf);
    if good_title(&t) {
        unescape_html(&t)
    } else {
        String::new()
    }
}

fn good_title(t: &str) -> bool {
    let n = t.chars().count();
    if n < 12 || n > 180 {
        return false;
    }
    if t.starts_with("http") || t.contains('?') || t.contains('"') {
        return false;
    }
    if t.contains("時間前") || t.contains("分前") || t.ends_with("日前") {
        return false;
    }
    !matches!(t, "TBSテレビ" | "続きを読む" | "TBS NEWS DIG")
}

fn collapse_ws(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn unescape_html(s: &str) -> String {
    s.replace("\u{26}amp;", "&")
        .replace("\u{26}lt;", "<")
        .replace("\u{26}gt;", ">")
        .replace("\u{26}#39;", "'")
        .replace("\u{26}nbsp;", " ")
}

fn push_rss(raw: &str, out: &mut Vec<NewsItem>, seen: &mut std::collections::BTreeSet<String>) {
    let chunks = if raw.contains("<entry>") {
        raw.split("<entry>")
    } else {
        raw.split("<item>")
    };
    for cap in chunks.skip(1) {
        if out.len() >= 10 {
            break;
        }
        let mut title = between(cap, "<title>", "</title>");
        if title.is_empty() {
            title = between(cap, "<title type=\"html\">", "</title>");
        }
        title = strip_rss_suffix(&title);
        let url = rss_item_url(cap);
        if title.is_empty() || url.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        out.push(NewsItem {
            title,
            url,
            at: rss_item_time(cap),
        });
    }
}

fn strip_rss_suffix(title: &str) -> String {
    let mut t = title.trim().to_string();
    for suf in [" - TBS NEWS DIG", " | TBS NEWS DIG", " - Google ニュース", " - Google News"] {
        if let Some(i) = t.find(suf) {
            t.truncate(i);
        }
    }
    t.trim().into()
}

fn rss_item_url(cap: &str) -> String {
    if let Some(i) = cap.find("https://newsdig.tbs.co.jp/articles/") {
        let rest = &cap[i..];
        let end = rest
            .find(|c: char| c == '"' || c == '<' || c == ' ' || c == '\n' || c == '&')
            .unwrap_or_else(|| rest.floor_char_boundary(rest.len().min(96)));
        let mut url = rest[..end].trim().to_string();
        if let Some(q) = url.find('?') {
            url.truncate(q);
        }
        if url.starts_with("http") {
            return url;
        }
    }
    let link = rss_link(cap);
    if !link.is_empty() {
        return link;
    }
    let guid = between(cap, "<guid>", "</guid>");
    if guid.starts_with("http") {
        return guid;
    }
    String::new()
}

pub fn prefetch() {
    let _ = news();
    let cfg = load_cfg();
    let _ = market(&cfg);
    if let Ok(mut g) = CACHE.lock() {
        *g = None;
    }
}

fn market(cfg: &WidgetCfg) -> Vec<Quote> {
    let ticks = cfg.tickers.clone();
    if ticks.is_empty() {
        return vec![];
    }
    if let Ok(g) = MKT_C.lock() {
        if let Some((at, v)) = g.as_ref() {
            if at.elapsed() < Duration::from_secs(45) && quotes_match(v, &ticks) {
                return v.clone();
            }
        }
    }
    let joined = ticks
        .iter()
        .map(|t| crate::oauth::urlenc(&t.symbol))
        .collect::<Vec<_>>()
        .join(",");
    let url = format!(
        "https://query1.finance.yahoo.com/v8/finance/spark?symbols={joined}&range=1mo&interval=1d"
    );
    let raw = http_get(&url, &[]).unwrap_or_default();
    let mut out = parse_spark(&raw, &ticks);
    if out.is_empty() {
        for t in &ticks {
            if let Some(q) = quote_chart(&t.symbol, &display_name(t)) {
                out.push(q);
            }
        }
    }
    out = order_quotes(out, &ticks);
    if let Ok(mut g) = MKT_C.lock() {
        *g = Some((Instant::now(), out.clone()));
    }
    out
}

fn quotes_match(v: &[Quote], ticks: &[Ticker]) -> bool {
    if v.len() != ticks.len() {
        return false;
    }
    v.iter().zip(ticks).all(|(q, t)| q.symbol == t.symbol)
}

fn order_quotes(got: Vec<Quote>, ticks: &[Ticker]) -> Vec<Quote> {
    ticks
        .iter()
        .map(|t| {
            got.iter()
                .find(|q| same_sym(&q.symbol, &t.symbol))
                .cloned()
                .unwrap_or_else(|| Quote {
                    name: display_name(t),
                    symbol: t.symbol.clone(),
                    price: "—".into(),
                    change: "".into(),
                    up: true,
                    spark: vec![],
                })
        })
        .collect()
}

fn same_sym(a: &str, b: &str) -> bool {
    fn n(s: &str) -> String {
        s.replace("%5E", "^").replace("%5e", "^").to_ascii_uppercase()
    }
    n(a) == n(b)
}

fn display_name(t: &Ticker) -> String {
    if !t.name.trim().is_empty() {
        t.name.trim().into()
    } else {
        known_name(&t.symbol).unwrap_or(t.symbol.as_str()).into()
    }
}

fn parse_spark(raw: &str, ticks: &[Ticker]) -> Vec<Quote> {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::json!({}));
    let mut out = Vec::new();
    let arr = v
        .pointer("/spark/result")
        .or(v.pointer("/quoteResponse/result"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    for it in arr {
        let symbol = it.get("symbol").and_then(|x| x.as_str()).unwrap_or("");
        let meta = it
            .pointer("/response/0/meta")
            .or(Some(&it))
            .cloned()
            .unwrap_or(serde_json::json!({}));
        let price = meta
            .get("regularMarketPrice")
            .or(it.get("regularMarketPrice"))
            .and_then(|x| x.as_f64())
            .unwrap_or(0.0);
        let prev = meta
            .get("chartPreviousClose")
            .or(meta.get("previousClose"))
            .or(it.get("regularMarketPreviousClose"))
            .and_then(|x| x.as_f64())
            .unwrap_or(price);
        if price == 0.0 {
            continue;
        }
        let name = ticks
            .iter()
            .find(|t| same_sym(&t.symbol, symbol))
            .map(display_name)
            .unwrap_or_else(|| known_name(symbol).unwrap_or(symbol).into());
        let spark = spark_closes(&it);
        out.push(make_quote(&name, symbol, price, prev, spark));
    }
    out
}

fn spark_closes(it: &serde_json::Value) -> Vec<f64> {
    let arr = it
        .pointer("/response/0/indicators/quote/0/close")
        .or(it.pointer("/indicators/quote/0/close"))
        .and_then(|x| x.as_array())
        .cloned()
        .unwrap_or_default();
    arr.iter()
        .filter_map(|x| x.as_f64())
        .filter(|n| n.is_finite() && *n > 0.0)
        .collect()
}

fn quote_chart(sym: &str, name: &str) -> Option<Quote> {
    let url = format!("https://query1.finance.yahoo.com/v8/finance/chart/{sym}?interval=1d&range=1mo");
    let raw = http_get(&url, &[]).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let meta = v.pointer("/chart/result/0/meta")?;
    let price = meta.get("regularMarketPrice")?.as_f64()?;
    let prev = meta
        .get("chartPreviousClose")
        .or(meta.get("previousClose"))
        .and_then(|x| x.as_f64())
        .unwrap_or(price);
    let spark = spark_closes(v.pointer("/chart/result/0").unwrap_or(&serde_json::Value::Null));
    Some(make_quote(name, sym, price, prev, spark))
}

fn known_name(symbol: &str) -> Option<&'static str> {
    match symbol {
        "^N225" | "%5EN225" => Some("日経"),
        "USDJPY=X" => Some("ドル円"),
        "^GSPC" | "%5EGSPC" => Some("S&P"),
        "^IXIC" | "%5EIXIC" => Some("NASDAQ"),
        "BTC-USD" => Some("BTC"),
        _ => None,
    }
}

fn make_quote(name: &str, symbol: &str, price: f64, prev: f64, spark: Vec<f64>) -> Quote {
    let ch = if prev == 0.0 { 0.0 } else { (price - prev) / prev * 100.0 };
    let price_s = if symbol.contains("USDJPY") {
        format!("{price:.2}")
    } else if symbol.contains("BTC") {
        format!("{price:.0}")
    } else if price >= 1000.0 {
        format!("{price:.0}")
    } else {
        format!("{price:.2}")
    };
    Quote {
        name: name.into(),
        symbol: symbol.into(),
        price: price_s,
        change: format!("{ch:+.1}%"),
        up: ch >= 0.0,
        spark,
    }
}

fn normalize_tickers(raw: Vec<Ticker>) -> Vec<Ticker> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for t in raw {
        let Some(n) = normalize_ticker(&t) else { continue };
        let key = n.symbol.to_ascii_uppercase();
        if !seen.insert(key) {
            continue;
        }
        out.push(n);
        if out.len() >= 16 {
            break;
        }
    }
    out
}

fn normalize_ticker(t: &Ticker) -> Option<Ticker> {
    let raw = t.symbol.trim();
    let raw = if raw.is_empty() { t.name.trim() } else { raw };
    if raw.is_empty() {
        return None;
    }
    let (symbol, guessed) = resolve_symbol(raw);
    if symbol.is_empty() {
        return None;
    }
    let name = t.name.trim();
    let name = if name.is_empty() || name.eq_ignore_ascii_case(raw) {
        guessed
    } else {
        name.into()
    };
    Some(Ticker {
        symbol,
        name,
        chart: t.chart,
    })
}

fn resolve_symbol(raw: &str) -> (String, String) {
    let s = raw.trim();
    let low = s.to_ascii_lowercase().replace(' ', "").replace('／', "/");
    let known = match low.as_str() {
        "日経" | "nikkei" | "n225" | "^n225" | "nky" => Some(("^N225", "日経")),
        "ドル円" | "usdjpy" | "usd/jpy" | "usdjpy=x" => Some(("USDJPY=X", "ドル円")),
        "s&p" | "sp500" | "s&p500" | "spx" | "^gspc" => Some(("^GSPC", "S&P")),
        "nasdaq" | "ixic" | "^ixic" => Some(("^IXIC", "NASDAQ")),
        "btc" | "bitcoin" | "ビットコイン" | "btc-usd" => Some(("BTC-USD", "BTC")),
        _ => None,
    };
    if let Some((sym, name)) = known {
        return (sym.into(), name.into());
    }
    if s.chars().all(|c| c.is_ascii_digit()) && (s.len() == 4 || s.len() == 5) {
        return (format!("{s}.T"), s.into());
    }
    let symbol = s.to_string();
    let name = known_name(&symbol).unwrap_or(s).to_string();
    (symbol, name)
}

fn rss_link(cap: &str) -> String {
    let direct = between(cap, "<link>", "</link>");
    if direct.starts_with("http") {
        return direct;
    }
    let mut search = cap;
    while let Some(i) = search.find("<link") {
        let after = &search[i + "<link".len()..];
        let next_ch = after.chars().next();
        if !matches!(next_ch, Some(' ' | '\t' | '\r' | '\n' | '>' | '/')) {
            search = after;
            continue;
        }
        let tag_end = after.find('>').unwrap_or(after.len().min(400));
        let tag = &after[..tag_end];
        for key in ["href=\"", "href='"] {
            if let Some(j) = tag.find(key) {
                let quote = &key[key.len() - 1..];
                let rest = &tag[j + key.len()..];
                let end = rest.find(quote).unwrap_or(rest.len());
                let u = decode_xml_entities(rest[..end].trim());
                if u.starts_with("http") {
                    return u;
                }
            }
        }
        search = &after[tag_end..];
    }
    String::new()
}

fn decode_xml_entities(s: &str) -> String {
    s.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

pub fn open_url(url: &str) -> Result<(), String> {
    let u = url.trim();
    if !(u.starts_with("https://") || u.starts_with("http://")) {
        return Err("URLが開けない".into());
    }
    crate::sys::open_url(u)
}

fn between(s: &str, a: &str, b: &str) -> String {
    let Some(i) = s.find(a) else {
        return String::new();
    };
    let rest = &s[i + a.len()..];
    let end = rest
        .find(b)
        .unwrap_or_else(|| rest.floor_char_boundary(rest.len().min(240)));
    let inner = rest[..end].trim();
    let inner = inner
        .strip_prefix("<![CDATA[")
        .and_then(|r| r.strip_suffix("]]>").or(Some(r)))
        .unwrap_or(inner);
    decode_xml_entities(inner).trim().into()
}

fn calendar() -> Vec<CalItem> {
    let script = r#"
set out to ""
set d1 to current date
set d2 to d1 + 2 * days
tell application "Calendar"
  repeat with c in calendars
    try
      set evs to (every event of c whose start date ≥ d1 and start date < d2)
      repeat with e in evs
        set out to out & (summary of e) & tab & (short date string of (start date of e)) & " " & (time string of (start date of e)) & linefeed
      end repeat
    end try
  end repeat
end tell
return out
"#;
    let raw = osascript(script);
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .take(8)
        .map(|l| {
            let mut it = l.splitn(2, '\t');
            CalItem {
                title: it.next().unwrap_or("").into(),
                when: it.next().unwrap_or("").into(),
                at: epoch_ms(),
            }
        })
        .collect()
}

fn merge_cal(a: Vec<CalItem>, b: Vec<CalItem>) -> Vec<CalItem> {
    let mut out = a;
    for x in b {
        if out.iter().any(|y| y.title == x.title && y.when == x.when) {
            continue;
        }
        out.push(x);
        if out.len() >= 10 {
            break;
        }
    }
    out
}

fn google_calendar(cfg: &WidgetCfg) -> Vec<CalItem> {
    let token = google_access(cfg);
    if token.is_empty() {
        return vec![];
    }
    let min = chrono_like_now();
    let url = format!(
        "https://www.googleapis.com/calendar/v3/calendars/primary/events?maxResults=8&singleEvents=true&orderBy=startTime&timeMin={}",
        crate::oauth::urlenc(&min)
    );
    let raw = http_get(&url, &[("Authorization", &format!("Bearer {token}"))]).unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::json!({}));
    let mut out = Vec::new();
    if let Some(arr) = v.get("items").and_then(|x| x.as_array()) {
        for it in arr {
            let title = it.get("summary").and_then(|x| x.as_str()).unwrap_or("予定");
            let start = it
                .pointer("/start/dateTime")
                .or(it.pointer("/start/date"))
                .and_then(|x| x.as_str())
                .unwrap_or("");
            out.push(CalItem {
                title: title.into(),
                when: start.chars().take(16).collect::<String>().replace('T', " "),
                at: parse_when_ms(start).unwrap_or(0),
            });
        }
    }
    out
}

fn chrono_like_now() -> String {
    if let Ok(o) = crate::sys::cmd("date").arg("+%Y-%m-%dT%H:%M:%SZ").output() {
        return String::from_utf8_lossy(&o.stdout).trim().into();
    }
    "1970-01-01T00:00:00Z".into()
}

fn mail_app() -> MailBox {
    let n = osascript(r#"tell application "Mail" to unread count of inbox"#)
        .trim()
        .parse()
        .unwrap_or(0);
    MailBox {
        unread: n,
        items: vec![],
        via: if n > 0 { "mail.app".into() } else { String::new() },
    }
}

#[cfg(target_os = "macos")]
fn osascript(script: &str) -> String {
    let out = crate::sys::cmd("osascript")
        .args(["-e", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output();
    match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).into(),
        _ => String::new(),
    }
}

#[cfg(not(target_os = "macos"))]
fn osascript(_script: &str) -> String {
    String::new()
}

fn notion(cfg: &WidgetCfg) -> Vec<NotionItem> {
    let token = cfg.notion.trim();
    if token.is_empty() {
        return vec![];
    }
    let search = notion_post(
        token,
        "https://api.notion.com/v1/search",
        r#"{"page_size":20,"sort":{"direction":"descending","timestamp":"last_edited_time"}}"#,
    );
    let mut tasks = Vec::new();
    let mut pages = Vec::new();
    let mut dbs: Vec<(String, String)> = Vec::new();
    if let Some(arr) = search.get("results").and_then(|x| x.as_array()) {
        for r in arr {
            let obj = r.get("object").and_then(|x| x.as_str()).unwrap_or("page");
            let id = r.get("id").and_then(|x| x.as_str()).unwrap_or("");
            let title = notion_title(r);
            if obj == "database" || obj == "data_source" {
                if !id.is_empty() {
                    dbs.push((id.into(), title));
                }
                continue;
            }
            if title.is_empty() {
                continue;
            }
            let item = notion_item(r, title);
            if notion_open_task(r) {
                tasks.push(item);
            } else {
                pages.push(item);
            }
        }
    }
    for (id, title) in dbs {
        if tasks.len() >= 8 {
            break;
        }
        if !title.is_empty() && !looks_like_task_db(&title) && !tasks.is_empty() {
            continue;
        }
        let url = format!("https://api.notion.com/v1/databases/{id}/query");
        let q = notion_post(
            token,
            &url,
            r#"{"page_size":8,"sorts":[{"timestamp":"last_edited_time","direction":"descending"}]}"#,
        );
        if let Some(arr) = q.get("results").and_then(|x| x.as_array()) {
            for r in arr {
                let t = notion_title(r);
                if t.is_empty() {
                    continue;
                }
                let item = notion_item(r, t);
                if notion_open_task(r) {
                    tasks.push(item);
                } else {
                    pages.push(item);
                }
            }
        }
    }
    let mut out = tasks;
    for p in pages {
        if out.iter().any(|x| x.title == p.title) {
            continue;
        }
        out.push(p);
        if out.len() >= 8 {
            break;
        }
    }
    out.truncate(8);
    out
}

fn notion_post(token: &str, url: &str, body: &str) -> serde_json::Value {
    let raw = crate::sys::cmd("curl")
        .args([
            "-fsSL",
            "--max-time",
            "8",
            url,
            "-H",
            &format!("Authorization: Bearer {token}"),
            "-H",
            "Notion-Version: 2022-06-28",
            "-H",
            "Content-Type: application/json",
            "-d",
            body,
        ])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or(serde_json::json!({}))
}

fn notion_item(r: &serde_json::Value, title: String) -> NotionItem {
    let edited = r.get("last_edited_time").and_then(|x| x.as_str()).unwrap_or("");
    NotionItem {
        title,
        when: edited.chars().take(10).collect(),
        at: parse_when_ms(edited).unwrap_or(0),
    }
}

fn looks_like_task_db(title: &str) -> bool {
    let t = title.to_lowercase();
    t.contains("タスク")
        || t.contains("task")
        || t.contains("todo")
        || t.contains("やること")
        || t.contains("課題")
        || t.contains("inbox")
}

fn notion_open_task(v: &serde_json::Value) -> bool {
    let Some(obj) = v.get("properties").and_then(|x| x.as_object()) else {
        return false;
    };
    let mut saw = false;
    for val in obj.values() {
        match val.get("type").and_then(|x| x.as_str()).unwrap_or("") {
            "checkbox" => {
                saw = true;
                if val.get("checkbox").and_then(|x| x.as_bool()) == Some(true) {
                    return false;
                }
            }
            "status" => {
                saw = true;
                let s = val
                    .pointer("/status/name")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_lowercase();
                if s.contains("done") || s.contains("完了") || s.contains("complete") || s.contains("archive") {
                    return false;
                }
            }
            _ => {}
        }
    }
    saw
}

fn notion_title(v: &serde_json::Value) -> String {
    let props = v.get("properties").cloned().unwrap_or(serde_json::json!({}));
    if let Some(obj) = props.as_object() {
        for val in obj.values() {
            if val.get("type").and_then(|x| x.as_str()) == Some("title") {
                if let Some(arr) = val.get("title").and_then(|x| x.as_array()) {
                    let t: String = arr
                        .iter()
                        .filter_map(|x| x.get("plain_text").and_then(|s| s.as_str()))
                        .collect();
                    if !t.is_empty() {
                        return t;
                    }
                }
            }
        }
    }
    v.pointer("/title/0/plain_text")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .into()
}

fn slack(cfg: &WidgetCfg) -> Vec<SlackItem> {
    let token = slack_access(cfg);
    if token.is_empty() {
        return vec![];
    }
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for q in ["is:mention", "is:dm"] {
        let qs = format!(
            "query={}&sort=timestamp&count=8&highlight=false",
            crate::oauth::urlenc(q)
        );
        let raw = slack_api(&token, "search.messages", &qs).unwrap_or_default();
        push_slack_search(&raw, &mut out, &mut seen);
        if out.len() >= 8 {
            break;
        }
    }
    out.truncate(8);
    out
}

fn slack_api(token: &str, method: &str, query: &str) -> Result<String, String> {
    let url = if query.is_empty() {
        format!("https://slack.com/api/{method}")
    } else {
        format!("https://slack.com/api/{method}?{query}")
    };
    http_get(&url, &[("Authorization", &format!("Bearer {token}"))])
}

fn push_slack_search(raw: &str, out: &mut Vec<SlackItem>, seen: &mut std::collections::BTreeSet<String>) {
    let v: serde_json::Value = serde_json::from_str(raw).unwrap_or(serde_json::json!({}));
    let Some(arr) = v.pointer("/messages/matches").and_then(|x| x.as_array()) else {
        return;
    };
    for r in arr {
        let url = r.get("permalink").and_then(|x| x.as_str()).unwrap_or("").to_string();
        let key = if url.is_empty() {
            r.get("ts").and_then(|x| x.as_str()).unwrap_or("").to_string()
        } else {
            url.clone()
        };
        if key.is_empty() || !seen.insert(key) {
            continue;
        }
        let text = r.get("text").and_then(|x| x.as_str()).unwrap_or("").replace('\n', " ");
        let title: String = text.chars().take(48).collect();
        if title.trim().is_empty() {
            continue;
        }
        let from = r
            .get("username")
            .and_then(|x| x.as_str())
            .or_else(|| r.pointer("/user_profile/display_name").and_then(|x| x.as_str()))
            .or_else(|| r.pointer("/channel/name").and_then(|x| x.as_str()))
            .unwrap_or("")
            .to_string();
        let ts = r.get("ts").and_then(|x| x.as_str()).unwrap_or("");
        let when = slack_when(ts);
        let at = ts
            .split('.')
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0)
            .saturating_mul(1000);
        out.push(SlackItem { title, from, when, url, at });
        if out.len() >= 8 {
            break;
        }
    }
}

fn slack_when(ts: &str) -> String {
    let n: i64 = ts.split('.').next().and_then(|s| s.parse().ok()).unwrap_or(0);
    if n <= 0 {
        return String::new();
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let age = now.saturating_sub(n);
    if age < 24 * 3600 {
        let tod = ((n + 9 * 3600).rem_euclid(86400)) as u64;
        format!("{:02}:{:02}", tod / 3600, (tod % 3600) / 60)
    } else {
        format!("{}日前", (age / 86400).max(1))
    }
}

fn slack_access(cfg: &WidgetCfg) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if !cfg.slack.trim().is_empty() && (cfg.slack_exp == 0 || cfg.slack_exp > now + 30) {
        return cfg.slack.trim().into();
    }
    if cfg.slack_refresh.trim().is_empty() {
        return cfg.slack.trim().into();
    }
    let (cid, secret) = crate::oauth::slack_client();
    if cid.is_empty() || secret.is_empty() {
        return cfg.slack.trim().into();
    }
    let body = format!(
        "grant_type=refresh_token&refresh_token={}&client_id={}&client_secret={}",
        crate::oauth::urlenc(cfg.slack_refresh.trim()),
        crate::oauth::urlenc(&cid),
        crate::oauth::urlenc(&secret)
    );
    if let Ok(out) = crate::oauth::curl_post("https://slack.com/api/oauth.v2.access", &[], &body) {
        let v: serde_json::Value = serde_json::from_str(&out).unwrap_or(serde_json::json!({}));
        let access = v
            .pointer("/authed_user/access_token")
            .or(v.get("access_token"))
            .and_then(|x| x.as_str())
            .unwrap_or("");
        if !access.is_empty() {
            let mut c = load_cfg();
            c.slack = access.into();
            if let Some(r) = v
                .pointer("/authed_user/refresh_token")
                .or(v.get("refresh_token"))
                .and_then(|x| x.as_str())
            {
                c.slack_refresh = r.into();
            }
            let exp = v
                .pointer("/authed_user/expires_in")
                .or(v.get("expires_in"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0);
            c.slack_exp = if exp == 0 { 0 } else { now + exp };
            let _ = save_cfg(&c);
            return access.into();
        }
    }
    cfg.slack.trim().into()
}

fn gmail(cfg: &WidgetCfg) -> Vec<MailItem> {
    let token = google_access(cfg);
    if token.is_empty() {
        return vec![];
    }
    let raw = http_get(
        "https://gmail.googleapis.com/gmail/v1/users/me/messages?maxResults=8&q=is:unread",
        &[("Authorization", &format!("Bearer {token}"))],
    )
    .unwrap_or_default();
    let v: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::json!({}));
    let ids: Vec<String> = v
        .get("messages")
        .and_then(|x| x.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|m| m.get("id").and_then(|x| x.as_str()).map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    let mut out = Vec::new();
    for id in ids.into_iter().take(5) {
        let url = format!("https://gmail.googleapis.com/gmail/v1/users/me/messages/{id}?format=metadata&metadataHeaders=Subject&metadataHeaders=From");
        let raw = http_get(&url, &[("Authorization", &format!("Bearer {token}"))]).unwrap_or_default();
        let m: serde_json::Value = serde_json::from_str(&raw).unwrap_or(serde_json::json!({}));
        let headers = m.pointer("/payload/headers").and_then(|x| x.as_array()).cloned().unwrap_or_default();
        let mut title = String::new();
        let mut from = String::new();
        for h in headers {
            let n = h.get("name").and_then(|x| x.as_str()).unwrap_or("");
            let v = h.get("value").and_then(|x| x.as_str()).unwrap_or("");
            if n.eq_ignore_ascii_case("Subject") {
                title = v.into();
            }
            if n.eq_ignore_ascii_case("From") {
                from = v.into();
            }
        }
        if title.is_empty() {
            title = "(無題)".into();
        }
        let at = m
            .get("internalDate")
            .and_then(|x| x.as_str())
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        out.push(MailItem { title, from, at });
    }
    out
}

fn google_access(cfg: &WidgetCfg) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    if !cfg.google_access.is_empty() && cfg.google_exp > now + 30 {
        return cfg.google_access.clone();
    }
    let (cid, secret) = crate::oauth::google_client(&cfg.google_client_id, &cfg.google_client_secret);
    if !cfg.google_refresh.is_empty() && !cid.is_empty() {
        let mut body = format!(
            "client_id={}&refresh_token={}&grant_type=refresh_token",
            crate::oauth::urlenc(&cid),
            crate::oauth::urlenc(&cfg.google_refresh)
        );
        if !secret.is_empty() {
            body.push_str("&client_secret=");
            body.push_str(&crate::oauth::urlenc(&secret));
        }
        if let Ok(out) = crate::oauth::curl_post("https://oauth2.googleapis.com/token", &[], &body) {
            let v: serde_json::Value = serde_json::from_str(&out).unwrap_or(serde_json::json!({}));
            if let Some(access) = v.get("access_token").and_then(|x| x.as_str()) {
                let mut c = cfg.clone();
                c.google_access = access.into();
                c.google_exp = now + v.get("expires_in").and_then(|x| x.as_u64()).unwrap_or(3500);
                let _ = save_cfg(&c);
                return access.into();
            }
        }
    }
    if let Ok(o) = crate::sys::cmd("gcloud").args(["auth", "print-access-token"]).output() {
        if o.status.success() {
            let t = String::from_utf8_lossy(&o.stdout).trim().to_string();
            if !t.is_empty() && !t.contains("ERROR") {
                return t;
            }
        }
    }
    String::new()
}

pub fn google_login() -> Result<String, String> {
    crate::oauth::reset_listen();
    let mut cfg = load_cfg();
    let (cid, secret) = crate::oauth::google_client(&cfg.google_client_id, &cfg.google_client_secret);
    if cid.is_empty() {
        let _ = connect_mac("calendar");
        let _ = connect_mac("mail");
        cfg.google_mac = true;
        save_cfg(&cfg)?;
        bust();
        return Ok("このMacのカレンダーとメールでつなぎました".into());
    }
    let (verifier, challenge) = crate::oauth::pkce();
    let state = crate::oauth::random_state();
    let port = crate::oauth::GOOGLE_PORT;
    let redirect = crate::oauth::GOOGLE_REDIRECT;
    let scope = "https://www.googleapis.com/auth/gmail.readonly https://www.googleapis.com/auth/calendar.readonly https://www.googleapis.com/auth/userinfo.email";
    let url = format!(
        "https://accounts.google.com/o/oauth2/v2/auth?client_id={}&redirect_uri={}&response_type=code&scope={}&access_type=offline&prompt=consent&code_challenge={}&code_challenge_method=S256&state={}",
        crate::oauth::urlenc(&cid),
        crate::oauth::urlenc(redirect),
        crate::oauth::urlenc(scope),
        crate::oauth::urlenc(&challenge),
        crate::oauth::urlenc(&state)
    );
    crate::oauth::open_url(&url);
    let code = crate::oauth::listen_code_with_state(port, Duration::from_secs(180), Some(&state))?;
    let mut body = format!(
        "code={}&client_id={}&redirect_uri={}&grant_type=authorization_code&code_verifier={}",
        code,
        crate::oauth::urlenc(&cid),
        crate::oauth::urlenc(redirect),
        crate::oauth::urlenc(&verifier)
    );
    if !secret.is_empty() {
        body.push_str("&client_secret=");
        body.push_str(&crate::oauth::urlenc(&secret));
    }
    let out = crate::oauth::curl_post("https://oauth2.googleapis.com/token", &[], &body)?;
    let v: serde_json::Value = serde_json::from_str(&out).unwrap_or(serde_json::json!({}));
    let access = v.get("access_token").and_then(|x| x.as_str()).unwrap_or("");
    let refresh = v.get("refresh_token").and_then(|x| x.as_str()).unwrap_or("");
    if access.is_empty() {
        let err = v.get("error_description").or(v.get("error")).and_then(|x| x.as_str()).unwrap_or("トークンが取れない");
        return Err(err.into());
    }
    cfg.google_client_id = cid;
    cfg.google_access = access.into();
    if !refresh.is_empty() {
        cfg.google_refresh = refresh.into();
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    cfg.google_exp = now + v.get("expires_in").and_then(|x| x.as_u64()).unwrap_or(3500);
    cfg.google_mac = true;
    save_cfg(&cfg)?;
    let _ = connect_mac("calendar");
    let _ = connect_mac("mail");
    bust();
    Ok("つながりました".into())
}

pub fn google_logout() -> Result<WidgetCfg, String> {
    let mut c = load_cfg();
    c.google_access.clear();
    c.google_refresh.clear();
    c.google_exp = 0;
    c.google_mac = false;
    save_cfg(&c)?;
    bust();
    Ok(c)
}

pub fn notion_login() -> Result<String, String> {
    crate::oauth::reset_listen();
    let mut cfg = load_cfg();
    let (cid, secret) = crate::oauth::notion_client();
    if cid.is_empty() || secret.is_empty() {
        let t = crate::oauth::find_token("notion");
        if !t.is_empty() {
            cfg.notion = t;
            save_cfg(&cfg)?;
            bust();
            return Ok("つながりました".into());
        }
        return Err("NEED_NOTION_OAUTH".into());
    }
    let state = crate::oauth::random_state();
    let port = crate::oauth::NOTION_PORT;
    let redirect = crate::oauth::NOTION_REDIRECT;
    let url = format!(
        "https://api.notion.com/v1/oauth/authorize?client_id={}&response_type=code&owner=user&redirect_uri={}&state={}",
        crate::oauth::urlenc(&cid),
        crate::oauth::urlenc(redirect),
        crate::oauth::urlenc(&state)
    );
    crate::oauth::open_url(&url);
    let code = crate::oauth::listen_code_with_state(port, Duration::from_secs(180), Some(&state))?;
    let body = format!(
        r#"{{"grant_type":"authorization_code","code":"{}","redirect_uri":"{}"}}"#,
        code, redirect
    );
    let basic = crate::oauth::b64(&format!("{cid}:{secret}"));
    let out = crate::oauth::curl_post(
        "https://api.notion.com/v1/oauth/token",
        &[
            ("Authorization", &format!("Basic {basic}")),
            ("Content-Type", "application/json"),
        ],
        &body,
    )?;
    let v: serde_json::Value = serde_json::from_str(&out).unwrap_or(serde_json::json!({}));
    let access = v.get("access_token").and_then(|x| x.as_str()).unwrap_or("");
    if access.is_empty() {
        let err = v.get("error_description").or(v.get("error")).and_then(|x| x.as_str()).unwrap_or("Notion のトークンが取れない");
        return Err(err.into());
    }
    cfg.notion = access.into();
    if let Some(r) = v.get("refresh_token").and_then(|x| x.as_str()) {
        cfg.notion_refresh = r.into();
    }
    save_cfg(&cfg)?;
    bust();
    Ok("つながりました".into())
}

pub fn oauth_apps() -> crate::oauth::OAuthApps {
    let c = load_cfg();
    crate::oauth::apps(&c.google_client_id, &c.google_client_secret)
}

pub fn set_google_client(id: &str, secret: &str) -> Result<WidgetCfg, String> {
    let id = id.trim();
    if id.is_empty() {
        return Err("クライアントIDがない".into());
    }
    if crate::oauth::is_blocked_google_id(id) {
        return Err("gcloud のクライアントは使えない".into());
    }
    crate::oauth::save_google_client(id, secret)?;
    let mut c = load_cfg();
    c.google_client_id = id.into();
    c.google_client_secret = secret.trim().into();
    save_cfg(&c)?;
    Ok(c)
}

pub fn set_notion_oauth(id: &str, secret: &str) -> Result<WidgetCfg, String> {
    let id = id.trim();
    let secret = secret.trim();
    if id.is_empty() || secret.is_empty() {
        return Err("公開インテグレーションのクライアントIDとシークレットが要る".into());
    }
    crate::oauth::save_notion_oauth(id, secret)?;
    Ok(load_cfg())
}

pub fn set_notion_token(token: &str) -> Result<WidgetCfg, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("トークンがない".into());
    }
    let mut c = load_cfg();
    c.notion = token.into();
    save_cfg(&c)?;
    bust();
    Ok(c)
}

pub fn notion_logout() -> Result<WidgetCfg, String> {
    let mut c = load_cfg();
    c.notion.clear();
    c.notion_refresh.clear();
    save_cfg(&c)?;
    bust();
    Ok(c)
}

pub fn slack_login() -> Result<String, String> {
    crate::oauth::reset_listen();
    let mut cfg = load_cfg();
    let (cid, secret) = crate::oauth::slack_client();
    if cid.is_empty() || secret.is_empty() {
        let t = crate::oauth::find_token("slack");
        if !t.is_empty() {
            cfg.slack = t;
            save_cfg(&cfg)?;
            bust();
            return Ok("つながりました".into());
        }
        return Err("NEED_SLACK_OAUTH".into());
    }
    let state = crate::oauth::random_state();
    let port = crate::oauth::SLACK_PORT;
    let redirect = crate::oauth::SLACK_REDIRECT;
    let scope = "search:read,im:read,im:history,mpim:read,mpim:history,users:read";
    let url = format!(
        "https://slack.com/oauth/v2/authorize?client_id={}&user_scope={}&redirect_uri={}&state={}",
        crate::oauth::urlenc(&cid),
        crate::oauth::urlenc(scope),
        crate::oauth::urlenc(redirect),
        crate::oauth::urlenc(&state)
    );
    crate::oauth::open_url(&url);
    let code = crate::oauth::listen_code_with_state(port, Duration::from_secs(180), Some(&state))?;
    let body = format!(
        "client_id={}&client_secret={}&code={}&redirect_uri={}",
        crate::oauth::urlenc(&cid),
        crate::oauth::urlenc(&secret),
        crate::oauth::urlenc(&code),
        crate::oauth::urlenc(redirect)
    );
    let out = crate::oauth::curl_post("https://slack.com/api/oauth.v2.access", &[], &body)?;
    let v: serde_json::Value = serde_json::from_str(&out).unwrap_or(serde_json::json!({}));
    if v.get("ok").and_then(|x| x.as_bool()) == Some(false) {
        let err = v.get("error").and_then(|x| x.as_str()).unwrap_or("Slack のトークンが取れない");
        return Err(err.into());
    }
    let access = v
        .pointer("/authed_user/access_token")
        .or(v.get("access_token"))
        .and_then(|x| x.as_str())
        .unwrap_or("");
    if access.is_empty() {
        return Err("Slack のトークンが取れない".into());
    }
    cfg.slack = access.into();
    if let Some(r) = v
        .pointer("/authed_user/refresh_token")
        .or(v.get("refresh_token"))
        .and_then(|x| x.as_str())
    {
        cfg.slack_refresh = r.into();
    }
    if let Some(t) = v.pointer("/team/name").and_then(|x| x.as_str()) {
        cfg.slack_team = t.into();
    }
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let exp = v
        .pointer("/authed_user/expires_in")
        .or(v.get("expires_in"))
        .and_then(|x| x.as_u64())
        .unwrap_or(0);
    cfg.slack_exp = if exp == 0 { 0 } else { now + exp };
    save_cfg(&cfg)?;
    bust();
    Ok("つながりました".into())
}

pub fn set_slack_oauth(id: &str, secret: &str) -> Result<WidgetCfg, String> {
    let id = id.trim();
    let secret = secret.trim();
    if id.is_empty() || secret.is_empty() {
        return Err("Slack アプリのクライアントIDとシークレットが要る".into());
    }
    crate::oauth::save_slack_oauth(id, secret)?;
    Ok(load_cfg())
}

pub fn set_slack_token(token: &str) -> Result<WidgetCfg, String> {
    let token = token.trim();
    if token.is_empty() {
        return Err("トークンがない".into());
    }
    let mut c = load_cfg();
    c.slack = token.into();
    c.slack_exp = 0;
    save_cfg(&c)?;
    bust();
    Ok(c)
}

pub fn slack_logout() -> Result<WidgetCfg, String> {
    let mut c = load_cfg();
    c.slack.clear();
    c.slack_refresh.clear();
    c.slack_team.clear();
    c.slack_exp = 0;
    save_cfg(&c)?;
    bust();
    Ok(c)
}

pub fn oauth_cancel() {
    crate::oauth::cancel_listen();
}

pub fn connect_mac(kind: &str) -> Result<String, String> {
    match kind {
        "calendar" => {
            let _ = osascript(r#"tell application "Calendar" to get name of first calendar"#);
            Ok("カレンダーを開いた".into())
        }
        "mail" => {
            let _ = osascript(r#"tell application "Mail" to unread count of inbox"#);
            Ok("メールを開いた".into())
        }
        _ => Err("不明".into()),
    }
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn rss_item_time(cap: &str) -> u64 {
    for (a, b) in [
        ("<pubDate>", "</pubDate>"),
        ("<published>", "</published>"),
        ("<updated>", "</updated>"),
        ("<dc:date>", "</dc:date>"),
    ] {
        let s = between(cap, a, b);
        if let Some(ms) = parse_when_ms(&s) {
            return ms;
        }
    }
    0
}

fn parse_when_ms(s: &str) -> Option<u64> {
    let t = s.trim();
    if t.len() >= 16 && t.as_bytes().get(4) == Some(&b'-') {
        let y: i64 = t.get(0..4)?.parse().ok()?;
        let mo: i64 = t.get(5..7)?.parse().ok()?;
        let d: i64 = t.get(8..10)?.parse().ok()?;
        let h: i64 = t.get(11..13).and_then(|x| x.parse().ok()).unwrap_or(0);
        let mi: i64 = t.get(14..16).and_then(|x| x.parse().ok()).unwrap_or(0);
        let se: i64 = t.get(17..19).and_then(|x| x.parse().ok()).unwrap_or(0);
        return ymd_ms(y, mo, d, h, mi, se);
    }
    rfc2822_ms(t)
}

fn rfc2822_ms(s: &str) -> Option<u64> {
    let parts: Vec<&str> = s.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let i = if parts[0].ends_with(',') { 1 } else { 0 };
    let d: i64 = parts.get(i)?.parse().ok()?;
    let mo = mon(parts.get(i + 1)?)?;
    let y: i64 = parts.get(i + 2)?.parse().ok()?;
    let hm = *parts.get(i + 3).unwrap_or(&"00:00:00");
    let mut ht = hm.split(':');
    let h: i64 = ht.next()?.parse().ok()?;
    let mi: i64 = ht.next().unwrap_or("0").parse().ok()?;
    let se: i64 = ht.next().unwrap_or("0").parse().ok()?;
    ymd_ms(y, mo, d, h, mi, se)
}

fn mon(s: &str) -> Option<i64> {
    Some(match s {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    })
}

fn ymd_ms(y: i64, mo: i64, d: i64, h: i64, mi: i64, se: i64) -> Option<u64> {
    if !(1970..=2100).contains(&y) || !(1..=12).contains(&mo) || !(1..=31).contains(&d) {
        return None;
    }
    let mp = if mo <= 2 { mo + 9 } else { mo - 3 };
    let yp = if mo <= 2 { y - 1 } else { y };
    let era = yp.div_euclid(400);
    let yoe = yp - era * 400;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + doe - 719468;
    let sec = days * 86400 + h * 3600 + mi * 60 + se;
    if sec < 0 {
        return None;
    }
    Some(sec as u64 * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_dig_top_articles() {
        let html = r#"
        <h2>トップニュース</h2>
        <article class="top-article">
          <a class="top-article-inner" href="/articles/-/2891428?display=1">
            <h3 class="top-feature-article-content__title">福岡県議会・蔵内勇夫議長　議員辞職する意向表明</h3>
          </a>
        </article>
        <a href="/articles/-/2891432?display=1"><h3>全国的に「猛暑日」続出　大分・日田市で40℃に迫る見込み</h3></a>
        <span>2時間前</span>
        "#;
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        push_dig(html, &mut out, &mut seen);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].url, "https://newsdig.tbs.co.jp/articles/-/2891428");
        assert!(out[0].title.contains("蔵内"));
        assert!(out[1].title.contains("猛暑日"));
    }

    #[test]
    fn parse_rss_prefers_dig_url() {
        let rss = r#"
        <item>
          <title>テスト速報 - TBS NEWS DIG</title>
          <link>https://news.google.com/rss/articles/ABC</link>
          <description><a href="https://newsdig.tbs.co.jp/articles/-/2890001?display=1">続き</a></description>
        </item>
        "#;
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        push_rss(rss, &mut out, &mut seen);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "テスト速報");
        assert_eq!(out[0].url, "https://newsdig.tbs.co.jp/articles/-/2890001");
    }

    #[test]
    fn parse_atom_entry() {
        let atom = r#"
        <feed>
          <entry>
            <title>Atomの見出しですよ</title>
            <link href="https://example.com/n/1"/>
          </entry>
        </feed>
        "#;
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        push_rss(atom, &mut out, &mut seen);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "Atomの見出しですよ");
        assert_eq!(out[0].url, "https://example.com/n/1");
    }

    #[test]
    fn default_feed_is_dig_rss() {
        let cfg = WidgetCfg::default();
        let feeds = news_feeds(&cfg);
        assert_eq!(feeds, vec![DIG_RSS.to_string()]);
    }

    #[test]
    fn parse_slack_mentions() {
        let raw = r#"{
          "ok": true,
          "messages": {
            "matches": [
              {
                "text": "レビューお願いします",
                "username": "user1",
                "permalink": "https://x.slack.com/archives/C1/p1",
                "ts": "1710000000.0001",
                "channel": { "name": "eng" }
              },
              {
                "text": "レビューお願いします",
                "username": "user1",
                "permalink": "https://x.slack.com/archives/C1/p1",
                "ts": "1710000000.0001"
              }
            ]
          }
        }"#;
        let mut out = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        push_slack_search(raw, &mut out, &mut seen);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].from, "user1");
        assert!(out[0].title.contains("レビュー"));
        assert!(out[0].url.contains("slack.com"));
    }

    #[test]
    fn resolve_ticker_aliases() {
        assert_eq!(resolve_symbol("日経").0, "^N225");
        assert_eq!(resolve_symbol("nikkei").0, "^N225");
        assert_eq!(resolve_symbol("ドル円").0, "USDJPY=X");
        assert_eq!(resolve_symbol("AAPL").0, "AAPL");
        assert_eq!(resolve_symbol("7203").0, "7203.T");
        let n = normalize_ticker(&Ticker {
            symbol: "btc".into(),
            name: String::new(),
            chart: false,
        })
        .unwrap();
        assert_eq!(n.symbol, "BTC-USD");
        assert_eq!(n.name, "BTC");
        let d = normalize_tickers(vec![
            ticker("^N225", "日経"),
            ticker("^N225", "日経"),
            ticker("btc", ""),
        ]);
        assert_eq!(d.len(), 2);
    }

    #[test]
    fn spark_skips_null_closes() {
        let it = serde_json::json!({
            "response": [{
                "indicators": { "quote": [{ "close": [100.0, null, 102.5, 0.0, 99.0] }] }
            }]
        });
        assert_eq!(spark_closes(&it), vec![100.0, 102.5, 99.0]);
    }

    #[test]
    fn rss_link_and_between_decode_entities_and_cdata() {
        assert_eq!(
            between("<title><![CDATA[A &amp; B]]></title>", "<title>", "</title>"),
            "A & B"
        );
        assert_eq!(
            between(
                "<title>1 &lt; 2 &amp; &quot;3&quot; &#39;x&#39;</title>",
                "<title>",
                "</title>"
            ),
            "1 < 2 & \"3\" 'x'"
        );
        assert_eq!(
            rss_link(
                "<item><link rel=\"alternate\" href=\"https://example.com/a?x=1&amp;y=2\"/></item>"
            ),
            "https://example.com/a?x=1&y=2"
        );
    }
}
