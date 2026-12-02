//! `ChildProc` の上の改行区切り JSON-RPC。
//!
//! ロック順は `pending` だけを登録と削除のあいだ持ち、応答待ちと `write_line` のあいだは持たない。
//! `write_line` 側のロック順は `proc` のモジュールコメント。
//! ディスパッチャは応答を要求ごとのチャネルか、通知と同じ受信チャネルに渡す。

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;
use std::{io, thread};

use serde::Serialize;
use serde_json::Value;

use super::location::LaunchSpec;
use super::proc::{ChildProc, ProcLine};
use super::AgentError;

/// 送るときの形。受信はどちらの形も受ける。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WireStyle {
    /// `"jsonrpc":"2.0"` を付ける。
    JsonRpc2,
    /// `jsonrpc` フィールドを付けない。Codex app-server が話す形。
    Lite,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RpcError {
    Remote { code: i64, message: String, data: Option<Value> },
    Timeout,
    Closed,
    Protocol { message: String },
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Remote { code, message, .. } => write!(f, "remote {code}: {message}"),
            Self::Timeout => write!(f, "timeout"),
            Self::Closed => write!(f, "closed"),
            Self::Protocol { message } => write!(f, "protocol: {message}"),
        }
    }
}

impl std::error::Error for RpcError {}

/// 応答以外の受信。`Closed` は 1 回だけ。
#[derive(Debug, Clone, PartialEq)]
pub enum Incoming {
    Notification { method: String, params: Option<Value> },
    Request { id: Value, method: String, params: Option<Value> },
    Response { id: u64, result: Result<Value, RpcError> },
    Closed { code: Option<i32>, stderr_tail: String },
}

type Reply = Result<Value, RpcError>;

enum ReplyTo {
    Waiter(Sender<Reply>),
    Incoming,
}

struct Pending {
    map: HashMap<u64, ReplyTo>,
    cancelled: HashSet<u64>,
    closed: bool,
}

struct RpcShared {
    style: WireStyle,
    next_id: AtomicU64,
    pending: Mutex<Pending>,
    malformed: AtomicU64,
    unknown: AtomicU64,
    incoming_tx: Sender<Incoming>,
    incoming_rx: Mutex<Option<Receiver<Incoming>>>,
    shutdown: AtomicBool,
}

pub struct RpcClient {
    proc: Arc<ChildProc>,
    shared: Arc<RpcShared>,
    dispatcher: Mutex<Option<JoinHandle<()>>>,
}

impl RpcClient {
    pub(super) fn process_ids(&self) -> (u32, Option<u32>) {
        self.proc.process_ids()
    }

    pub fn spawn(spec: &LaunchSpec, style: WireStyle) -> Result<Self, AgentError> {
        Self::from_proc(ChildProc::spawn(spec)?, style)
    }

    pub(super) fn spawn_for(
        spec: &LaunchSpec, style: WireStyle, provider: &str, params: &super::StartParams,
    ) -> Result<Self, AgentError> {
        Self::from_proc(ChildProc::spawn_for(spec, provider, params)?, style)
    }

    pub(super) fn bind_session(&self, id: &str) -> Result<(), AgentError> {
        self.proc.bind_session(id)
    }

    fn from_proc(proc: ChildProc, style: WireStyle) -> Result<Self, AgentError> {
        let proc = Arc::new(proc);
        let lines = proc
            .take_lines()
            .ok_or_else(|| AgentError::Io { message: "標準出力を受信できません".into() })?;
        let (incoming_tx, incoming_rx) = mpsc::channel();
        let shared = Arc::new(RpcShared {
            style,
            next_id: AtomicU64::new(1),
            pending: Mutex::new(Pending { map: HashMap::new(), cancelled: HashSet::new(), closed: false }),
            malformed: AtomicU64::new(0),
            unknown: AtomicU64::new(0),
            incoming_tx,
            incoming_rx: Mutex::new(Some(incoming_rx)),
            shutdown: AtomicBool::new(false),
        });
        let shared_thread = Arc::clone(&shared);
        let proc_thread = Arc::clone(&proc);
        let dispatcher = thread::Builder::new()
            .name("agent-rpc".into())
            .spawn(move || dispatch_loop(lines, shared_thread, proc_thread))
            .map_err(io_agent)?;
        Ok(Self { proc, shared, dispatcher: Mutex::new(Some(dispatcher)) })
    }

    /// 応答以外の受信側を 1 回だけ渡す。待つあいだロックは持たない。
    pub fn take_incoming(&self) -> Option<Receiver<Incoming>> {
        lock(&self.shared.incoming_rx).take()
    }

    pub(super) fn provider_pid(&self) -> Option<u32> {
        self.proc.provider_pid()
    }

    pub fn malformed_count(&self) -> u64 {
        self.shared.malformed.load(Ordering::Relaxed)
    }

    pub fn unknown_id_count(&self) -> u64 {
        self.shared.unknown.load(Ordering::Relaxed)
    }

    pub fn request(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, RpcError> {
        let (tx, rx) = mpsc::channel();
        let id = self.send_request(method, params, ReplyTo::Waiter(tx))?;
        match rx.recv_timeout(timeout) {
            Ok(result) => result,
            Err(RecvTimeoutError::Timeout) => {
                let mut pending = lock(&self.shared.pending);
                if pending.map.remove(&id).is_some() {
                    pending.cancelled.insert(id);
                }
                Err(RpcError::Timeout)
            }
            Err(RecvTimeoutError::Disconnected) => Err(RpcError::Closed),
        }
    }

    pub fn request_until_closed(&self, method: &str, params: Value) -> Reply {
        let (tx, rx) = mpsc::channel();
        self.send_request(method, params, ReplyTo::Waiter(tx))?;
        rx.recv().unwrap_or(Err(RpcError::Closed))
    }

    /// Deliver the reply in wire order with notifications and requests.
    pub fn request_stream(&self, method: &str, params: Value) -> Result<u64, RpcError> {
        self.send_request(method, params, ReplyTo::Incoming)
    }

    fn send_request(&self, method: &str, params: Value, reply: ReplyTo) -> Result<u64, RpcError> {
        if method.contains('\n') {
            return Err(RpcError::Protocol { message: "method contains newline".into() });
        }
        let id = self.shared.next_id.fetch_add(1, Ordering::Relaxed);
        let line = encode(&OutReq {
            jsonrpc: jsonrpc_field(self.shared.style),
            id,
            method,
            params: &params,
        })?;
        {
            let mut pending = lock(&self.shared.pending);
            if pending.closed {
                return Err(RpcError::Closed);
            }
            pending.map.insert(id, reply);
        }
        if let Err(err) = self.send_raw(&line) {
            let mut pending = lock(&self.shared.pending);
            pending.map.remove(&id);
            return Err(err);
        }
        Ok(id)
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), RpcError> {
        if method.contains('\n') {
            return Err(RpcError::Protocol { message: "method contains newline".into() });
        }
        let line = encode(&OutNote {
            jsonrpc: jsonrpc_field(self.shared.style),
            method,
            params: &params,
        })?;
        self.send_raw(&line)
    }

    pub fn respond(&self, id: &Value, result: Value) -> Result<(), RpcError> {
        let line = encode(&OutOk { jsonrpc: jsonrpc_field(self.shared.style), id, result: &result })?;
        self.send_raw(&line)
    }

    pub fn respond_error(&self, id: &Value, code: i64, message: &str) -> Result<(), RpcError> {
        let line = encode(&OutErr {
            jsonrpc: jsonrpc_field(self.shared.style),
            id,
            error: ErrBody { code, message },
        })?;
        self.send_raw(&line)
    }

    fn send_raw(&self, line: &str) -> Result<(), RpcError> {
        if line.contains('\n') {
            return Err(RpcError::Protocol { message: "encoded message contains newline".into() });
        }
        self.proc.write_line(line).map_err(map_write)
    }

    pub(crate) fn failed_start(&self, error: AgentError) -> AgentError {
        let _ = self.stop(Duration::ZERO);
        let stderr = self.proc.stderr_tail();
        if stderr.trim().is_empty() {
            error
        } else {
            AgentError::Io { message: format!("{error}\n{}", stderr.trim()) }
        }
    }

    /// stdin を閉じ、`grace` まで待ち、残っていれば殺す。繰り返しても同じ結果になる。
    pub fn stop(&self, grace: Duration) -> Result<(), AgentError> {
        self.proc.stop(grace)
    }

    /// Close all pending RPCs even when the peer never closes its stdout.
    pub(super) fn abort(&self) -> Result<(), AgentError> {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        let result = self.stop(Duration::ZERO);
        if let Some(handle) = lock(&self.dispatcher).take() {
            let _ = handle.join();
        }
        result
    }
}

impl Drop for RpcClient {
    fn drop(&mut self) {
        self.shared.shutdown.store(true, Ordering::SeqCst);
        let _ = self.proc.stop(Duration::ZERO);
        if let Some(handle) = lock(&self.dispatcher).take() {
            let _ = handle.join();
        }
    }
}

#[derive(Serialize)]
struct OutReq<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    jsonrpc: Option<&'static str>,
    id: u64,
    method: &'a str,
    params: &'a Value,
}

#[derive(Serialize)]
struct OutNote<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    jsonrpc: Option<&'static str>,
    method: &'a str,
    params: &'a Value,
}

#[derive(Serialize)]
struct OutOk<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    jsonrpc: Option<&'static str>,
    id: &'a Value,
    result: &'a Value,
}

#[derive(Serialize)]
struct OutErr<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    jsonrpc: Option<&'static str>,
    id: &'a Value,
    error: ErrBody<'a>,
}

#[derive(Serialize)]
struct ErrBody<'a> {
    code: i64,
    message: &'a str,
}

fn jsonrpc_field(style: WireStyle) -> Option<&'static str> {
    match style {
        WireStyle::JsonRpc2 => Some("2.0"),
        WireStyle::Lite => None,
    }
}

fn encode<T: Serialize>(value: &T) -> Result<String, RpcError> {
    serde_json::to_string(value).map_err(|err| RpcError::Protocol { message: err.to_string() })
}

#[derive(Debug)]
enum Parsed {
    Response { id: u64, body: Result<Value, RpcError> },
    OtherResponse,
    Notification { method: String, params: Option<Value> },
    Request { id: Value, method: String, params: Option<Value> },
}

fn parse_line(line: &str) -> Option<Parsed> {
    let value: Value = serde_json::from_str(line).ok()?;
    let obj = value.as_object()?;
    if let Some(method) = obj.get("method") {
        let method = method.as_str()?.to_string();
        let params = obj.get("params").cloned();
        return match obj.get("id") {
            None => Some(Parsed::Notification { method, params }),
            Some(Value::Null) => None,
            Some(id) => Some(Parsed::Request { id: id.clone(), method, params }),
        };
    }
    let has_result = obj.contains_key("result");
    let has_error = obj.contains_key("error");
    if has_result == has_error {
        return None;
    }
    let id_value = obj.get("id")?;
    if has_error {
        let err = parse_remote(obj.get("error")?)?;
        return match id_value.as_u64() {
            Some(id) => Some(Parsed::Response { id, body: Err(err) }),
            None => Some(Parsed::OtherResponse),
        };
    }
    let result = obj.get("result")?.clone();
    match id_value.as_u64() {
        Some(id) => Some(Parsed::Response { id, body: Ok(result) }),
        None => Some(Parsed::OtherResponse),
    }
}

fn parse_remote(value: &Value) -> Option<RpcError> {
    let obj = value.as_object()?;
    let code = obj.get("code")?.as_i64()?;
    let message = obj.get("message")?.as_str()?.to_string();
    let data = obj.get("data").cloned();
    Some(RpcError::Remote { code, message, data })
}

fn dispatch_loop(lines: Receiver<ProcLine>, shared: Arc<RpcShared>, proc: Arc<ChildProc>) {
    loop {
        if shared.shutdown.load(Ordering::SeqCst) {
            let code = proc.reaped_code().unwrap_or(None);
            finish_closed(&shared, &proc, code);
            break;
        }
        match lines.recv_timeout(Duration::from_millis(250)) {
            Ok(ProcLine::Line(line)) => handle_line(&shared, &line),
            Ok(ProcLine::Oversize { .. }) => {
                shared.malformed.fetch_add(1, Ordering::Relaxed);
            }
            Ok(ProcLine::Closed { code }) => {
                finish_closed(&shared, &proc, code);
                break;
            }
            Err(RecvTimeoutError::Timeout) => {
                if let Some(code) = proc.reaped_code() {
                    finish_closed(&shared, &proc, code);
                    break;
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                let code = proc.reaped_code().unwrap_or(None);
                finish_closed(&shared, &proc, code);
                break;
            }
        }
    }
}

fn handle_line(shared: &RpcShared, line: &str) {
    match parse_line(line) {
        None => {
            shared.malformed.fetch_add(1, Ordering::Relaxed);
        }
        Some(Parsed::OtherResponse) => {
            shared.unknown.fetch_add(1, Ordering::Relaxed);
        }
        Some(Parsed::Response { id, body }) => complete(shared, id, body),
        Some(Parsed::Notification { method, params }) => {
            let _ = shared.incoming_tx.send(Incoming::Notification { method, params });
        }
        Some(Parsed::Request { id, method, params }) => {
            let _ = shared.incoming_tx.send(Incoming::Request { id, method, params });
        }
    }
}

fn complete(shared: &RpcShared, id: u64, body: Result<Value, RpcError>) {
    let tx = {
        let mut pending = lock(&shared.pending);
        if let Some(tx) = pending.map.remove(&id) {
            Some(tx)
        } else if pending.cancelled.remove(&id) {
            None
        } else {
            shared.unknown.fetch_add(1, Ordering::Relaxed);
            None
        }
    };
    match tx {
        Some(ReplyTo::Waiter(tx)) => { let _ = tx.send(body); }
        Some(ReplyTo::Incoming) => {
            let _ = shared.incoming_tx.send(Incoming::Response { id, result: body });
        }
        None => {}
    }
}

fn finish_closed(shared: &RpcShared, proc: &ChildProc, code: Option<i32>) {
    let waiters: Vec<_> = {
        let mut pending = lock(&shared.pending);
        if pending.closed {
            return;
        }
        pending.closed = true;
        pending.cancelled.clear();
        pending.map.drain().map(|(_, tx)| tx).collect()
    };
    for reply in waiters {
        if let ReplyTo::Waiter(tx) = reply {
            let _ = tx.send(Err(RpcError::Closed));
        }
    }
    let tail = proc.stderr_tail();
    let _ = shared.incoming_tx.send(Incoming::Closed { code, stderr_tail: tail });
}

fn map_write(err: AgentError) -> RpcError {
    match err {
        AgentError::Protocol { message } => RpcError::Protocol { message },
        AgentError::Io { .. } => RpcError::Closed,
        other => RpcError::Protocol { message: other.to_string() },
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

fn io_agent(err: io::Error) -> AgentError {
    AgentError::Io { message: err.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn encode_keeps_style_and_id_bytes() {
        let req = encode(&OutReq {
            jsonrpc: jsonrpc_field(WireStyle::JsonRpc2),
            id: 7,
            method: "ping",
            params: &json!({"k": 1}),
        })
        .unwrap();
        assert_eq!(req, r#"{"jsonrpc":"2.0","id":7,"method":"ping","params":{"k":1}}"#);
        assert!(!req.contains('\n'));

        let lite = encode(&OutReq {
            jsonrpc: jsonrpc_field(WireStyle::Lite),
            id: 7,
            method: "ping",
            params: &Value::Null,
        })
        .unwrap();
        assert_eq!(lite, r#"{"id":7,"method":"ping","params":null}"#);
        assert!(!lite.contains("jsonrpc"));

        let string_id = Value::String("req-1".into());
        let response = encode(&OutOk {
            jsonrpc: jsonrpc_field(WireStyle::JsonRpc2),
            id: &string_id,
            result: &json!({"ack": true}),
        })
        .unwrap();
        assert!(response.contains(r#""id":"req-1""#), "{response}");
        let number_id = json!(42);
        let response = encode(&OutOk {
            jsonrpc: jsonrpc_field(WireStyle::Lite),
            id: &number_id,
            result: &json!(true),
        })
        .unwrap();
        assert!(response.contains(r#""id":42"#), "{response}");
        assert!(!response.contains("jsonrpc"));

        let noisy = encode(&OutNote {
            jsonrpc: jsonrpc_field(WireStyle::JsonRpc2),
            method: "note",
            params: &json!({"text": "a\nb"}),
        })
        .unwrap();
        assert!(!noisy.contains('\n'), "{noisy}");
        assert!(noisy.contains(r"\n"), "{noisy}");

        let err_line = encode(&OutErr {
            jsonrpc: jsonrpc_field(WireStyle::JsonRpc2),
            id: &json!(9),
            error: ErrBody { code: -32601, message: "nope" },
        })
        .unwrap();
        assert_eq!(err_line, r#"{"jsonrpc":"2.0","id":9,"error":{"code":-32601,"message":"nope"}}"#);
    }

    #[test]
    fn parse_accepts_either_style_and_keeps_ids() {
        match parse_line(r#"{"jsonrpc":"2.0","id":7,"result":{"ok":true}}"#) {
            Some(Parsed::Response { id, body }) => {
                assert_eq!(id, 7);
                assert_eq!(body.unwrap(), json!({"ok": true}));
            }
            other => panic!("{other:?}"),
        }
        match parse_line(r#"{"id":7,"result":{"lite":true}}"#) {
            Some(Parsed::Response { id, body }) => {
                assert_eq!(id, 7);
                assert_eq!(body.unwrap(), json!({"lite": true}));
            }
            other => panic!("{other:?}"),
        }
        match parse_line(r#"{"id":3,"error":{"code":-32001,"message":"nope","data":{"r":1}}}"#) {
            Some(Parsed::Response { id, body }) => {
                assert_eq!(id, 3);
                assert_eq!(
                    body.unwrap_err(),
                    RpcError::Remote { code: -32001, message: "nope".into(), data: Some(json!({"r": 1})) }
                );
            }
            other => panic!("{other:?}"),
        }
        match parse_line(r#"{"method":"hi","params":{"n":1}}"#) {
            Some(Parsed::Notification { method, params }) => {
                assert_eq!(method, "hi");
                assert_eq!(params, Some(json!({"n": 1})));
            }
            other => panic!("{other:?}"),
        }
        match parse_line(r#"{"method":"hi"}"#) {
            Some(Parsed::Notification { params, .. }) => assert_eq!(params, None),
            other => panic!("{other:?}"),
        }
        match parse_line(r#"{"id":"req-1","method":"ask","params":{"q":1}}"#) {
            Some(Parsed::Request { id, method, .. }) => {
                assert_eq!(id, Value::String("req-1".into()));
                assert_eq!(method, "ask");
            }
            other => panic!("{other:?}"),
        }
        match parse_line(r#"{"jsonrpc":"2.0","id":42,"method":"ask"}"#) {
            Some(Parsed::Request { id, method, params }) => {
                assert_eq!(id, json!(42));
                assert_eq!(method, "ask");
                assert_eq!(params, None);
            }
            other => panic!("{other:?}"),
        }
        assert!(matches!(parse_line(r#"{"id":"abc","result":true}"#), Some(Parsed::OtherResponse)));
        assert!(parse_line("NOT JSON").is_none());
        assert!(parse_line(r#"{"id":1,"result":1,"error":{"code":1,"message":"x"}}"#).is_none());
        assert!(parse_line(r#"{"id":null,"method":"ask"}"#).is_none());
    }

    #[cfg(unix)]
    fn launch_sh(script: &str) -> LaunchSpec {
        LaunchSpec {
            program: "sh".to_string(),
            args: vec!["-c".to_string(), script.to_string()],
            cwd: None,
            env: Vec::new(),
        }
    }

    #[cfg(unix)]
    const ECHO: &str = r#"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
  printf '{"jsonrpc":"2.0","id":%s,"result":{"pong":true}}\n' "$id"
done
"#;

    #[cfg(unix)]
    #[test]
    fn request_round_trip_accepts_jsonrpc_reply_on_lite_client() {
        let client = RpcClient::spawn(&launch_sh(ECHO), WireStyle::Lite).unwrap();
        let value = client.request("echo", json!({"k": 1}), Duration::from_secs(5)).unwrap();
        assert_eq!(value, json!({"pong": true}));
    }

    #[cfg(unix)]
    #[test]
    fn lite_request_omits_jsonrpc_and_remote_error_is_returned() {
        let script = r#"
IFS= read -r line || exit 1
if printf '%s\n' "$line" | grep -q jsonrpc; then
  printf '%s\n' '{"id":1,"error":{"code":1,"message":"jsonrpc present"}}'
  exit 0
fi
id=$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
printf '{"id":%s,"error":{"code":-32001,"message":"nope","data":{"r":1}}}\n' "$id"
"#;
        let client = RpcClient::spawn(&launch_sh(script), WireStyle::Lite).unwrap();
        let err = client.request("ping", json!({"a": 1}), Duration::from_secs(5)).unwrap_err();
        assert_eq!(
            err,
            RpcError::Remote { code: -32001, message: "nope".into(), data: Some(json!({"r": 1})) }
        );
    }

    #[cfg(unix)]
    #[test]
    fn two_requests_complete_by_id_when_answered_out_of_order() {
        let script = r#"
IFS= read -r line1 || exit 1
IFS= read -r line2 || exit 1
reply() {
  id=$(printf '%s' "$1" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
  who=$(printf '%s' "$1" | sed -n 's/.*"who"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p')
  printf '{"jsonrpc":"2.0","id":%s,"result":{"who":"%s"}}\n' "$id" "$who"
}
reply "$line2"
reply "$line1"
while IFS= read -r extra; do
  :
done
"#;
        let client = Arc::new(RpcClient::spawn(&launch_sh(script), WireStyle::JsonRpc2).unwrap());
        let first = {
            let client = Arc::clone(&client);
            thread::spawn(move || client.request("ping", json!({"who": "a"}), Duration::from_secs(5)))
        };
        let second = {
            let client = Arc::clone(&client);
            thread::spawn(move || client.request("ping", json!({"who": "b"}), Duration::from_secs(5)))
        };
        assert_eq!(first.join().unwrap().unwrap(), json!({"who": "a"}));
        assert_eq!(second.join().unwrap().unwrap(), json!({"who": "b"}));
    }

    #[cfg(unix)]
    #[test]
    fn request_times_out_while_the_child_stays_up() {
        let client = RpcClient::spawn(
            &launch_sh("IFS= read -r line || exit 0\nsleep 30\n"),
            WireStyle::JsonRpc2,
        )
        .unwrap();
        let started = std::time::Instant::now();
        let err = client.request("ping", Value::Null, Duration::from_millis(200)).unwrap_err();
        assert!(matches!(err, RpcError::Timeout));
        let elapsed = started.elapsed();
        assert!(elapsed + Duration::from_millis(50) >= Duration::from_millis(200), "{elapsed:?}");
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    }

    #[cfg(unix)]
    #[test]
    fn child_exit_fails_the_request_and_emits_closed_once() {
        let client = RpcClient::spawn(
            &launch_sh("IFS= read -r line || exit 4\nexit 4\n"),
            WireStyle::JsonRpc2,
        )
        .unwrap();
        let rx = client.take_incoming().unwrap();
        let client = Arc::new(client);
        let worker = {
            let client = Arc::clone(&client);
            thread::spawn(move || client.request("ping", Value::Null, Duration::from_secs(5)))
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut closed = 0;
        loop {
            assert!(std::time::Instant::now() < deadline, "no closed");
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                Incoming::Closed { code, .. } => {
                    assert_eq!(code, Some(4));
                    closed += 1;
                    break;
                }
                Incoming::Notification { .. } | Incoming::Request { .. } | Incoming::Response { .. } => {}
            }
        }
        assert!(matches!(worker.join().unwrap().unwrap_err(), RpcError::Closed));
        match rx.recv_timeout(Duration::from_millis(500)) {
            Ok(Incoming::Closed { .. }) => panic!("second closed"),
            Ok(_) | Err(_) => {}
        }
        assert_eq!(closed, 1);
    }

    #[cfg(unix)]
    #[test]
    fn server_request_ids_are_echoed_for_string_and_number() {
        let script = r#"
printf '%s\n' '{"jsonrpc":"2.0","method":"note","params":{"v":1}}'
printf '%s\n' '{"jsonrpc":"2.0","id":"req-1","method":"ask","params":{}}'
printf '%s\n' '{"jsonrpc":"2.0","id":42,"method":"ask","params":{}}'
IFS= read -r a || exit 1
IFS= read -r b || exit 1
ok=1
printf '%s\n' "$a" | grep -E -q '"id":"req-1"' || ok=0
printf '%s\n' "$b" | grep -E -q '"id":42[,}]' || ok=0
printf '%s\n' "{\"jsonrpc\":\"2.0\",\"method\":\"checked\",\"params\":{\"ok\":$ok}}"
while IFS= read -r line; do
  :
done
"#;
        let client = RpcClient::spawn(&launch_sh(script), WireStyle::JsonRpc2).unwrap();
        let rx = client.take_incoming().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let mut saw_note = false;
        let mut saw_string = false;
        let mut saw_number = false;
        let mut checked = false;
        while std::time::Instant::now() < deadline && !checked {
            match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
                Incoming::Notification { method, params } if method == "note" => {
                    saw_note = true;
                    assert_eq!(params, Some(json!({"v": 1})));
                }
                Incoming::Request { id, method, .. } if method == "ask" => {
                    if id == Value::String("req-1".into()) {
                        saw_string = true;
                    } else if id == json!(42) {
                        saw_number = true;
                    } else {
                        panic!("id {id}");
                    }
                    client.respond(&id, json!({"ack": true})).unwrap();
                }
                Incoming::Notification { method, params } if method == "checked" => {
                    assert_eq!(params, Some(json!({"ok": 1})));
                    checked = true;
                }
                other => panic!("{other:?}"),
            }
        }
        assert!(saw_note && saw_string && saw_number && checked);
    }

    #[cfg(unix)]
    #[test]
    fn malformed_lines_and_unknown_ids_are_counted() {
        let malformed = RpcClient::spawn(
            &launch_sh(
                "printf '%s\\n' 'NOT JSON'\nprintf '%s\\n' '{\"jsonrpc\":\"2.0\",\"method\":\"hi\",\"params\":{\"n\":1}}'\nwhile IFS= read -r line; do :; done\n",
            ),
            WireStyle::JsonRpc2,
        )
        .unwrap();
        let rx = malformed.take_incoming().unwrap();
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Incoming::Notification { method, params } => {
                assert_eq!(method, "hi");
                assert_eq!(params, Some(json!({"n": 1})));
            }
            other => panic!("{other:?}"),
        }
        assert!(malformed.malformed_count() >= 1);

        let script = r#"
IFS= read -r line || exit 1
printf '%s\n' '{"jsonrpc":"2.0","id":99999,"result":{"nope":true}}'
id=$(printf '%s' "$line" | sed -n 's/.*"id"[[:space:]]*:[[:space:]]*\([0-9][0-9]*\).*/\1/p')
printf '{"jsonrpc":"2.0","id":%s,"result":{"ok":true}}\n' "$id"
while IFS= read -r line; do
  :
done
"#;
        let client = RpcClient::spawn(&launch_sh(script), WireStyle::JsonRpc2).unwrap();
        let value = client.request("ping", Value::Null, Duration::from_secs(5)).unwrap();
        assert_eq!(value, json!({"ok": true}));
        assert!(client.unknown_id_count() >= 1);
    }

    #[cfg(unix)]
    #[test]
    fn notify_has_no_id() {
        let script = r#"
IFS= read -r line || exit 1
printf '%s\n' "$line" | grep -q '"method":"note"' || exit 2
if printf '%s\n' "$line" | grep -q '"id"'; then
  exit 3
fi
printf '%s\n' '{"jsonrpc":"2.0","method":"seen","params":{}}'
while IFS= read -r line; do
  :
done
"#;
        let client = RpcClient::spawn(&launch_sh(script), WireStyle::JsonRpc2).unwrap();
        let rx = client.take_incoming().unwrap();
        client.notify("note", json!({"text": "a\nb"})).unwrap();
        match rx.recv_timeout(Duration::from_secs(5)).unwrap() {
            Incoming::Notification { method, .. } => assert_eq!(method, "seen"),
            other => panic!("{other:?}"),
        }
    }
}
