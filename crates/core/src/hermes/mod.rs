//! Hermes Desktop's shared gateway protocol over an SSH ticket channel.
mod transport;
mod view;

use crate::agent::SlashCommand;
use crate::dlog;
use crate::reconnect::Backoff;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use transport::{Connection, Error, Frame, Rpc};
use view::SlashOutput;

pub use view::{filter_rows, sidebar_rows, sidebar_rows_slice, source_counts, Detail, DetailDisplay, Prompt, SessionRow};

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct Config {
    pub enabled: bool,
    pub host: String,
    pub profile: String,
    #[serde(default = "default_source_filter")]
    pub source_filter: String,
}

fn default_source_filter() -> String {
    "desktop".into()
}

impl Default for Config {
    fn default() -> Self {
        Self {
            enabled: false,
            host: "hermes".into(),
            profile: String::new(),
            source_filter: default_source_filter(),
        }
    }
}

impl Config {
    pub fn load(home: &Path) -> Self {
        std::fs::read(home.join(".hisyocode/hermes.json"))
            .ok()
            .and_then(|raw| serde_json::from_slice(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        self.validate()?;
        let dir = home.join(".hisyocode");
        std::fs::create_dir_all(&dir).map_err(|_| "Hermes の設定を保存できません")?;
        let mut file =
            tempfile::NamedTempFile::new_in(&dir).map_err(|_| "Hermes の設定を保存できません")?;
        serde_json::to_writer_pretty(file.as_file_mut(), self)
            .map_err(|_| "Hermes の設定を保存できません")?;
        file.persist(dir.join("hermes.json"))
            .map_err(|_| "Hermes の設定を保存できません")?;
        Ok(())
    }

    fn validate(&self) -> Result<(), &'static str> {
        if self.host.is_empty()
            || self.host.starts_with('-')
            || !self
                .host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("SSH ホストには別名を入力");
        }
        if !self
            .profile
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("Hermes のプロファイル名を確認");
        }
        if !self
            .source_filter
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return Err("Hermes の経路フィルタを確認");
        }
        Ok(())
    }
}

#[derive(Clone, Default, Debug, PartialEq, Eq)]
pub struct Capabilities {
    pub transcript: bool,
    pub create: bool,
    pub submit: bool,
    pub interrupt: bool,
    active_list: bool,
    replay: bool,
    picker: bool,
    list_cursor: bool,
    client_kind: bool,
    create_request_id: bool,
    commands_catalog: bool,
    slash_exec: bool,
}

impl Capabilities {
    fn read(describe: &Value) -> Self {
        let has = |name: &str| contains(&describe["capabilities"], name);
        let creation = &describe["session_create"];
        let canonical = has("session-authority-v1") || has("durable-admission-v1");
        Self {
            transcript: has("session-transcript-v1"),
            create: contains(&creation["sources"], "gui")
                && contains(&creation["parameters"], "client"),
            submit: has("durable-admission-v1"),
            interrupt: canonical,
            active_list: canonical,
            replay: has("event-replay-v1"),
            picker: has("session-list-picker-v1"),
            list_cursor: has("session-list-cursor-v1"),
            client_kind: has("client-identity-v1"),
            create_request_id: contains(&creation["parameters"], "request_id"),
            commands_catalog: true,
            slash_exec: true,
        }
    }

    fn disable(&mut self, method: &str) {
        match method {
            "session.create" => self.create = false,
            "session.resume" => {
                self.submit = false;
                self.interrupt = false;
            }
            "prompt.submit" => self.submit = false,
            "session.interrupt" => self.interrupt = false,
            "session.transcript" => self.transcript = false,
            "session.active_list" => self.active_list = false,
            "session.events.since" => self.replay = false,
            "commands.catalog" => self.commands_catalog = false,
            "slash.exec" => self.slash_exec = false,
            _ => {}
        }
    }
}

fn contains(list: &Value, value: &str) -> bool {
    list.as_array()
        .is_some_and(|values| values.iter().any(|entry| entry == value))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Status {
    Connecting,
    Connected(String),
    Failed(String),
}

impl Status {
    pub fn label(&self) -> String {
        match self {
            Self::Connecting => "接続中".into(),
            Self::Connected(version) => format!("つながっている · {version}"),
            Self::Failed(reason) => reason.clone(),
        }
    }
}

pub enum Action {
    Open { id: String, generation: u64 },
    Close,
    Older(String),
    Refresh,
    Create { generation: u64 },
    Submit {
        session: String,
        text: String,
        voice: Option<u64>,
    },
    Interrupt(String),
    Respond {
        session: String,
        id: String,
        answers: Vec<String>,
    },
}

pub enum Update<T = DetailDisplay> {
    Status(Status),
    Capabilities(Capabilities),
    Sessions(Vec<SessionRow>),
    Activity { id: String, activity: crate::notify::Activity, request_id: Option<String> },
    TurnStarted { id: String, at: u64, seq: u64 },
    Detail(Box<T>),
    Created { id: String, generation: u64 },
    Commands { selection: Option<(String, u64)>, commands: Vec<SlashCommand> },
    Prefill { session: String, original: String, text: String },
    Accepted { session: String, text: String, voice: Option<u64> },
    SubmitFailed { voice: Option<u64>, reason: String },
    Error(String),
}

pub struct Client<T = DetailDisplay> {
    actions: Sender<Action>,
    updates: Receiver<Update<T>>,
    stop: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl Client {
    pub fn start(config: Config) -> Self {
        Self::start_with_detail(config, std::convert::identity)
    }
}

impl<T: Send + 'static> Client<T> {
    pub fn start_with_detail(config: Config, prepare_detail: fn(DetailDisplay) -> T) -> Self {
        let (actions, incoming) = mpsc::channel();
        let (outgoing, updates) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = stop.clone();
        let worker = thread::spawn(move || run(config, incoming, outgoing, &cancel, prepare_detail));
        Self {
            actions,
            updates,
            stop,
            worker: Some(worker),
        }
    }

    pub fn send(&self, action: Action) -> Result<(), String> {
        self.actions
            .send(action)
            .map_err(|_| "Hermes との接続が切れました".into())
    }

    pub fn updates(&self) -> impl Iterator<Item = Update<T>> + '_ {
        self.updates.try_iter()
    }

    pub fn stop_background(mut self) {
        self.request_stop();
        drop(self.worker.take());
    }
}

impl<T> Client<T> {
    fn request_stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl<T> Drop for Client<T> {
    fn drop(&mut self) {
        self.request_stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Default)]
struct Retry {
    backoff: Backoff,
    deadline: Duration,
}

impl Retry {
    fn failed(&mut self, now: Duration, connected_at: Option<Duration>) -> Duration {
        if let Some(connected_at) = connected_at {
            self.backoff
                .on_connected(now.saturating_sub(connected_at).as_millis() as u64);
        }
        let delay = Duration::from_millis(self.backoff.delay_ms(0));
        self.backoff.fail();
        self.deadline = now + delay;
        delay
    }

    fn remaining(&self, now: Duration) -> Duration {
        self.deadline.saturating_sub(now)
    }
}

fn run<T>(
    config: Config,
    actions: Receiver<Action>,
    updates: Sender<Update<T>>,
    stop: &AtomicBool,
    prepare_detail: fn(DetailDisplay) -> T,
) {
    let began = Instant::now();
    let mut retry = Retry::default();
    let mut selected = None;
    let mut slash_outputs = HashMap::new();
    while !stop.load(Ordering::Relaxed) {
        while !stop.load(Ordering::Relaxed) && !retry.remaining(began.elapsed()).is_zero() {
            match actions.recv_timeout(
                retry
                    .remaining(began.elapsed())
                    .min(Duration::from_millis(100)),
            ) {
                Ok(Action::Open { id, generation }) => selected = Some((id, generation)),
                Ok(Action::Close) => selected = None,
                Ok(Action::Submit { voice, .. }) => {
                    let _ = updates.send(Update::SubmitFailed { voice, reason: "Hermes に未接続".into() });
                }
                Ok(_) => {
                    let _ = updates.send(Update::Error("Hermes に未接続".into()));
                }
                Err(RecvTimeoutError::Disconnected) => return,
                Err(RecvTimeoutError::Timeout) => {}
            }
        }
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let started = Instant::now();
        let _ = updates.send(Update::Status(Status::Connecting));
        dlog::kv(
            "hermes_connect",
            &[
                ("host", &config.host),
                ("attempt", &retry.backoff.attempt.to_string()),
            ],
        );
        let mut connected_at = None;
        let error = match Connection::open(&config, stop) {
            Ok(mut connection) => {
                let mut peer = Peer::new(&mut connection.rpc, stop, &updates, prepare_detail);
                peer.slash_outputs = std::mem::take(&mut slash_outputs);
                let result = peer.initialize().and_then(|()| {
                    connected_at = Some(began.elapsed());
                    let _ = updates.send(Update::Status(Status::Connected(connection.version)));
                    dlog::kv(
                        "hermes_connected",
                        &[
                            ("host", &config.host),
                            ("sessions", &peer.rows.len().to_string()),
                            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                        ],
                    );
                    if let Some((id, generation)) = &selected {
                        let action = peer.action(
                            Action::Open { id: id.clone(), generation: *generation }, &mut selected,
                        );
                        peer.report(action)?;
                    }
                    peer.run(&actions, &mut selected)
                });
                slash_outputs = peer.slash_outputs;
                match result {
                    Ok(()) => break,
                    Err(error) => error,
                }
            }
            Err(error) => error,
        };
        if !stop.load(Ordering::Relaxed) {
            let delay = retry.failed(began.elapsed(), connected_at);
            dlog::kv(
                "hermes_retry",
                &[
                    ("host", &config.host),
                    ("reason", error.label()),
                    ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                    ("retry_ms", &delay.as_millis().to_string()),
                ],
            );
            let _ = updates.send(Update::Capabilities(Capabilities::default()));
            let _ = updates.send(Update::Status(Status::Failed(error.label().into())));
        }
    }
}

enum PendingSubmission {
    Prompt { session: String, original_text: String, display_text: String, replace_display: bool, voice: Option<u64> },
    SlashExec(SlashSubmission),
    CommandDispatch(SlashSubmission),
}

struct SlashSubmission {
    session: String,
    original_text: String,
    command: String,
    redirects: u8,
}

struct Peer<'a, T> {
    rpc: &'a mut Rpc,
    stop: &'a AtomicBool,
    updates: &'a Sender<Update<T>>,
    prepare_detail: fn(DetailDisplay) -> T,
    caps: Capabilities,
    rows: HashMap<String, SessionRow>,
    submissions: HashMap<u64, PendingSubmission>,
    slash_outputs: HashMap<String, Vec<SlashOutput>>,
    detail: Option<Detail>,
    selection_generation: u64,
    ready: bool,
    profile: String,
    refresh_list: bool,
    refresh_commands: bool,
    detail_dirty: bool,
    last_detail: Instant,
    activity_seq: u64,
}

impl<'a, T> Peer<'a, T> {
    fn new(
        rpc: &'a mut Rpc,
        stop: &'a AtomicBool,
        updates: &'a Sender<Update<T>>,
        prepare_detail: fn(DetailDisplay) -> T,
    ) -> Self {
        Self {
            rpc,
            stop,
            updates,
            prepare_detail,
            caps: Capabilities::default(),
            rows: HashMap::new(),
            submissions: HashMap::new(),
            slash_outputs: HashMap::new(),
            detail: None,
            selection_generation: 0,
            ready: false,
            profile: String::new(),
            refresh_list: false,
            refresh_commands: false,
            detail_dirty: false,
            last_detail: Instant::now(),
            activity_seq: 0,
        }
    }

    fn initialize(&mut self) -> Result<(), Error> {
        let until = Instant::now() + Duration::from_secs(8);
        while !self.ready {
            self.receive(until)?;
        }
        self.call("client.capabilities", json!({"server_requests":true}))?;
        let describe = self
            .call("runtime.describe", json!({}))
            .map_err(|error| match error {
                Error::Rpc(-32601) => {
                    Error::Connection("Hermes が古いため接続できません")
                }
                Error::Rpc(_) => Error::Connection("Hermes のプロファイルに接続できません"),
                connection => connection,
            })?;
        self.profile = string(&describe["profile_id"]).unwrap_or_default();
        self.caps = Capabilities::read(&describe);
        if self.caps.client_kind {
            let result = self.call(
                "client.capabilities",
                json!({"client":client_identity(true)}),
            );
            if let Err(error @ Error::Connection(_)) = result {
                return Err(error);
            }
        }
        self.update(Update::Capabilities(self.caps.clone()));
        self.refresh_sessions(true)?;
        self.load_commands(None)
    }

    fn run(
        &mut self,
        actions: &Receiver<Action>,
        selected: &mut Option<(String, u64)>,
    ) -> Result<(), Error> {
        let mut next_live = Instant::now() + Duration::from_secs(2);
        let mut next_stored = Instant::now() + Duration::from_secs(25);
        let mut next_ping = Instant::now() + Duration::from_secs(15);
        loop {
            if self.stop.load(Ordering::Relaxed) {
                return Ok(());
            }
            while let Ok(action) = actions.try_recv() {
                let result = self.action(action, selected);
                self.report(result)?;
            }
            if std::mem::take(&mut self.refresh_commands) {
                self.load_commands(selected.as_ref())?;
            }
            let now = Instant::now();
            if std::mem::take(&mut self.refresh_list) || now >= next_live {
                let stored = now >= next_stored;
                self.refresh_sessions(stored)?;
                next_live = Instant::now() + Duration::from_secs(2);
                if stored {
                    next_stored = Instant::now() + Duration::from_secs(25);
                }
                if let Some((id, _)) = selected.as_ref().filter(|(id, _)| {
                    self.detail.as_ref().is_some_and(|detail| !detail.attached)
                        && self
                            .rows
                            .get(id)
                            .is_some_and(|row| row.running || row.waiting)
                }) {
                    let result = self.attach(id);
                    self.report(result)?;
                }
                if self.caps.transcript
                    && self
                        .detail
                        .as_ref()
                        .is_some_and(|detail| detail.refresh_history)
                {
                    let result = self.history(false);
                    self.report(result)?;
                }
            }
            if now >= next_ping {
                self.call("gateway.ping", json!({}))?;
                next_ping = Instant::now() + Duration::from_secs(15);
            }
            if let Some(frame) = self.rpc.read()? {
                self.frame(frame)?;
            }
            if self.detail_dirty && self.last_detail.elapsed() >= Duration::from_millis(100) {
                self.publish_detail();
            }
        }
    }

    fn report(&self, result: Result<(), Error>) -> Result<(), Error> {
        match result {
            Err(error @ Error::Rpc(_)) => {
                self.update(Update::Error(error.label().into()));
                Ok(())
            }
            result => result,
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, Error> {
        let id = self.rpc.send(method, params)?;
        let until = Instant::now() + Duration::from_secs(12);
        loop {
            if let Some(Frame::Reply { id: reply, result, message }) = self.receive(until)? {
                if reply == id {
                    if matches!(&result, Err(-32601)) {
                        self.caps.disable(method);
                        self.update(Update::Capabilities(self.caps.clone()));
                    }
                    if let Err(code) = &result {
                        dlog::kv(
                            "hermes_rpc_refused",
                            &[("method", method), ("code", &code.to_string())],
                        );
                    }
                    return result.map_err(Error::Rpc);
                }
                self.frame(Frame::Reply { id: reply, result, message })?;
            }
        }
    }

    fn receive(&mut self, until: Instant) -> Result<Option<Frame>, Error> {
        if self.stop.load(Ordering::Relaxed) || Instant::now() >= until {
            return Err(Error::Connection(
                "Hermes のゲートウェイから応答がありません",
            ));
        }
        let Some(frame) = self.rpc.read()? else {
            return Ok(None);
        };
        if matches!(frame, Frame::Reply { .. }) {
            return Ok(Some(frame));
        }
        self.frame(frame)?;
        Ok(None)
    }

    fn update(&self, update: Update<T>) {
        let _ = self.updates.send(update);
    }

    fn publish_detail(&mut self) {
        self.detail_dirty = false;
        self.last_detail = Instant::now();
        if let Some(detail) = &mut self.detail {
            if let Some(outputs) = self.slash_outputs.get(&detail.id) {
                detail.sync_slash_outputs(outputs);
            }
            let detail = detail.display(self.selection_generation);
            self.update(Update::Detail(Box::new((self.prepare_detail)(detail))));
        }
    }

    fn publish_rows(&self) {
        let mut rows: Vec<_> = self.rows.values().cloned().collect();
        rows.sort_by(|a, b| b.activity.cmp(&a.activity).then_with(|| a.id.cmp(&b.id)));
        self.update(Update::Sessions(rows));
    }

    fn refresh_sessions(&mut self, stored: bool) -> Result<(), Error> {
        if stored {
            let mut cursor = None;
            let mut rows = HashMap::new();
            loop {
                let mut params = json!({"scope":"stored","limit":200});
                if self.caps.picker {
                    params["picker"] = json!(true);
                }
                if let Some(cursor) = &cursor {
                    params["cursor"] = json!(cursor);
                }
                let page = self.call("session.list", params)?;
                rows.extend(
                    values(&page["sessions"])
                        .filter_map(SessionRow::read)
                        .map(|row| (row.id.clone(), row)),
                );
                let next = string(&page["next_cursor"]);
                if !self.caps.list_cursor || next.is_none() || next == cursor {
                    break;
                }
                cursor = next;
            }
            self.rows = rows;
        }
        let mut params = json!({"scope":"live","limit":200});
        if self.caps.picker {
            params["picker"] = json!(true);
        }
        let live = self.call("session.list", params)?;
        for row in self.rows.values_mut() {
            row.running = false;
            row.waiting = false;
        }
        for wire in values(&live["sessions"]) {
            if let Some(mut row) = SessionRow::read(wire) {
                if !view::has_liveness(wire) {
                    match self.call("session.info", json!({"session_id":row.id})) {
                        Ok(info) => row.apply_liveness(&info),
                        Err(Error::Rpc(_)) => {}
                        Err(error) => return Err(error),
                    }
                }
                self.rows.insert(row.id.clone(), row);
            }
        }
        // Desktop's active feed includes the owner's actual waiting state. The picker
        // limits the live feed to 200 rows, while active_list also covers older turns.
        let overflow = values(&live["sessions"]).count() == 200;
        if self.caps.active_list && (overflow || self.rows.values().any(|row| row.running)) {
            match self.call("session.active_list", json!({})) {
                Ok(active) => {
                    for wire in values(&active["sessions"]) {
                        let Some(row) = SessionRow::read(wire) else {
                            continue;
                        };
                        if let Some(current) = self.rows.get_mut(&row.id) {
                            current.running |= row.running;
                            current.waiting |= row.waiting;
                        } else if overflow && row.running {
                            self.rows.insert(row.id.clone(), row);
                        }
                    }
                }
                Err(Error::Rpc(_)) => {}
                Err(error) => return Err(error),
            }
        }
        if let Some(detail) = &self.detail {
            if let Some(row) = self.rows.get_mut(&detail.id) {
                row.waiting |= !detail.prompts.is_empty();
            }
        }
        self.publish_rows();
        Ok(())
    }

    fn load_commands(&mut self, selection: Option<&(String, u64)>) -> Result<(), Error> {
        if !self.caps.commands_catalog {
            return Ok(());
        }
        let started = Instant::now();
        let session = selection.map(|(id, _)| id.as_str());
        let params = session.map_or_else(|| json!({}), |id| json!({"session_id":id}));
        let commands = match self.call("commands.catalog", params) {
            Ok(catalog) => {
                let mut seen = HashSet::new();
                let commands: Vec<_> = values(&catalog["pairs"]).filter_map(|pair| {
                    let key = pair[0].as_str()?;
                    let name = key.strip_prefix('/')?;
                    if name.is_empty() || matches!(catalog["commands"][key]["desktop"].as_str(),
                        Some("terminal" | "composer-voice" | "settings" | "messaging"))
                        || !seen.insert(name.to_lowercase())
                    {
                        return None;
                    }
                    Some(SlashCommand {
                        name: name.into(),
                        description: pair[1].as_str().unwrap_or_default().into(),
                    })
                }).collect();
                dlog::kv("hermes_commands_loaded", &[
                    ("session", session.unwrap_or_default()),
                    ("count", &commands.len().to_string()),
                    ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                ]);
                commands
            }
            Err(Error::Rpc(_)) => Vec::new(), // The refusal is logged by call().
            Err(error) => return Err(error),
        };
        self.update(Update::Commands { selection: selection.cloned(), commands });
        Ok(())
    }

    fn action(&mut self, action: Action, selected: &mut Option<(String, u64)>) -> Result<(), Error> {
        match action {
            Action::Open { id, generation } => {
                *selected = Some((id.clone(), generation));
                if self.detail.as_ref().is_none_or(|detail| detail.id != id) {
                    self.detach()?;
                    self.detail = Some(Detail::new(id.clone()));
                }
                self.selection_generation = generation;
                if self.caps.transcript {
                    self.history(false)?;
                } else {
                    self.publish_detail();
                }
                if self.caps.submit || self.caps.interrupt || self.caps.replay {
                    self.attach(&id)?;
                }
                self.load_commands(selected.as_ref())?;
            }
            Action::Close => {
                *selected = None;
                self.detach()?;
            }
            Action::Older(id) => {
                if self.is_open(&id) && self.caps.transcript {
                    self.history(true)?;
                }
            }
            Action::Refresh => {
                self.refresh_sessions(true)?;
                if self.detail.is_some() && self.caps.transcript {
                    self.history(false)?;
                }
                self.load_commands(selected.as_ref())?;
            }
            Action::Create { generation } if self.caps.create => {
                let mut params =
                    json!({"source":"gui","client":client_identity(self.caps.client_kind)});
                if self.caps.create_request_id {
                    params["request_id"] = json!(uuid::Uuid::new_v4().to_string());
                }
                let reply = self.call("session.create", params)?;
                let id = string(&reply["session_id"]).ok_or(Error::Rpc(-32603))?;
                self.detach()?;
                *selected = Some((id.clone(), generation));
                let mut detail = Detail::new(id.clone());
                detail.snapshot(&reply);
                self.detail = Some(detail);
                self.selection_generation = generation;
                self.update(Update::Created { id: id.clone(), generation });
                self.publish_detail();
                if self.caps.transcript {
                    self.history(false)?;
                }
                self.refresh_list = true;
                self.load_commands(selected.as_ref())?;
            }
            Action::Submit { session, text, voice } => {
                let result = (|| {
                    if !self.caps.submit || !self.is_open(&session) {
                        return Err(Error::Rpc(-32601));
                    }
                    self.attach(&session)?;
                    if let Some(command) = text.trim().strip_prefix('/').filter(|command| {
                        let (name, _) = slash_parts(command);
                        voice.is_none() && self.caps.slash_exec && !name.is_empty() && !name.contains('/')
                    }) {
                        let command = command.to_owned();
                        self.send_slash(SlashSubmission { session, original_text: text, command, redirects: 0 })
                    } else {
                        self.send_prompt(session, text.clone(), text.clone(), text, voice)
                    }
                })();
                match result {
                    Ok(()) => {}
                    Err(error @ Error::Rpc(_)) => self.update(Update::SubmitFailed { voice, reason: error.label().into() }),
                    Err(error) => return Err(error),
                }
            }
            Action::Interrupt(id) if self.caps.interrupt && self.is_open(&id) => {
                self.attach(&id)?;
                let generation = self
                    .detail
                    .as_ref()
                    .and_then(|detail| detail.generation)
                    .ok_or(Error::Rpc(-32602))?;
                self.call(
                    "session.interrupt",
                    json!({"session_id":id,"execution_generation":generation}),
                )?;
            }
            Action::Respond {
                session,
                id,
                answers,
            } if self.is_open(&session) => {
                let prompt = self
                    .detail
                    .as_ref()
                    .and_then(|detail| detail.prompts.iter().find(|prompt| prompt.id == id))
                    .cloned()
                    .ok_or(Error::Rpc(-32602))?;
                let answer = answers.first().ok_or(Error::Rpc(-32602))?;
                if !prompt.clarify && !prompt.choices.iter().any(|choice| choice == answer) {
                    return Err(Error::Rpc(-32602));
                }
                if let Some(request_id) = &prompt.wire_id {
                    let result = if prompt.clarify {
                        if answers.len() != prompt.questions.len() {
                            return Err(Error::Rpc(-32602));
                        }
                        let answers: serde_json::Map<_, _> = prompt
                            .questions
                            .iter()
                            .zip(answers)
                            .map(|(question, answer)| {
                                (
                                    question.id.clone(),
                                    if answer.is_empty() {
                                        Value::Null
                                    } else {
                                        Value::String(answer)
                                    },
                                )
                            })
                            .collect();
                        json!({"answers":answers,"outcome":"submitted"})
                    } else {
                        json!({"choice":answer})
                    };
                    self.rpc.response(request_id, Some(result))?;
                } else if let Some(generation) = prompt.generation {
                    let (method, field) = if prompt.clarify {
                        ("clarify.respond", "answer")
                    } else {
                        ("approval.respond", "choice")
                    };
                    self.call(
                        method,
                        json!({"session_id":session,"execution_generation":generation,
                        "prompt_id":id,(field):answer}),
                    )?;
                } else {
                    return Err(Error::Rpc(-32602));
                }
                if let Some(detail) = &mut self.detail {
                    detail.prompts.retain(|prompt| prompt.id != id);
                }
                self.publish_detail();
                self.refresh_list = true;
            }
            _ => return Err(Error::Rpc(-32601)),
        }
        Ok(())
    }

    fn detach(&mut self) -> Result<(), Error> {
        if let Some(previous) = self.detail.take() {
            if let Some(subscription) = previous.subscription {
                let result = self.call(
                    "session.detach",
                    json!({
                        "session_id":previous.id,"subscription_id":subscription,
                    }),
                );
                if let Err(error @ Error::Connection(_)) = result {
                    return Err(error);
                }
            }
        }
        Ok(())
    }

    fn is_open(&self, id: &str) -> bool {
        self.detail.as_ref().is_some_and(|detail| detail.id == id)
    }

    fn attach(&mut self, id: &str) -> Result<(), Error> {
        if self.detail.as_ref().is_some_and(|detail| detail.attached) {
            return Ok(());
        }
        let reply = self.call(
            "session.resume",
            json!({"session_id":id,"omit_messages":true,"source":"desktop"}),
        )?;
        if self.caps.replay && reply["running"] == true {
            if let Some(epoch) = reply["replay_epoch"].as_str() {
                let result = self.call(
                    "session.events.since",
                    json!({
                        "session_id":id,"replay_epoch":epoch,"last_sequence":0,
                    }),
                );
                match result {
                    Ok(replay) => {
                        if let Some(detail) = &mut self.detail {
                            detail.recover(&reply, &replay);
                        }
                    }
                    Err(Error::Rpc(_)) => {}
                    Err(error) => return Err(error),
                }
            }
        }
        if let Some(detail) = &mut self.detail {
            detail.snapshot(&reply);
        }
        self.publish_detail();
        Ok(())
    }

    fn history(&mut self, older: bool) -> Result<(), Error> {
        let Some(detail) = &mut self.detail else {
            return Ok(());
        };
        detail.refresh_history = false;
        let mut params = json!({"session_id":detail.id,"order":"latest","limit":100});
        if older {
            let Some(cursor) = &detail.older else {
                return Ok(());
            };
            params["cursor"] = json!(cursor);
        }
        let reply = self.call("session.transcript", params)?;
        if let Some(detail) = &mut self.detail {
            detail.history(&reply, older);
        }
        self.publish_detail();
        Ok(())
    }

    fn activity(&mut self, id: &str, kind: crate::notify::Kind, request_id: Option<String>) {
        self.activity_seq += 1;
        self.update(Update::Activity {
            id: id.to_owned(),
            activity: crate::notify::Activity { at: view::now_ms(), seq: self.activity_seq, kind },
            request_id,
        });
    }

    fn send_prompt(&mut self, session: String, original_text: String, display_text: String, text: String, voice: Option<u64>) -> Result<(), Error> {
        let replace_display = display_text != text;
        let id = self.rpc.send("prompt.submit", json!({
            "session_id":session, "submission_id":uuid::Uuid::new_v4().to_string(), "text":text,
        }))?;
        self.submissions.insert(id, PendingSubmission::Prompt { session, original_text, display_text, replace_display, voice });
        Ok(())
    }

    fn send_slash(&mut self, slash: SlashSubmission) -> Result<(), Error> {
        let id = self.rpc.send("slash.exec", json!({"session_id":slash.session,"command":slash.command}))?;
        self.submissions.insert(id, PendingSubmission::SlashExec(slash));
        Ok(())
    }

    fn handle_slash_result(&mut self, mut slash: SlashSubmission, result: Value) -> Result<(), Error> {
        let notice = string(&result["notice"]).map(|text| view::strip_ansi(&text));
        let message = string(&result["message"]);
        let kind = result["type"].as_str().unwrap_or_default();
        if result["confirm_required"] != true && kind == "alias" && slash.redirects < 2 {
            if let Some(target) = result["target"].as_str().map(|text| text.trim_start_matches('/')).filter(|text| !text.is_empty()) {
                let (_, arg) = slash_parts(&slash.command);
                slash.command = if arg.is_empty() { target.to_owned() } else { format!("{target} {arg}") };
                slash.redirects += 1;
                return self.send_slash(slash);
            }
        }

        let SlashSubmission { session, original_text, .. } = slash;
        if result["confirm_required"] != true {
            match kind {
                "skill" | "send" | "prefill" => {
                    if let Some(notice) = notice.filter(|text| !text.trim().is_empty()) {
                        self.record_slash_output(&session, None, notice);
                    }
                    if let Some(message) = message.filter(|text| !text.trim().is_empty()) {
                        if kind == "prefill" {
                            self.update(Update::Prefill { session, original: original_text, text: message });
                            return Ok(());
                        }
                        let display = string(&result["display"]).unwrap_or_else(|| original_text.clone());
                        return self.send_prompt(session, original_text, display, message, None);
                    }
                    self.update(Update::SubmitFailed {
                        voice: None,
                        reason: "Hermes のコマンドから入力文を受け取れませんでした".into(),
                    });
                    return Ok(());
                }
                _ => {}
            }
        }

        let body = string(&result["output"]).or_else(|| string(&result["confirm_message"])).or(notice);
        let output = string(&result["warning"]).into_iter().chain(body)
            .map(|text| view::strip_ansi(&text))
            .filter(|text| !text.trim().is_empty()).collect::<Vec<_>>().join("\n");
        let output = if output.is_empty() { "(出力なし)".into() } else { output };
        self.record_slash_output(&session, Some(original_text.clone()), output);
        self.refresh_list = true;
        self.update(Update::Accepted { session, text: original_text, voice: None });
        Ok(())
    }

    fn record_slash_output(&mut self, session: &str, user: Option<String>, output: String) {
        self.slash_outputs.entry(session.to_owned()).or_default().push(SlashOutput { user, text: output });
        if self.is_open(session) {
            self.publish_detail();
        }
    }

    fn submission_error(&self, method: &str, code: i64, message: Option<String>) {
        dlog::kv("hermes_rpc_refused", &[("method", method), ("code", &code.to_string())]);
        self.update(Update::SubmitFailed {
            voice: None,
            reason: message.unwrap_or_else(|| Error::Rpc(code).label().into()),
        });
    }

    fn frame(&mut self, frame: Frame) -> Result<(), Error> {
        match frame {
            Frame::Event(event) => {
                let kind = event["type"].as_str().unwrap_or_default();
                if kind == "gateway.ready" {
                    self.ready = true;
                }
                if kind == "sessions.changed" {
                    self.refresh_list = true;
                }
                if event["profile"].as_str().is_some_and(|profile| {
                    !self.profile.is_empty()
                        && profile != self.profile
                        && profile != self.rpc.profile_name()
                }) {
                    return Ok(());
                }
                if kind == "skills.changed" {
                    self.refresh_commands = true;
                }
                let payload = &event["payload"];
                let id = event["session_id"]
                    .as_str()
                    .or_else(|| payload["session_id"].as_str());
                if let Some(id) = id {
                    use crate::notify::Kind;
                    let activity = match kind {
                        "message.delta" | "message.interim"
                            if payload["already_streamed"] != true
                                && payload["text"].as_str().is_some_and(|text| !text.is_empty()) => Some(Kind::Other),
                        "message.complete" => match payload["status"].as_str() {
                            Some("interrupted" | "cancelled") => None,
                            Some("failed" | "error") => Some(Kind::Failed),
                            _ => Some(Kind::Completed),
                        },
                        "approval.request" => Some(Kind::Approval),
                        "clarify.request" => Some(Kind::Question),
                        _ => None,
                    };
                    if let Some(kind) = activity {
                        let request_id = matches!(kind, Kind::Approval | Kind::Question)
                            .then(|| view::Prompt::request_id(payload, None)).flatten();
                        self.activity(id, kind, request_id);
                    } else if kind == "message.start" {
                        self.activity_seq += 1;
                        self.update(Update::TurnStarted {
                            id: id.to_owned(), at: view::now_ms(), seq: self.activity_seq,
                        });
                    }
                    if let Some(row) = self.rows.get_mut(id) {
                        if row.event(kind, payload) {
                            self.publish_rows();
                        }
                    }
                }
                if let Some(detail) = &mut self.detail {
                    if (id == Some(detail.id.as_str())
                        || (id.is_none() && kind == "request.cancel"))
                        && detail.event_frame(&event)
                    {
                        self.detail_dirty = true;
                    }
                }
            }
            Frame::Request { id, method, params } => {
                if let Some(detail) = &mut self.detail {
                    let request_id = view::Prompt::request_id(&params, Some(&id));
                    if params["session_id"] == detail.id
                        && detail.add_request(id.clone(), &method, &params)
                    {
                        self.detail_dirty = true;
                        self.refresh_list = true;
                        let session = detail.id.clone();
                        self.activity(&session, if method.starts_with("clarify") {
                            crate::notify::Kind::Question
                        } else {
                            crate::notify::Kind::Approval
                        }, request_id);
                        return Ok(());
                    }
                }
                self.rpc.response(&id, None)?;
            }
            Frame::Reply { id, result, message } => {
                let Some(submission) = self.submissions.remove(&id) else { return Ok(()) };
                match (submission, result) {
                    (PendingSubmission::Prompt { session, original_text, display_text, replace_display, voice }, Ok(receipt)) => {
                        if let Some(detail) = self.detail.as_mut().filter(|detail| detail.id == session) {
                            detail.admitted(&receipt, &display_text, replace_display);
                            self.publish_detail();
                        }
                        self.refresh_list = true;
                        self.update(Update::Accepted { session, text: original_text, voice });
                    }
                    (PendingSubmission::Prompt { voice, .. }, Err(code)) => {
                        if code == -32601 {
                            self.caps.disable("prompt.submit");
                            self.update(Update::Capabilities(self.caps.clone()));
                        }
                        dlog::kv("hermes_rpc_refused", &[("method", "prompt.submit"), ("code", &code.to_string())]);
                        self.update(Update::SubmitFailed {
                            voice,
                            reason: message.unwrap_or_else(|| Error::Rpc(code).label().into()),
                        });
                    }
                    (PendingSubmission::SlashExec(slash), Err(-32601)) => {
                        dlog::kv("hermes_slash_fallback", &[("session", &slash.session), ("code", "-32601")]);
                        self.caps.disable("slash.exec");
                        self.update(Update::Capabilities(self.caps.clone()));
                        let text = slash.original_text;
                        self.send_prompt(slash.session, text.clone(), text.clone(), text, None)?;
                    }
                    (PendingSubmission::SlashExec(slash), Err(4018)) => {
                        let (name, arg) = slash_parts(&slash.command);
                        let id = self.rpc.send("command.dispatch", json!({
                            "session_id":slash.session, "name":name.to_lowercase(), "arg":arg,
                        }))?;
                        self.submissions.insert(id, PendingSubmission::CommandDispatch(slash));
                    }
                    (PendingSubmission::SlashExec(slash) | PendingSubmission::CommandDispatch(slash), Ok(result)) => {
                        self.handle_slash_result(slash, result)?;
                    }
                    (PendingSubmission::SlashExec(_), Err(code)) => {
                        self.submission_error("slash.exec", code, message);
                    }
                    (PendingSubmission::CommandDispatch(_), Err(code)) => {
                        self.submission_error("command.dispatch", code, message);
                    }
                }
            }
        }
        Ok(())
    }
}

fn slash_parts(command: &str) -> (&str, &str) {
    command.split_once(char::is_whitespace).map_or((command, ""), |(name, arg)| (name, arg.trim()))
}

fn client_identity(kind: bool) -> Value {
    let mut client = json!({"name":"hisyocode","version":env!("CARGO_PKG_VERSION")});
    if kind {
        client["kind"] = json!("desktop");
    }
    client
}

fn string(value: &Value) -> Option<String> {
    value
        .as_str()
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn values(value: &Value) -> impl Iterator<Item = &Value> {
    value.as_array().into_iter().flatten()
}

#[cfg(test)]
mod tests;
