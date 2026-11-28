use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

// 状態ファイルは複数スレッド(送信スレッド・waitスレッド・UI・worker)から触るので
// ファイルごとのロックで read-modify-write を保護する。
// ネストする時は必ず OUTBOX → RESULTS の順(逆順は無いのでデッドロックしない)。
static OUTBOX_LOCK: Mutex<()> = Mutex::new(());
static RESULTS_LOCK: Mutex<()> = Mutex::new(());
// このプロセスが終了を待っている送信id。waiterが居る fired は pid が
// 死んでも墓標にしない(子の死と結果記録の間の隙間で誤落としを防ぐ)。
// 再起動後は空なので、孤児化した fired は従来通り墓標になる。
static WAITERS: Mutex<Option<std::collections::HashSet<String>>> = Mutex::new(None);

fn waiters<R>(f: impl FnOnce(&mut std::collections::HashSet<String>) -> R) -> R {
    let mut g = WAITERS.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(Default::default))
}

fn outbox_lock() -> MutexGuard<'static, ()> {
    OUTBOX_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

fn results_lock() -> MutexGuard<'static, ()> {
    RESULTS_LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

#[derive(Clone, Deserialize, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct SendReq {
    pub runtime: String,
    pub session_id: String,
    pub cwd: String,
    pub text: String,
    #[serde(default)]
    pub mode: String,
    #[serde(default)]
    pub client_id: String,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Pending {
    pub id: String,
    pub runtime: String,
    pub session_id: String,
    pub cwd: String,
    pub text: String,
    pub at: u64,
    #[serde(default)]
    pub tries: u32,
    // UI の pending turn と照合する id。空ならキュー id を使う
    #[serde(default)]
    pub client_id: String,
}

// 送信の結果。fired=子プロセス起動済み、ok=完了、err=失敗。
// UI が pending ターンに成否を付けるために使う。
// pid は追跡中の子プロセス。アプリ再起動で wait スレッドが死んでも
// pid 生存チェックで "fired のまま" を検出できる。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendResult {
    pub id: String,
    pub state: String,
    pub error: String,
    pub at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
}

fn home() -> PathBuf {
    crate::sys::home_dir()
}

fn outbox_path() -> PathBuf {
    home().join(".hisyocode/outbox.json")
}

fn journal_path() -> PathBuf {
    home().join(".hisyocode/sends.jsonl")
}

// 送信の記録。resume/fork で会話が別ファイルに裂けたとき、
// スキャン側が「送り先の続き」として繋げる手がかりになる。
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SentMark {
    pub runtime: String,
    pub session_id: String,
    pub cwd: String,
    pub text: String,
    pub at: u64,
}

pub fn marks() -> Vec<SentMark> {
    let raw = fs::read_to_string(journal_path()).unwrap_or_default();
    let cutoff = now_ms().saturating_sub(24 * 60 * 60 * 1000);
    raw.lines()
        .filter_map(|l| serde_json::from_str::<SentMark>(l).ok())
        .filter(|m| m.at >= cutoff)
        .collect()
}

fn mark(runtime: &str, session_id: &str, cwd: &str, text: &str) {
    let mut items = marks();
    items.push(SentMark {
        runtime: runtime.into(),
        session_id: session_id.into(),
        cwd: cwd.into(),
        text: text.chars().take(400).collect(),
        at: now_ms(),
    });
    if items.len() > 200 {
        items = items.split_off(items.len() - 200);
    }
    if let Some(d) = journal_path().parent() {
        let _ = fs::create_dir_all(d);
    }
    let mut body = items
        .iter()
        .filter_map(|i| serde_json::to_string(i).ok())
        .collect::<Vec<_>>()
        .join("\n");
    body.push('\n');
    let _ = fs::write(journal_path(), body);
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn results_path() -> PathBuf {
    home().join(".hisyocode/send-results.json")
}

pub fn receipt(client_id: &str) -> Option<SendResult> {
    if client_id.is_empty() {
        return None;
    }
    results().into_iter().find(|row| row.id == client_id)
}

pub fn results() -> Vec<SendResult> {
    let _g = results_lock();
    let mut items = results_unlocked();
    // wait スレッドがアプリ再起動・巻き込みクラッシュで死ぬと結果が
    // 永久に fired のまま残る。記録した pid がもう居ないなら失敗に落とす。
    // pid を持たない古い記録(旧バージョン由来)は 30 分で諦める。
    let now = now_ms();
    let mut dirty = false;
    for r in items.iter_mut() {
        if r.state != "fired" {
            continue;
        }
        if waiters(|s| s.contains(&r.id)) {
            continue;
        }
        let dead = match r.pid {
            // waiter を持たない限り(=再起動で孤児化)、pid が生きていても
            // 誰も結果を書かないので 30 分で諦める
            Some(pid) => {
                !crate::sys::pid_alive(pid) || now.saturating_sub(r.at) > 30 * 60 * 1000
            }
            None => now.saturating_sub(r.at) > 30 * 60 * 1000,
        };
        if dead {
            r.state = "err".into();
            r.error = "送信プロセスが途中で終了(追跡中断)".into();
            r.at = now;
            dirty = true;
        }
    }
    if dirty {
        if let Ok(body) = serde_json::to_string(&items) {
            let _ = fs::write(results_path(), body);
        }
    }
    items
}

fn results_unlocked() -> Vec<SendResult> {
    let raw = fs::read_to_string(results_path()).unwrap_or_default();
    let mut items: Vec<SendResult> = serde_json::from_str(&raw).unwrap_or_default();
    let cutoff = now_ms().saturating_sub(24 * 60 * 60 * 1000);
    items.retain(|r| r.at >= cutoff);
    // 同じ id の重複は後のもの(新しい状態)だけ残す
    let mut seen = std::collections::HashSet::new();
    let mut dedup: Vec<SendResult> = Vec::with_capacity(items.len());
    for r in items.into_iter().rev() {
        if seen.insert(r.id.clone()) {
            dedup.push(r);
        }
    }
    dedup.reverse();
    dedup
}

fn record(id: &str, state: &str, error: &str) {
    record_pid(id, state, error, None);
}

fn record_pid(id: &str, state: &str, error: &str, pid: Option<u32>) {
    if id.is_empty() {
        return;
    }
    let _g = results_lock();
    let mut items = results_unlocked();
    // 状態遷移(fired→ok/err)で複数行になるのを防ぐ。同じ id は最新状態で上書き
    match items.iter_mut().find(|r| r.id == id) {
        Some(r) => {
            r.state = state.into();
            r.error = error.chars().take(300).collect();
            r.at = now_ms();
            if pid.is_some() {
                r.pid = pid;
            }
        }
        None => items.push(SendResult {
            id: id.into(),
            state: state.into(),
            error: error.chars().take(300).collect(),
            at: now_ms(),
            pid,
        }),
    }
    if items.len() > 200 {
        items = items.split_off(items.len() - 200);
    }
    if let Some(d) = results_path().parent() {
        let _ = fs::create_dir_all(d);
    }
    if let Ok(body) = serde_json::to_string(&items) {
        let _ = fs::write(results_path(), body);
    }
}

fn load_outbox() -> Vec<Pending> {
    let raw = fs::read_to_string(outbox_path()).unwrap_or_default();
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_outbox(items: &[Pending]) -> Result<(), String> {
    if let Some(d) = outbox_path().parent() {
        fs::create_dir_all(d).map_err(|e| e.to_string())?;
    }
    fs::write(outbox_path(), serde_json::to_string_pretty(items).map_err(|e| e.to_string())?).map_err(|e| e.to_string())
}

fn busy(runtime: &str, session_id: &str) -> bool {
    if session_id.is_empty() {
        return false;
    }
    crate::scan::last_list().iter().any(|s| {
        s.runtime == runtime
            && (s.session_id == session_id || s.id == session_id)
            && s.status == "running"
    })
}

pub fn send(req: SendReq) -> Result<String, String> {
    let text = req.text.trim();
    if text.is_empty() {
        return Err("空".into());
    }
    if let Some(existing) = receipt(&req.client_id) {
        if existing.state == "ok" {
            return Ok("ok".into());
        }
        if existing.state == "fired" {
            return Ok("sent".into());
        }
    }
    if !req.client_id.is_empty()
        && list()
            .iter()
            .any(|item| item.client_id == req.client_id)
    {
        return Ok("queued".into());
    }
    let mode = req.mode.trim();
    let queue = match mode {
        "now" => false,
        "queue" => true,
        _ => busy(&req.runtime, &req.session_id),
    };
    if queue {
        enqueue(&req, text)?;
        return Ok("queued".into());
    }
    let rid = if req.client_id.is_empty() {
        next_id("s")
    } else {
        req.client_id.clone()
    };
    fire(&req.runtime, &req.session_id, &req.cwd, text, &rid)?;
    Ok("sent".into())
}

fn next_id(prefix: &str) -> String {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    format!("{prefix}-{}-{seq}", now_ms())
}

fn enqueue(req: &SendReq, text: &str) -> Result<(), String> {
    let _g = outbox_lock();
    let mut items = load_outbox();
    items.push(Pending {
        id: next_id("p"),
        runtime: req.runtime.clone(),
        session_id: req.session_id.clone(),
        cwd: req.cwd.clone(),
        text: text.to_string(),
        at: now_ms(),
        tries: 0,
        client_id: req.client_id.clone(),
    });
    save_outbox(&items)
}

pub fn list() -> Vec<Pending> {
    let _g = outbox_lock();
    load_outbox()
}

pub fn cancel(id: &str) -> Result<Vec<Pending>, String> {
    let _g = outbox_lock();
    let items: Vec<Pending> = load_outbox().into_iter().filter(|p| p.id != id).collect();
    save_outbox(&items)?;
    Ok(items)
}

pub fn flush() {
    let _g = outbox_lock();
    let items = load_outbox();
    if items.is_empty() {
        return;
    }
    let mut keep = Vec::new();
    let mut sent = std::collections::BTreeSet::new();
    for mut it in items {
        let key = format!("{}:{}", it.runtime, it.session_id);
        if sent.contains(&key) || busy(&it.runtime, &it.session_id) {
            keep.push(it);
            continue;
        }
        // 結果は UI の pending turn と同じ id(client_id)で記録する。
        // キュー id だと失敗バッジがターンに付かない
        let rid = if it.client_id.is_empty() {
            it.id.clone()
        } else {
            it.client_id.clone()
        };
        match fire(&it.runtime, &it.session_id, &it.cwd, &it.text, &rid) {
            Ok(()) => {
                sent.insert(key);
            }
            Err(e) => {
                it.tries += 1;
                // 永遠に再送し続けない。上限で諦めて失敗として記録
                if it.tries >= 4 {
                    record(&rid, "err", &e);
                } else {
                    keep.push(it);
                }
            }
        }
    }
    let _ = save_outbox(&keep);
}

fn fire(runtime: &str, session_id: &str, cwd: &str, text: &str, rid: &str) -> Result<(), String> {
    let home = home();
    let cfg = crate::plugins::load_config(&home);
    let plug = cfg.plugins.get(runtime);
    let model = plug.and_then(|p| p.model.clone()).unwrap_or_default();
    let effort = plug.and_then(|p| p.effort.clone()).unwrap_or_default();
    let dir = if cwd.is_empty() {
        home
    } else {
        PathBuf::from(cwd)
    };
    if runtime == "devin" {
        devin_acp_send(session_id, &dir, text, rid)?;
        mark(runtime, session_id, cwd, text);
        return Ok(());
    }
    #[cfg(windows)]
    {
        let args = runtime_args(runtime, session_id, text, &model, &effort)?;
        spawn_tracked_native(runtime, &args, &dir, rid)?;
        mark(runtime, session_id, cwd, text);
        return Ok(());
    }
    #[cfg(not(windows))]
    {
        let cmd = match runtime {
            "codex" => codex_cmd(session_id, text, &model, &effort),
            "claude" => claude_cmd(session_id, text, &model),
            "opencode" => opencode_cmd(session_id, text),
            _ => return Err("このランタイムは送信未対応".into()),
        };
        spawn_tracked(&cmd, &dir, rid)?;
        mark(runtime, session_id, cwd, text);
        Ok(())
    }
}

#[cfg(windows)]
fn runtime_args(
    runtime: &str,
    id: &str,
    text: &str,
    model: &str,
    effort: &str,
) -> Result<Vec<String>, String> {
    let mut args = match runtime {
        "codex" => {
            let mut a = vec!["exec".into(), "resume".into(), id.into()];
            if !effort.is_empty() {
                a.extend(["--effort".into(), effort.into()]);
            }
            if !model.is_empty() {
                a.extend(["--model".into(), model.into()]);
            }
            a
        }
        "claude" => {
            let mut a = vec![
                "-p".into(),
                "--output-format".into(),
                "text".into(),
                "--resume".into(),
                id.into(),
            ];
            if !model.is_empty() {
                a.extend(["--model".into(), model.into()]);
            }
            a
        }
        "opencode" => vec!["run".into(), "--session".into(), id.into()],
        _ => return Err("このランタイムは送信未対応".into()),
    };
    args.push("--".into());
    args.push(text.into());
    Ok(args)
}

// Devin は resume/send の CLI が無いので `devin acp` の
// session/load + session/prompt で既存セッションへ送る。
// ACP プロセスはターン終了まで生かす必要があるため専用スレッドで保持する。
fn devin_acp_send(session_id: &str, dir: &Path, text: &str, rid: &str) -> Result<(), String> {
    use std::io::{BufRead, BufReader, Write};
    use std::process::Stdio;

    // セッションの記録した cwd が /tmp 消去等で無いことがある。
    // spawn_tracked と同じくホームへ落とす(送れなくするより送る方がよい)
    let dir = if dir.is_dir() { dir.to_path_buf() } else { home() };
    let mut child = crate::sys::cmd("devin")
        .arg("acp")
        .current_dir(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("devin acp 起動失敗: {e}"))?;
    let Some(mut stdin) = child.stdin.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("devin acp stdin 取得失敗".into());
    };
    let Some(stdout) = child.stdout.take() else {
        drop(stdin);
        let _ = child.kill();
        let _ = child.wait();
        return Err("devin acp stdout 取得失敗".into());
    };
    let acp_pid = child.id();
    let sid = session_id.to_string();
    let cwd_s = dir.to_string_lossy().to_string();
    let prompt = text.to_string();
    let rid = rid.to_string();
    waiters(|s| {
        s.insert(rid.clone());
    });
    let err_rid = rid.clone();
    let child_guard = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let child_in_thread = std::sync::Arc::clone(&child_guard);
    let spawned = std::thread::Builder::new()
        .name("hisyocode-acp".into())
        .spawn(move || {
            record_pid(&rid, "fired", "", Some(acp_pid));
            let mut stdout = BufReader::new(stdout);
            let write = |stdin: &mut std::process::ChildStdin, v: serde_json::Value| {
                let _ = writeln!(stdin, "{}", v);
                let _ = stdin.flush();
            };
            write(
                &mut stdin,
                serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                    "protocolVersion":1,
                    "clientCapabilities":{"fs":{"readTextFile":false,"writeTextFile":false}}
                }}),
            );
            let mut step = 1u64;
            let deadline = now_ms() + 4 * 60 * 60 * 1000;
            let mut line = String::new();
            let mut done: Option<Result<(), String>> = None;
            while now_ms() < deadline {
                line.clear();
                let Ok(n) = stdout.read_line(&mut line) else {
                    done = Some(Err("切断".into()));
                    break;
                };
                if n == 0 {
                    done = Some(Err("切断".into()));
                    break;
                }
                let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else {
                    continue;
                };
                // サーバからのリクエストには応答して止まらないようにする。
                // 許可要求はここでは判断しない（未許可として返す）
                if let (Some(id), Some(_m)) = (msg.get("id").cloned(), msg.get("method")) {
                    let result = if msg.get("method").and_then(|m| m.as_str())
                        == Some("session/request_permission")
                    {
                        serde_json::json!({"outcome":{"outcome":"cancelled"}})
                    } else {
                        serde_json::Value::Null
                    };
                    write(
                        &mut stdin,
                        serde_json::json!({"jsonrpc":"2.0","id":id,"result":result}),
                    );
                    continue;
                }
                if msg.get("id").and_then(|i| i.as_u64()) != Some(step) {
                    continue;
                }
                if let Some(e) = msg.get("error") {
                    done = Some(Err(e.to_string().chars().take(200).collect()));
                    break;
                }
                match step {
                    1 => write(
                        &mut stdin,
                        serde_json::json!({"jsonrpc":"2.0","id":2,"method":"session/load","params":{
                            "sessionId":sid,"cwd":cwd_s,"mcpServers":[]
                        }}),
                    ),
                    2 => write(
                        &mut stdin,
                        serde_json::json!({"jsonrpc":"2.0","id":3,"method":"session/prompt","params":{
                            "sessionId":sid,
                            "prompt":[{"type":"text","text":prompt}]
                        }}),
                    ),
                    _ => {
                        done = Some(Ok(())); // prompt の応答(stopReason)
                        break;
                    }
                }
                step += 1;
            }
            match done.unwrap_or_else(|| Err("タイムアウト".into())) {
                Ok(()) => record(&rid, "ok", ""),
                Err(e) => record(&rid, "err", &e),
            }
            if let Some(mut c) = child_in_thread.lock().unwrap().take() {
                let _ = c.kill();
                let _ = c.wait();
            }
            waiters(|s| {
                s.remove(&rid);
            });
        });
    if let Err(e) = spawned {
        if let Some(mut c) = child_guard.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        waiters(|s| {
            s.remove(&err_rid);
        });
        return Err(format!("devin acp スレッド失敗: {e}"));
    }
    Ok(())
}

fn codex_cmd(id: &str, text: &str, model: &str, effort: &str) -> String {
    let mut s = String::from("codex exec resume");
    s.push(' ');
    s.push_str(&sh_quote(id));
    if !effort.is_empty() {
        s.push_str(" --effort ");
        s.push_str(&sh_quote(effort));
    }
    if !model.is_empty() {
        s.push_str(" --model ");
        s.push_str(&sh_quote(model));
    }
    s.push_str(" -- ");
    s.push_str(&sh_quote(text));
    s
}

fn claude_cmd(id: &str, text: &str, model: &str) -> String {
    let mut s = String::from("claude -p --output-format text --resume");
    s.push(' ');
    s.push_str(&sh_quote(id));
    if !model.is_empty() {
        s.push_str(" --model ");
        s.push_str(&sh_quote(model));
    }
    s.push_str(" -- ");
    s.push_str(&sh_quote(text));
    s
}

fn opencode_cmd(id: &str, text: &str) -> String {
    format!("opencode run --session {} -- {}", sh_quote(id), sh_quote(text))
}

fn prepare_err_log(rid: &str) -> Result<(PathBuf, fs::File), String> {
    let err_dir = home().join(".hisyocode/send-err");
    let _ = fs::create_dir_all(&err_dir);
    let safe: String = rid
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let err_path = err_dir.join(format!("{safe}.log"));
    let err_file = fs::File::create(&err_path).map_err(|e| e.to_string())?;
    Ok((err_path, err_file))
}

fn watch_tracked_child(
    child: std::process::Child,
    err_path: PathBuf,
    rid: &str,
) -> Result<(), String> {
    let pid = child.id();
    let id = rid.to_string();
    // fired を見せる前に waiter を入れる。入れた後の results() は
    // 子が既に死んでいても墓標にしない。逆順だと並列テストが隙間で err にする。
    waiters(|s| {
        s.insert(id.clone());
    });
    record_pid(rid, "fired", "", Some(pid));
    let err_id = id.clone();
    let child_for_wait = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let child_in_thread = std::sync::Arc::clone(&child_for_wait);
    let spawned = std::thread::Builder::new()
        .name("hisyocode-send-wait".into())
        .spawn(move || {
            let mut child = child_in_thread.lock().unwrap().take().unwrap();
            match child.wait() {
                Ok(s) if s.success() => {
                    let _ = fs::remove_file(&err_path);
                    record(&id, "ok", "");
                }
                Ok(s) => {
                    let raw = fs::read_to_string(&err_path).unwrap_or_default();
                    let tail: String = raw
                        .lines()
                        .filter(|l| !l.trim().is_empty())
                        .next_back()
                        .unwrap_or("")
                        .chars()
                        .take(160)
                        .collect();
                    let why = format!("終了{}{}", s.code().map(|c| format!(" {c}")).unwrap_or_default(), if tail.is_empty() { tail } else { format!(" {tail}") });
                    // 結果を書く前に消す。待つ側は結果を見た時点でログが無いことを前提にする
                    let _ = fs::remove_file(&err_path);
                    record(&id, "err", &why);
                }
                Err(e) => record(&id, "err", &e.to_string()),
            }
            // 結果を書き終えてから外す(外す→書くだと隙間で墓標化される)
            waiters(|s| {
                s.remove(&id);
            });
        });
    if let Err(e) = spawned {
        if let Some(mut c) = child_for_wait.lock().unwrap().take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        waiters(|s| {
            s.remove(&err_id);
        });
        return Err(e.to_string());
    }
    Ok(())
}

#[cfg(windows)]
fn spawn_tracked_native(
    runtime: &str,
    args: &[String],
    cwd: &Path,
    rid: &str,
) -> Result<(), String> {
    let dir = if cwd.is_dir() { cwd.to_path_buf() } else { home() };
    let (err_path, err_file) = prepare_err_log(rid)?;
    let (program, full_args): (PathBuf, Vec<String>) =
        if let Some((path, mut prefix)) = crate::provider_login::native_cli(runtime) {
            prefix.extend(args.iter().cloned());
            (path, prefix)
        } else {
            (PathBuf::from(runtime), args.to_vec())
        };
    let mut c = crate::sys::cmd(program);
    c.args(&full_args)
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(err_file));
    let child = c.spawn().map_err(|e| e.to_string())?;
    watch_tracked_child(child, err_path, rid)
}

// 子プロセスの終了を待って send-results に成否を書く。
// stderr はファイルに逃がし、失敗時は末尾を理由にする。
fn spawn_tracked(cmd: &str, cwd: &Path, rid: &str) -> Result<(), String> {
    let dir = if cwd.is_dir() {
        cwd.to_path_buf()
    } else {
        home()
    };
    let (err_path, err_file) = prepare_err_log(rid)?;
    let mut c = crate::sys::login_shell();
    c.arg(cmd)
        .current_dir(&dir)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::from(err_file));
    let child = c.spawn().map_err(|e| e.to_string())?;
    watch_tracked_child(child, err_path, rid)
}

fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

#[cfg(test)]
mod tests {
    use super::*;

    // 子プロセス終了の追跡→結果記録を直接検証する。
    // 実CLIの成否(認証・セッション作成)に依存しないよう、失敗コマンドを使う。
    #[test]
    fn tracked_spawn_records_err_and_ok() {
        let bad = format!("qa-bad-{}", std::process::id());
        spawn_tracked(tracked_fail_cmd(), Path::new("/tmp"), &bad).unwrap();
        let hit = wait_result(&bad);
        assert_eq!(hit.state, "err");
        assert_tracked_fail(&hit);
        assert!(
            !home().join(format!(".hisyocode/send-err/{bad}.log")).exists(),
            "失敗後も err ログが残ってる"
        );

        let good = format!("qa-good-{}", std::process::id());
        spawn_tracked(tracked_ok_cmd(), Path::new("/tmp"), &good).unwrap();
        assert_eq!(wait_result(&good).state, "ok");
    }

    // login_shell 経由。Unix は終了コードと stderr 末尾まで見る。
    // Windows の cmd に true は無いので、存在する builtin と実在しないコマンドに分ける。
    #[cfg(windows)]
    fn tracked_fail_cmd() -> &'static str {
        "hisyocode-no-such-cmd-zzz"
    }
    #[cfg(not(windows))]
    fn tracked_fail_cmd() -> &'static str {
        "echo hisyocode-test-err-line >&2; exit 3"
    }
    #[cfg(windows)]
    fn tracked_ok_cmd() -> &'static str {
        "exit 0"
    }
    #[cfg(not(windows))]
    fn tracked_ok_cmd() -> &'static str {
        "true"
    }
    fn assert_tracked_fail(hit: &SendResult) {
        #[cfg(not(windows))]
        {
            assert!(hit.error.contains('3'), "終了コードが無い: {}", hit.error);
            assert!(
                hit.error.contains("hisyocode-test-err-line"),
                "stderr 末尾が無い: {}",
                hit.error
            );
        }
        #[cfg(windows)]
        {
            assert!(
                hit.error.contains("終了") && !hit.error.contains("追跡中断"),
                "失敗理由が無い: {}",
                hit.error
            );
        }
    }

    // true / sleep は Unix コマンド。Windows は cmd の即終了と ping の滞留にする。
    fn spawn_exits_now() -> std::process::Child {
        #[cfg(windows)]
        {
            crate::sys::cmd("cmd").args(["/C", "exit", "0"]).spawn().unwrap()
        }
        #[cfg(not(windows))]
        {
            crate::sys::cmd("true").spawn().unwrap()
        }
    }
    fn spawn_stays_up() -> std::process::Child {
        #[cfg(windows)]
        {
            crate::sys::cmd("ping")
                .args(["-n", "60", "127.0.0.1"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .unwrap()
        }
        #[cfg(not(windows))]
        {
            crate::sys::cmd("sleep").arg("60").spawn().unwrap()
        }
    }

    fn wait_result(rid: &str) -> SendResult {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            if let Some(hit) = results().into_iter().find(|r| r.id == rid) {
                if hit.state != "fired" {
                    return hit;
                }
            }
            assert!(std::time::Instant::now() < deadline, "結果が確定しない: {rid}");
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }

    // アプリ再起動等で wait スレッドが死ぬと結果が fired で残留する。
    // 記録した pid が死んでいれば err に落とし、生きていれば fired のまま
    #[test]
    fn fired_with_dead_pid_tombstones() {
        let base = std::process::id();
        let dead = format!("qa-dead-{base}");
        let live = format!("qa-live-{base}");
        let mut done = spawn_exits_now();
        let dead_pid = done.id();
        let _ = done.wait();
        let mut running = spawn_stays_up();
        let live_pid = running.id();
        record_pid(&dead, "fired", "", Some(dead_pid));
        record_pid(&live, "fired", "", Some(live_pid));
        let rs = results();
        let d = rs.iter().find(|r| r.id == dead).expect("dead entry");
        assert_eq!(d.state, "err", "dead pid が fired のまま");
        let l = rs.iter().find(|r| r.id == live).expect("live entry");
        assert_eq!(l.state, "fired", "live pid が誤って墓標化した");
        let _ = running.kill();
        let _ = running.wait();
        record(&live, "err", "test cleanup");
    }

    // 子が死んだ直後〜waitスレッドが結果を書くまでの隙間に results() が
    // 走ると墓標が終了コードを奪う。waiter 登録済みの fired は落とさない
    #[test]
    fn fired_with_live_waiter_is_not_tombstoned() {
        let base = std::process::id();
        let id = format!("qa-waited-{base}");
        let mut done = spawn_exits_now();
        let dead_pid = done.id();
        let _ = done.wait();
        record_pid(&id, "fired", "", Some(dead_pid));
        waiters(|s| {
            s.insert(id.clone());
        });
        let rs = results();
        let r = rs.iter().find(|r| r.id == id).expect("entry");
        assert_eq!(r.state, "fired", "waiter が居るのに墓標化した");
        waiters(|s| {
            s.remove(&id);
        });
        let rs = results();
        let r = rs.iter().find(|r| r.id == id).expect("entry");
        assert_eq!(r.state, "err", "waiter を外したら墓標化されるべき");
    }

    // enqueue → cancel でキューから消えること(実ファイル経由)
    #[test]
    fn enqueue_then_cancel_removes_pending() {
        let req = SendReq {
            runtime: "codex".into(),
            session_id: format!("qa-cancel-{}", std::process::id()),
            cwd: "/tmp".into(),
            mode: "queue".into(),
            client_id: format!("msg-qa-{}", std::process::id()),
            ..Default::default()
        };
        enqueue(&req, "cancel probe").unwrap();
        let hit = list()
            .into_iter()
            .find(|p| p.session_id == req.session_id)
            .expect("queued");
        assert_eq!(hit.client_id, req.client_id);
        let left = cancel(&hit.id).unwrap();
        assert!(!left.iter().any(|p| p.id == hit.id), "cancel で残った");
    }

    // record() は複数スレッドから同時に来る。書き込みが消えないこと
    #[test]
    fn concurrent_records_do_not_lose_updates() {
        let base = std::process::id();
        let mut hs = Vec::new();
        for i in 0..8 {
            hs.push(std::thread::spawn(move || {
                record(&format!("qa-conc-{base}-{i}"), "ok", "");
            }));
        }
        for h in hs {
            h.join().unwrap();
        }
        let rs = results();
        for i in 0..8 {
            let id = format!("qa-conc-{base}-{i}");
            assert!(rs.iter().any(|r| r.id == id), "lost update: {id}");
        }
    }

    #[test]
    fn same_client_id_is_idempotent() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let id = format!("msg-idem-{nonce}");
        record(&id, "ok", "");
        let req = SendReq {
            runtime: "codex".into(),
            session_id: format!("qa-idem-{nonce}"),
            cwd: "/tmp/example".into(),
            text: "hello".into(),
            mode: "now".into(),
            client_id: id.clone(),
        };
        assert_eq!(send(req).unwrap(), "ok");
        let queued = SendReq {
            runtime: "codex".into(),
            session_id: format!("qa-idem-q-{nonce}"),
            cwd: "/tmp/example".into(),
            text: "hello".into(),
            mode: "queue".into(),
            client_id: format!("msg-idem-q-{nonce}"),
        };
        // HOME=/tmp/emptyhome の残骸を残したまま数えない
        let before = list()
            .iter()
            .filter(|item| item.client_id == queued.client_id)
            .count();
        assert_eq!(send(queued.clone()).unwrap(), "queued");
        assert_eq!(send(queued.clone()).unwrap(), "queued");
        assert_eq!(
            list()
                .iter()
                .filter(|item| item.client_id == queued.client_id)
                .count(),
            before + 1
        );
    }
}
