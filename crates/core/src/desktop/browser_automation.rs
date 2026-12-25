//! The preview and MCP share a browser session. Drivers take authorized requests
//! from its queue and report observations through the same permission boundary.

use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, VecDeque},
    io::Write,
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Mutex, OnceLock, Weak},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use url::Url;

pub const BAD_URL: &str = "HTTP または HTTPS の URL を入力してください";
pub const NOT_ALLOWED: &str = "このサイトは AI に許可されていません";
pub const BLOCKED: &str = "許可していないサイトへの移動を止めました";
pub const TAKEN_OVER: &str = "利用者がブラウザを操作中です";
pub const BUSY: &str = "AI がブラウザを操作中です";
pub const UNAVAILABLE: &str = "ブラウザを開けませんでした";
pub const NO_PAGE: &str = "プレビューを開いてください";
pub const INTERRUPTED: &str = "AI のブラウザ操作を止めました";
pub const TIMEOUT: &str = "ブラウザの応答がありません";
pub const FAILED: &str = "ブラウザを操作できませんでした";
pub const MISSING_ELEMENT: &str = "指定した要素が見つかりません";
pub const INVALID_INPUT: &str = "指定した欄に入力できませんでした";
pub const SAVE_SITES_FAILED: &str = "許可サイトを保存できませんでした";
pub const CAPTURE_FAILED: &str = "スクリーンショットを保存できませんでした";

pub type Sites = BTreeMap<String, bool>;
#[derive(Default, Deserialize, Serialize)]
struct Preferences {
    #[serde(default)]
    sites: Sites,
}

fn preferences_path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("browser-automation.json")
}

pub fn load_sites(home: &Path) -> Sites {
    std::fs::read(preferences_path(home))
        .ok()
        .and_then(|raw| serde_json::from_slice::<Preferences>(&raw).ok())
        .unwrap_or_default()
        .sites
}

pub fn save_sites(home: &Path, sites: &Sites) -> Result<(), &'static str> {
    let path = preferences_path(home);
    let dir = path.parent().expect("browser settings have a parent");
    let bytes = serde_json::to_vec_pretty(&Preferences {
        sites: sites.clone(),
    })
    .map_err(|_| SAVE_SITES_FAILED)?;
    crate::events::ensure_dir(dir)
        .and_then(|()| crate::events::save_atomic(dir, &path, &bytes))
        .map_err(|_| SAVE_SITES_FAILED)
}

pub const HISTORY_LIMIT: usize = 200;

pub fn web_url(raw: &str) -> Result<Url, &'static str> {
    let raw = raw.trim();
    let (scheme, authority) = raw.split_once("://").ok_or(BAD_URL)?;
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || authority.starts_with('/')
        || raw.len() > 8192
        || raw.contains('\\')
        || raw.chars().any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return Err(BAD_URL);
    }
    let url = Url::parse(raw).map_err(|_| BAD_URL)?;
    if url.host().is_none() || !url.username().is_empty() || url.password().is_some() {
        return Err(BAD_URL);
    }
    Ok(url)
}

pub fn origin(raw: &str) -> Result<String, &'static str> {
    Ok(web_url(raw)?.origin().ascii_serialization())
}

fn allowed(sites: &Sites, raw: &str) -> Result<(), &'static str> {
    let origin = origin(raw)?;
    if sites.get(&origin) == Some(&true) {
        Ok(())
    } else {
        Err(NOT_ALLOWED)
    }
}

fn safe_url(raw: &str) -> Option<String> {
    let mut url = web_url(raw).ok()?;
    url.set_query(None);
    url.set_fragment(None);
    Some(url.into())
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Navigate {
        url: String,
    },
    Click {
        selector: String,
    },
    #[serde(alias = "type")]
    Fill {
        selector: String,
        text: String,
    },
    Press {
        key: Key,
    },
    Scroll {
        #[serde(default)]
        x: i32,
        #[serde(default)]
        y: i32,
    },
    #[serde(alias = "snapshot")]
    Observe,
    Evaluate {
        selector: String,
        property: Property,
    },
}

#[derive(Deserialize, Serialize)]
pub enum Key {
    Enter,
    Tab,
    Escape,
    Space,
    ArrowUp,
    ArrowDown,
}

#[derive(Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Property {
    Text,
    Visible,
    Enabled,
    Checked,
    Count,
}

impl Action {
    fn name(&self) -> &'static str {
        match self {
            Self::Navigate { .. } => "navigate",
            Self::Click { .. } => "click",
            Self::Fill { .. } => "fill",
            Self::Press { .. } => "press",
            Self::Scroll { .. } => "scroll",
            Self::Observe => "observe",
            Self::Evaluate { .. } => "evaluate",
        }
    }
}

#[derive(Clone, Deserialize, Serialize, Default)]
#[serde(default)]
pub struct Observation {
    pub url: String,
    pub title: String,
    pub dom: Vec<Element>,
    pub console: Vec<ConsoleEntry>,
    pub network: Vec<String>,
    pub value: Option<serde_json::Value>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct Element {
    pub tag: String,
    pub label: String,
    pub selector: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct ConsoleEntry {
    pub level: String,
    pub message: String,
}

#[derive(Clone, Serialize)]
pub struct Record {
    pub time_ms: u64,
    pub action: &'static str,
    pub url: Option<String>,
    pub ok: bool,
    pub error: Option<&'static str>,
    pub console_errors: usize,
    pub console: Vec<ConsoleEntry>,
    pub screenshot: Option<PathBuf>,
}

impl Record {
    pub fn timestamp(&self) -> String {
        crate::sys::utc_timestamp(self.time_ms)
    }
}

#[derive(Serialize)]
pub struct Report {
    pub operation: Record,
    #[serde(flatten)]
    pub page: Observation,
}

#[derive(Serialize)]
pub struct State {
    pub takeover: bool,
    pub busy: bool,
    pub url: Option<String>,
    pub sites: Sites,
}

struct Pending {
    id: u64,
    action: &'static str,
    url: Option<String>,
    response: mpsc::Sender<Result<Report, &'static str>>,
}

enum NavigationGuard {
    Active,
    ExplicitMainLoad,
}

#[derive(Default)]
struct Inner {
    state_url: Option<String>,
    sites: Sites,
    takeover: bool,
    navigation_guard: Option<NavigationGuard>,
    next_id: u64,
    revision: u64,
    queue: Option<(u64, Action)>,
    pending: Option<Pending>,
    history: VecDeque<Record>,
    sensitive: VecDeque<String>,
    screenshots: Option<tempfile::TempDir>,
}

#[derive(Clone, Default)]
pub struct Browser(Arc<Mutex<Inner>>);

static DESKTOPS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Mutex<Inner>>>>> = OnceLock::new();

fn desktops() -> &'static Mutex<BTreeMap<PathBuf, Weak<Mutex<Inner>>>> {
    DESKTOPS.get_or_init(Mutex::default)
}

impl Browser {
    pub fn connect(&self, home: &Path) {
        let mut desktops = desktops().lock().unwrap();
        desktops.retain(|_, session| session.strong_count() > 0);
        desktops.insert(home.to_owned(), Arc::downgrade(&self.0));
    }

    pub fn desktop(home: &Path) -> Option<Self> {
        desktops().lock().unwrap().get(home)?.upgrade().map(Self)
    }

    pub fn set_sites(&self, sites: Sites) {
        let mut state = self.0.lock().unwrap();
        if state.sites != sites {
            state.cancel(INTERRUPTED);
            state.sites = sites;
            state.revision += 1;
        }
    }

    pub fn set_page(&self, url: Option<&str>) {
        let mut state = self.0.lock().unwrap();
        if state.state_url.as_deref() != url {
            state.state_url = url.map(str::to_owned);
            state.revision += 1;
        }
    }

    pub fn manual_navigation(&self) {
        let mut state = self.0.lock().unwrap();
        state.cancel(INTERRUPTED);
    }

    pub fn set_takeover(&self, enabled: bool) {
        let mut state = self.0.lock().unwrap();
        if state.takeover != enabled {
            state.takeover = enabled;
            state.revision += 1;
            if enabled {
                state.cancel(TAKEN_OVER);
            }
        }
    }

    pub fn state(&self) -> State {
        let state = self.0.lock().unwrap();
        State {
            takeover: state.takeover,
            busy: state.pending.is_some(),
            url: state
                .state_url
                .as_deref()
                .filter(|url| !state.takeover && allowed(&state.sites, url).is_ok())
                .and_then(safe_url)
                .map(|mut url| {
                    state.redact_text(&mut url);
                    url
                }),
            sites: state.sites.clone(),
        }
    }

    pub fn revision(&self) -> u64 {
        self.0.lock().unwrap().revision
    }

    pub fn history(&self) -> Vec<Record> {
        self.0
            .lock()
            .unwrap()
            .history
            .iter()
            .rev()
            .cloned()
            .collect()
    }

    pub fn clear_history(&self) {
        let mut state = self.0.lock().unwrap();
        state.history.clear();
        state.sensitive.clear();
        state.screenshots = None;
        state.revision += 1;
    }

    /// Called by the preview's native navigation policy, including for redirects.
    pub fn allows_navigation(&self, url: &str, main_frame: bool) -> Option<bool> {
        let mut state = self.0.lock().unwrap();
        let guard = state.navigation_guard.as_ref()?;
        let target = match url.split_once(':') {
            Some((scheme, inner)) if scheme.eq_ignore_ascii_case("blob") => inner,
            _ => url,
        };
        let allowed = matches!(url, "about:blank" | "about:srcdoc")
            || allowed(&state.sites, target).is_ok();
        if !allowed && (main_frame || matches!(guard, NavigationGuard::ExplicitMainLoad)) {
            state.cancel(BLOCKED);
        }
        Some(allowed)
    }

    pub fn main_navigation_committed(&self) {
        let mut state = self.0.lock().unwrap();
        if matches!(state.navigation_guard, Some(NavigationGuard::ExplicitMainLoad)) {
            state.navigation_guard = Some(NavigationGuard::Active);
        }
    }

    pub fn submit(
        &self,
        action: Action,
        active: impl Fn() -> bool,
    ) -> Result<Report, &'static str> {
        if !active() {
            return Err(INTERRUPTED);
        }
        let (sender, receiver) = mpsc::channel();
        let id = {
            let mut state = self.0.lock().unwrap();
            if state.takeover {
                return Err(TAKEN_OVER);
            }
            let url = match &action {
                Action::Navigate { url } => url,
                _ => state.state_url.as_ref().ok_or(NO_PAGE)?,
            };
            if let Err(error) = allowed(&state.sites, url) {
                let url = safe_url(url);
                state.record(action.name(), url, Some(error), &[], None);
                return Err(error);
            }
            if state.pending.is_some() {
                return Err(BUSY);
            }
            let url = safe_url(url);
            state.next_id += 1;
            let id = state.next_id;
            state.pending = Some(Pending {
                id,
                action: action.name(),
                url,
                response: sender,
            });
            state.queue = Some((id, action));
            state.revision += 1;
            id
        };
        let deadline = Instant::now() + Duration::from_secs(12);
        loop {
            if !active() || Instant::now() >= deadline {
                let error = if Instant::now() >= deadline {
                    TIMEOUT
                } else {
                    INTERRUPTED
                };
                self.finish(id, Err(error));
                return Err(error);
            }
            match receiver.recv_timeout(Duration::from_millis(50)) {
                Ok(result) if active() => return result,
                Ok(_) => return Err(INTERRUPTED),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(INTERRUPTED),
            }
        }
    }

    pub fn dispatch(&self, driver: &mut impl Driver) {
        let next = self.0.lock().unwrap().queue.take();
        if let Some((id, action)) = next {
            driver.execute(Request {
                browser: self.clone(),
                id,
                action,
            });
        }
    }

    fn finish(&self, id: u64, result: Result<(Observation, Option<Vec<u8>>), &'static str>) {
        let mut state = self.0.lock().unwrap();
        if state.pending.as_ref().is_none_or(|p| p.id != id) {
            return;
        }
        let pending = state.pending.take().unwrap();
        state.queue = None;
        state.navigation_guard = None;
        let result = result.and_then(|(mut page, image)| {
            allowed(&state.sites, &page.url).map_err(|_| BLOCKED)?;
            let url = safe_url(&page.url).ok_or(BAD_URL)?;
            state.state_url = Some(page.url);
            page.url = url.clone();
            state.redact(&mut page);
            let screenshot = image.and_then(|png| match state.save_screenshot(&png) {
                Ok(path) => Some(path),
                Err(_) => {
                    crate::dlog::kv("browser.screenshot", &[("result", CAPTURE_FAILED)]);
                    None
                }
            });
            let operation =
                state.record(pending.action, Some(url), None, &page.console, screenshot);
            Ok(Report { operation, page })
        });
        if let Err(error) = result {
            state.record(pending.action, pending.url, Some(error), &[], None);
        }
        let _ = pending.response.send(result);
    }
}

impl Inner {
    fn cancel(&mut self, error: &'static str) {
        self.queue = None;
        self.navigation_guard = None;
        if let Some(pending) = self.pending.take() {
            self.record(pending.action, pending.url, Some(error), &[], None);
            let _ = pending.response.send(Err(error));
        }
    }

    fn record(
        &mut self,
        action: &'static str,
        url: Option<String>,
        error: Option<&'static str>,
        console: &[ConsoleEntry],
        screenshot: Option<PathBuf>,
    ) -> Record {
        let mut url = url;
        if let Some(url) = &mut url {
            self.redact_text(url);
        }
        let record = Record {
            time_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            action,
            url,
            ok: error.is_none(),
            error,
            console_errors: console
                .iter()
                .filter(|entry| entry.level == "error")
                .count(),
            console: console
                .iter()
                .filter(|entry| entry.level == "error")
                .chain(console.iter().filter(|entry| entry.level == "warn"))
                .chain(console.iter().filter(|entry| entry.level == "log"))
                .take(8)
                .cloned()
                .collect(),
            screenshot,
        };
        self.history.push_back(record.clone());
        if self.history.len() > HISTORY_LIMIT {
            if let Some(path) = self.history.pop_front().and_then(|item| item.screenshot) {
                if std::fs::remove_file(path).is_err() {
                    crate::dlog::kv("browser.screenshot", &[("result", "cleanup_failed")]);
                }
            }
        }
        self.revision += 1;
        record
    }

    fn redact_text(&self, value: &mut String) {
        if self.sensitive.is_empty() {
            return;
        }
        const MASK: &str = "[masked]";
        let mut secrets: Vec<_> = self.sensitive.iter().collect();
        secrets.sort_by_key(|secret| std::cmp::Reverse(secret.len()));
        let mut masked = String::new();
        for (index, mut rest) in value.split(MASK).enumerate() {
            if index > 0 {
                masked.push_str(MASK);
            }
            while let Some((offset, secret)) = secrets
                .iter()
                .filter_map(|secret| rest.find(secret.as_str()).map(|offset| (offset, secret)))
                .min_by_key(|(offset, _)| *offset)
            {
                masked.push_str(&rest[..offset]);
                masked.push_str(MASK);
                rest = &rest[offset + secret.len()..];
            }
            masked.push_str(rest);
        }
        *value = masked;
    }

    fn redact(&self, page: &mut Observation) {
        let text = |value: &mut String| self.redact_text(value);
        text(&mut page.url);
        text(&mut page.title);
        for entry in &mut page.console {
            text(&mut entry.message);
        }
        for entry in &mut page.dom {
            text(&mut entry.label);
        }
        for entry in &mut page.network {
            text(entry);
        }
        if let Some(serde_json::Value::String(value)) = &mut page.value {
            text(value);
        }
    }

    fn save_screenshot(&mut self, png: &[u8]) -> std::io::Result<PathBuf> {
        if self.screenshots.is_none() {
            let mut builder = tempfile::Builder::new();
            builder.prefix("hisyocode-browser-");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                builder.permissions(std::fs::Permissions::from_mode(0o700));
            }
            self.screenshots = Some(builder.tempdir()?);
        }
        let mut file = tempfile::Builder::new()
            .suffix(".png")
            .tempfile_in(self.screenshots.as_ref().unwrap().path())?;
        file.write_all(png)?;
        file.keep()
            .map(|(_, path)| path)
            .map_err(|error| error.error)
    }
}

/// A driver may post work to a UI thread and finish the request later.
pub trait Driver {
    fn execute(&mut self, request: Request);
}

pub struct Request {
    browser: Browser,
    id: u64,
    pub action: Action,
}

impl Request {
    pub fn current(&self) -> bool {
        self.browser
            .0
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .is_some_and(|p| p.id == self.id)
    }

    /// Check again against the native WebView URL immediately before dispatch.
    pub fn authorize(&self, native_url: &str) -> Result<(), &'static str> {
        let mut state = self.browser.0.lock().unwrap();
        if state.takeover {
            return Err(TAKEN_OVER);
        }
        if state.pending.as_ref().is_none_or(|p| p.id != self.id) {
            return Err(INTERRUPTED);
        }
        let url = match &self.action {
            Action::Navigate { url } => url,
            _ => native_url,
        };
        allowed(&state.sites, url)?;
        state.navigation_guard = Some(NavigationGuard::Active);
        Ok(())
    }

    pub fn begin_main_navigation(&self) -> Result<(), &'static str> {
        let mut state = self.browser.0.lock().unwrap();
        if state.pending.as_ref().is_none_or(|pending| pending.id != self.id) {
            return Err(INTERRUPTED);
        }
        state.navigation_guard = Some(NavigationGuard::ExplicitMainLoad);
        Ok(())
    }

    pub fn remember_sensitive_fill(&self) {
        let Action::Fill { text, .. } = &self.action else {
            return;
        };
        let mut state = self.browser.0.lock().unwrap();
        if state.pending.as_ref().is_some_and(|pending| pending.id == self.id)
            && !text.is_empty()
            && !state.sensitive.contains(text)
        {
            if state.sensitive.len() == HISTORY_LIMIT {
                state.sensitive.pop_front();
            }
            state.sensitive.push_back(text.clone());
        }
    }

    pub fn finish(self, result: Result<(Observation, Option<Vec<u8>>), &'static str>) {
        self.browser.finish(self.id, result);
    }
}

impl Drop for Request {
    fn drop(&mut self) {
        self.browser.finish(self.id, Err(INTERRUPTED));
    }
}

#[cfg(test)]
mod tests;
