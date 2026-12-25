//! User-approved desktop input, shared by the desktop UI and its embedded MCP server.
use std::{
    collections::{BTreeMap, VecDeque},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock, Weak,
    },
    time::Instant,
};

use serde::{Deserialize, Serialize};

use crate::desktop::window_capture::{self, Window};

pub const PAUSED: &str = "操作を引き取っています";
pub const INTERRUPTED: &str = "AI 操作を中断しました";
pub const DENIED: &str = "このアプリの操作は許可されていません";
pub const PROTECTED: &str = "このウィンドウは保護されています";
pub const BAD_INPUT: &str = "操作の入力を確認してください";
pub const OUTSIDE: &str = "座標がウィンドウの外にあります";
pub const UNAVAILABLE: &str = "この環境ではアプリを操作できません";
pub const NOT_READY: &str = "デスクトップ版でアプリ操作を開いてください";
pub const ACTION_FAILED: &str = "アプリを操作できませんでした";
pub const NOT_FRONT: &str = "対象のウィンドウを手前に出してください";
const SAVE_FAILED: &str = "アプリ操作の設定を保存できませんでした";
const IMAGE_FAILED: &str = "操作画像を保存できませんでした";
const HISTORY_LIMIT: usize = 200;
const IMAGE_LIMIT: usize = 50;
// The low bit is the pause state. The remaining bits identify the operations it supersedes.
const PAUSE_BIT: u64 = 1;
const NEXT_REVISION: u64 = 2;

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct Preferences {
    pub allowed: BTreeMap<String, String>,
    pub paused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bounds {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Bounds {
    pub(crate) fn point(self, x: u32, y: u32) -> Result<(i32, i32), &'static str> {
        if x >= self.width || y >= self.height {
            return Err(OUTSIDE);
        }
        let convert = |start, offset| {
            i32::try_from(i64::from(start) + i64::from(offset)).map_err(|_| OUTSIDE)
        };
        Ok((convert(self.x, x)?, convert(self.y, y)?))
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Target {
    window: Window,
    pub app_id: String,
    pub bounds: Bounds,
}

impl Target {
    pub fn new(window: Window, app_id: &str, bounds: Bounds) -> Self {
        Self {
            window,
            app_id: normalize(app_id),
            bounds,
        }
    }

    pub fn window(&self) -> &Window {
        &self.window
    }

    pub(crate) fn protected(&self) -> bool {
        let protected = |name: &str| {
            let compact: String = name
                .to_lowercase()
                .chars()
                .filter(|ch| ch.is_alphanumeric())
                .collect();
            compact.contains("hisyocode")
                || compact.contains("password")
                || [
                    "1password",
                    "bitwarden",
                    "keepass",
                    "lastpass",
                    "dashlane",
                    "keychain",
                    "credential",
                    "protonpass",
                    "enpass",
                    "roboform",
                    "nordpass",
                    "gnomekeyring",
                    "kwallet",
                    "seahorse",
                ]
                .iter()
                .any(|part| compact.contains(part))
        };
        let mut identity = self.app_id.split('\0');
        let exe = identity.next().unwrap_or_default();
        let name = exe.rsplit(['/', '\\']).next().unwrap_or(exe);
        self.window.pid() == 0
            || self.window.pid() == std::process::id()
            || self.app_id.is_empty()
            || protected(name)
            || identity.any(protected)
            || protected(&self.window.app)
            || window_capture::sensitive(&self.window.title)
    }
}

fn normalize(name: &str) -> String {
    if cfg!(target_os = "linux") && name.starts_with('/') {
        return name.to_owned();
    }
    let name = name.trim().to_lowercase();
    name.strip_suffix(".exe").unwrap_or(&name).to_owned()
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Button {
    Left,
    Right,
    Double,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Click { x: u32, y: u32, button: Button },
    Text { text: String },
    Key { key: String },
    Scroll { x: u32, y: u32, dx: i32, dy: i32 },
}

const PLAIN_KEYS: &[&str] = &[
    "Enter",
    "Tab",
    "Escape",
    "Backspace",
    "Delete",
    "Space",
    "Left",
    "Right",
    "Up",
    "Down",
    "Home",
    "End",
    "PageUp",
    "PageDown",
];
const SHORTCUT_KEYS: &[&str] = &["A", "C", "V", "X", "Z", "Y", "F", "S"];

impl Action {
    fn validate(&self) -> Result<(), &'static str> {
        let valid = match self {
            Self::Click { .. } => true,
            Self::Text { text } => {
                !text.is_empty()
                    && text.len() <= 4096
                    && !text
                        .chars()
                        .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
            }
            Self::Key { key } => {
                PLAIN_KEYS.contains(&key.as_str())
                    || key.split_once('+').is_some_and(|(modifier, key)| {
                        (modifier == "Ctrl" || (cfg!(target_os = "macos") && modifier == "Cmd"))
                            && SHORTCUT_KEYS.contains(&key)
                    })
            }
            Self::Scroll { dx, dy, .. } => {
                (-20..=20).contains(dx) && (-20..=20).contains(dy) && (*dx != 0 || *dy != 0)
            }
        };
        valid.then_some(()).ok_or(BAD_INPUT)
    }

    pub(crate) fn point(&self) -> Option<(u32, u32)> {
        match *self {
            Self::Click { x, y, .. } | Self::Scroll { x, y, .. } => Some((x, y)),
            _ => None,
        }
    }

    fn summary(&self) -> &'static str {
        match self {
            Self::Click {
                button: Button::Left,
                ..
            } => "クリック",
            Self::Click {
                button: Button::Right,
                ..
            } => "右クリック",
            Self::Click {
                button: Button::Double,
                ..
            } => "ダブルクリック",
            Self::Text { .. } => "文字入力",
            Self::Key { .. } => "キー送信",
            Self::Scroll { .. } => "スクロール",
        }
    }
}

pub struct Observation {
    pub bounds: Bounds,
    pub png: Vec<u8>,
    pub text: Option<String>,
}

pub trait Driver: Send + Sync {
    fn target(
        &self,
        id: u64,
        pid: u32,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<Target, &'static str> {
        self.windows(check)?
            .into_iter()
            .find(|target| target.window.id() == id && target.window.pid() == pid)
            .ok_or(window_capture::WINDOW_CHANGED)
    }

    fn windows(
        &self,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<Vec<Target>, &'static str>;
    fn observe(
        &self,
        target: &Target,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<Observation, &'static str>;
    fn act(
        &self,
        target: &Target,
        action: &Action,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<(), &'static str>;
}

pub struct Desktop;
impl Driver for Desktop {
    fn target(
        &self,
        id: u64,
        pid: u32,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<Target, &'static str> {
        window_capture::control_target(id, pid, check)
    }

    fn windows(
        &self,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<Vec<Target>, &'static str> {
        window_capture::control_windows(check)
    }

    fn observe(
        &self,
        target: &Target,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<Observation, &'static str> {
        window_capture::control_observe(target, check)
    }

    fn act(
        &self,
        target: &Target,
        action: &Action,
        check: &dyn Fn() -> Result<(), &'static str>,
    ) -> Result<(), &'static str> {
        window_capture::control_act(target, action, check)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Entry {
    pub at_ms: u64,
    pub id: u64,
    pub pid: u32,
    pub app: String,
    pub title: String,
    pub operation: &'static str,
    pub detail: String,
    pub error: Option<&'static str>,
    pub observation_error: Option<&'static str>,
    pub image: Option<PathBuf>,
}

pub struct Outcome {
    pub bounds: Option<Bounds>,
    pub entry: Entry,
    pub text: Option<String>,
    pub png: Option<Vec<u8>>,
}

struct Record {
    entry: Entry,
    image: Option<tempfile::NamedTempFile>,
}

#[derive(Default)]
struct State {
    prefs: Preferences,
    history: VecDeque<Record>,
    images: Option<tempfile::TempDir>,
}

pub struct Controller {
    home: PathBuf,
    driver: Box<dyn Driver>,
    state: Mutex<State>,
    operation: Mutex<()>,
    revision: AtomicU64,
    closed: AtomicBool,
    busy: AtomicBool,
    history_revision: AtomicU64,
}

static DESKTOPS: OnceLock<Mutex<BTreeMap<PathBuf, Weak<Controller>>>> = OnceLock::new();

pub fn desktop(home: &Path) -> Option<Arc<Controller>> {
    DESKTOPS
        .get()?
        .lock()
        .unwrap()
        .get(home)?
        .upgrade()
        .filter(|controller| !controller.closed.load(Ordering::SeqCst))
}

pub fn register_desktop(home: &Path) -> Arc<Controller> {
    register_driver(home, Desktop)
}

pub fn register_driver(home: &Path, driver: impl Driver + 'static) -> Arc<Controller> {
    let mut desktops = DESKTOPS.get_or_init(Mutex::default).lock().unwrap();
    if let Some(controller) = desktops
        .get(home)
        .and_then(Weak::upgrade)
        .filter(|controller| !controller.closed.load(Ordering::SeqCst))
    {
        return controller;
    }
    let controller = Arc::new(Controller::new(home, driver));
    desktops.insert(home.to_owned(), Arc::downgrade(&controller));
    controller
}

impl Controller {
    pub fn new(home: &Path, driver: impl Driver + 'static) -> Self {
        let prefs = std::fs::read(home.join(".hisyocode").join("app-control.json"))
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Preferences>(&bytes).ok())
            .unwrap_or_default();
        Self {
            home: home.to_owned(),
            driver: Box::new(driver),
            closed: AtomicBool::new(false),
            busy: AtomicBool::new(false),
            history_revision: AtomicU64::new(0),
            operation: Mutex::new(()),
            revision: AtomicU64::new(u64::from(prefs.paused)),
            state: Mutex::new(State {
                prefs,
                ..State::default()
            }),
        }
    }

    pub fn shutdown(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.clear_history();
    }

    pub fn preferences(&self) -> Preferences {
        self.state.lock().unwrap().prefs.clone()
    }

    pub fn busy(&self) -> bool {
        self.busy.load(Ordering::SeqCst)
    }

    fn save(&self, prefs: &Preferences) -> Result<(), &'static str> {
        let dir = self.home.join(".hisyocode");
        crate::events::ensure_dir(&dir).map_err(|_| SAVE_FAILED)?;
        let bytes = serde_json::to_vec_pretty(prefs).map_err(|_| SAVE_FAILED)?;
        crate::events::save_atomic(&dir, &dir.join("app-control.json"), &bytes)
            .map_err(|_| SAVE_FAILED)
    }

    fn pause_now(&self) {
        let _ = self
            .revision
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |revision| {
                (revision & PAUSE_BIT == 0)
                    .then(|| revision.wrapping_add(NEXT_REVISION) | PAUSE_BIT)
            });
    }

    pub fn set_paused(&self, paused: bool) -> Result<(), &'static str> {
        if paused {
            self.pause_now();
        }
        let mut state = self.state.lock().unwrap();
        if paused {
            self.pause_now();
            state.prefs.paused = true;
        } else if !state.prefs.paused {
            return Ok(());
        }
        let mut prefs = state.prefs.clone();
        prefs.paused = paused;
        self.save(&prefs)?;
        state.prefs = prefs;
        if !paused {
            self.revision.fetch_and(!PAUSE_BIT, Ordering::SeqCst);
        }
        Ok(())
    }

    pub fn allow(&self, target: &Target) -> Result<(), &'static str> {
        if target.protected() {
            return Err(PROTECTED);
        }
        let mut state = self.state.lock().unwrap();
        let mut prefs = state.prefs.clone();
        prefs
            .allowed
            .insert(target.app_id.clone(), target.window.app.clone());
        self.save(&prefs)?;
        state.prefs = prefs;
        Ok(())
    }

    pub fn revoke(&self, id: &str) -> Result<(), &'static str> {
        let mut state = self.state.lock().unwrap();
        if state.prefs.allowed.remove(id).is_some() {
            self.revision.fetch_add(NEXT_REVISION, Ordering::SeqCst);
        }
        self.save(&state.prefs)
    }

    pub fn history_revision(&self) -> u64 {
        self.history_revision.load(Ordering::Relaxed)
    }

    pub fn history(&self) -> Vec<Entry> {
        self.state
            .lock()
            .unwrap()
            .history
            .iter()
            .rev()
            .map(|row| row.entry.clone())
            .collect()
    }

    pub fn clear_history(&self) {
        let mut state = self.state.lock().unwrap();
        state.history.clear();
        state.images = None;
        self.history_revision.fetch_add(1, Ordering::Relaxed);
    }

    pub fn available(&self) -> Result<Vec<Target>, &'static str> {
        self.driver.windows(&|| Ok(())).map(|windows| {
            windows
                .into_iter()
                .filter(|target| !target.protected())
                .collect()
        })
    }

    fn check(&self, revision: u64, active: &dyn Fn() -> bool) -> Result<(), &'static str> {
        self.check_local(revision)?;
        if !active() {
            return Err(INTERRUPTED);
        }
        self.check_local(revision)
    }

    fn check_local(&self, revision: u64) -> Result<(), &'static str> {
        let current = self.revision.load(Ordering::SeqCst);
        if current & !PAUSE_BIT != revision & !PAUSE_BIT || self.closed.load(Ordering::SeqCst) {
            return Err(INTERRUPTED);
        }
        if current & PAUSE_BIT != 0 || revision & PAUSE_BIT != 0 {
            return Err(PAUSED);
        }
        Ok(())
    }

    pub fn windows(
        &self,
        active: &dyn Fn() -> bool,
    ) -> Result<(BTreeMap<String, String>, Vec<Target>), &'static str> {
        let revision = self.revision.load(Ordering::SeqCst);
        let check = || self.check(revision, active);
        check()?;
        let allowed = self.preferences().allowed;
        let windows = if allowed.is_empty() {
            Vec::new()
        } else {
            self.driver.windows(&check)?
        };
        let windows = windows
            .into_iter()
            .filter(|target| !target.protected() && allowed.contains_key(&target.app_id))
            .collect();
        check()?;
        Ok((allowed, windows))
    }

    pub fn run(
        &self,
        id: u64,
        pid: u32,
        action: Option<&Action>,
        observe_after: bool,
        active: &dyn Fn() -> bool,
    ) -> Result<Outcome, &'static str> {
        let started = Instant::now();
        let operation = action.map_or("画面の確認", Action::summary);
        let mut entry = Entry {
            at_ms: std::time::UNIX_EPOCH
                .elapsed()
                .unwrap_or_default()
                .as_millis() as u64,
            id,
            pid,
            app: String::new(),
            title: String::new(),
            operation,
            detail: String::new(),
            error: None,
            observation_error: None,
            image: None,
        };
        let mut observation = None;

        let revision = self.revision.load(Ordering::SeqCst);
        let check = || self.check(revision, active);
        let result = (|| {
            check()?;
            if let Some(action) = action {
                action.validate()?;
            }
            let _operation = self.operation.lock().unwrap();
            check()?;
            self.busy.store(true, Ordering::SeqCst);
            let _busy = Busy(&self.busy);
            let allowed = self.preferences().allowed;
            if allowed.is_empty() {
                return Err(DENIED);
            }
            let target = self.driver.target(id, pid, &check)?;
            if target.protected() {
                return Err(PROTECTED);
            }
            if !allowed.contains_key(&target.app_id) {
                return Err(DENIED);
            }
            entry.app = target
                .window
                .app
                .chars()
                .filter(|ch| !ch.is_control())
                .take(150)
                .collect();
            entry.title = target
                .window
                .title
                .chars()
                .filter(|ch| !ch.is_control())
                .take(150)
                .collect();
            if let Some(action) = action {
                entry.detail = match action {
                    Action::Key { key } => key.clone(),
                    Action::Text { text } => format!("{}", text.chars().count()),
                    Action::Click { x, y, .. } => format!("({x}, {y})"),
                    Action::Scroll { x, y, dx, dy } => format!("({x}, {y}) ⇢ ({dx}, {dy})"),
                };
                if let Some((x, y)) = action.point() {
                    target.bounds.point(x, y)?;
                }
                check()?;
                self.driver.act(&target, action, &check)?;
            }
            if action.is_none() || observe_after {
                check()?;
                match self.driver.observe(&target, &check) {
                    Ok(value) => observation = Some(value),
                    Err(error) if action.is_some() => entry.observation_error = Some(error),
                    Err(error) => return Err(error),
                }
            }
            check()?;
            Ok(())
        })();
        let mut state = self.state.lock().unwrap();
        let result = result.and_then(|()| {
            self.check_local(revision)?;
            if let Some(value) = &observation {
                match save_image(&mut state, &value.png) {
                    Ok(image) => {
                        self.check_local(revision)?;
                        entry.image = Some(image.path().to_owned());
                        return Ok(Some(image));
                    }
                    Err(error) if action.is_some() => entry.observation_error = Some(error),
                    Err(error) => return Err(error),
                }
            }
            Ok(None)
        });
        entry.error = result.as_ref().err().copied();
        crate::dlog::kv(
            "app_control.run",
            &[
                ("window_id", &id.to_string()),
                ("pid", &pid.to_string()),
                ("operation", operation),
                (
                    "result",
                    entry.error.or(entry.observation_error).unwrap_or("ok"),
                ),
                ("elapsed_ms", &started.elapsed().as_millis().to_string()),
            ],
        );
        if !self.closed.load(Ordering::SeqCst) {
            state.history.push_back(Record {
                entry: entry.clone(),
                image: result.ok().flatten(),
            });
            trim_history(&mut state.history);
            self.history_revision.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(error) = entry.error {
            return Err(error);
        }
        Ok(Outcome {
            entry,
            bounds: observation.as_ref().map(|value| value.bounds),
            text: observation.as_mut().and_then(|value| value.text.take()),
            png: observation.map(|value| value.png),
        })
    }
}

struct Busy<'a>(&'a AtomicBool);
impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn trim_history(history: &mut VecDeque<Record>) {
    while history.len() > HISTORY_LIMIT {
        history.pop_front();
    }
    for row in history
        .iter_mut()
        .rev()
        .filter(|row| row.image.is_some())
        .skip(IMAGE_LIMIT)
    {
        row.image = None;
        row.entry.image = None;
    }
}

fn save_image(state: &mut State, png: &[u8]) -> Result<tempfile::NamedTempFile, &'static str> {
    use std::io::Write as _;
    if state.images.is_none() {
        let mut builder = tempfile::Builder::new();
        builder.prefix("hisyocode-app-control-");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            builder.permissions(std::fs::Permissions::from_mode(0o700));
        }
        let dir = builder.tempdir().map_err(|_| IMAGE_FAILED)?;
        #[cfg(windows)]
        crate::mcp_selection::restrict_windows_file(dir.path()).map_err(|_| IMAGE_FAILED)?;
        state.images = Some(dir);
    }
    let mut file = tempfile::Builder::new()
        .suffix(".png")
        .tempfile_in(state.images.as_ref().unwrap())
        .map_err(|_| IMAGE_FAILED)?;
    #[cfg(windows)]
    crate::mcp_selection::restrict_windows_file(file.path()).map_err(|_| IMAGE_FAILED)?;
    file.write_all(png).map_err(|_| IMAGE_FAILED)?;
    Ok(file)
}

#[cfg(test)]
mod tests;
