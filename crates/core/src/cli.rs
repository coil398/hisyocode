//! 端末から使う `hisyocode run | say | wait`。アプリの接続サーバー（MCP）へつなぎ、
//! 会話を始める・送る・終わるまで待って返答を出す。

use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

const USAGE_RUN: &str = "使い方: hisyocode run --provider claude [--folder DIR] [--model M] [--effort E] [--account A] [--permission-mode MODE] [--json] [--no-wait] [--timeout 秒] 依頼\n承認方法: supervised（毎回確認）、auto_edits（編集は自動）、auto_review（自動審査・Codex 専用）、auto（自動判定）、full_access（確認なし）。省略時は既定の承認方法。";
const USAGE_SAY: &str = "使い方: hisyocode say [--json] [--no-wait] [--timeout 秒] スレッドID 依頼";
const USAGE_WAIT: &str = "使い方: hisyocode wait [--json] [--timeout 秒] スレッドID";
const USAGE_HELP: &str = "使い方:
  hisyocode [フォルダー]          アプリを開く
  hisyocode --open フォルダー     指定したフォルダーで開く
  hisyocode run --provider claude 依頼
                                 新しい会話を始めて返答を待つ
  hisyocode say スレッドID 依頼    既存の会話に送って返答を待つ
  hisyocode wait スレッドID        実行中の会話が終わるまで待つ
  hisyocode help | --help | -h    このヘルプを表示する

run・say・wait は接続サーバーが起動しているときに使えます。
各コマンドのオプションは、たとえば hisyocode run --help で確認できます。";

fn help_text(args: &[String]) -> Option<&'static str> {
    let usage = |command: &str| match command {
        "run" => Some(USAGE_RUN),
        "say" => Some(USAGE_SAY),
        "wait" => Some(USAGE_WAIT),
        _ => None,
    };
    match args {
        [help, ..] if matches!(help.as_str(), "--help" | "-h") => Some(USAGE_HELP),
        [help, rest @ ..] if help == "help" => Some(rest.first().and_then(|command| usage(command)).unwrap_or(USAGE_HELP)),
        [command, help] if matches!(help.as_str(), "--help" | "-h") => usage(command),
        _ => None,
    }
}

/// 端末用の引数なら終了コードを返す。アプリを開くときは `None`。
pub fn dispatch(args: &[String]) -> Option<i32> {
    if args.first().is_some_and(|arg| arg == "mcp-stdio") {
        return Some(crate::mcp_selection::managed::stdio(&args[1..]));
    }
    if !matches!(args.first().map(String::as_str), Some("run" | "say" | "wait"))
        && help_text(args).is_none()
    {
        return None;
    }
    attach_parent_console();
    let dir = std::env::var_os("HISYOCODE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| crate::sys::home_dir().join(".hisyocode"));
    let (stdout, stderr) = (std::io::stdout(), std::io::stderr());
    let caller = std::env::var(crate::mcp_selection::CALLER_ENV).ok();
    Some(run(args, &dir, caller.as_deref(), &mut stdout.lock(), &mut stderr.lock()))
}

/// デスクトップでは明示された起動引数だけを GUI に渡す。未知の CLI は起動しない。
pub fn dispatch_gui(args: &[String]) -> Option<i32> {
    if let Some(code) = dispatch(args) {
        return Some(code);
    }
    if gui_launch_args(args) {
        return None;
    }
    attach_parent_console();
    eprintln!("コマンドまたは引数を認識できませんでした。hisyocode help で使い方を確認できます。");
    Some(1)
}

fn gui_launch_args(args: &[String]) -> bool {
    let mut args = args.iter().map(String::as_str);
    let (mut folder, mut url) = (false, false);
    while let Some(arg) = args.next() {
        // Finder などからの旧形式の macOS 起動引数。
        #[cfg(target_os = "macos")]
        if arg.starts_with("-psn_") {
            continue;
        }
        let (value, is_url, explicit) = match arg {
            "--url" => (args.next(), true, true),
            "--open" => (args.next(), false, true),
            _ if arg.starts_with("--url=") => (arg.strip_prefix("--url="), true, true),
            _ if arg.starts_with("--open=") => (arg.strip_prefix("--open="), false, true),
            _ if crate::desktop::deep_link::has_scheme(arg) => (Some(arg), true, false),
            _ => (Some(arg), false, false),
        };
        let Some(value) = value.filter(|v| !v.is_empty() && !v.starts_with('-')) else {
            return false;
        };
        if is_url {
            if url {
                return false;
            }
            url = true;
        } else {
            // 裸の単語をコマンドと区別する。実在する相対フォルダーや、明示した
            // パス（絶対・相対）はこれまで通り扱う。
            let path = Path::new(value);
            let path_like = path.is_dir() || path.is_absolute()
                || matches!(value, "." | "..")
                || value.contains('/') || value.contains('\\');
            if folder || crate::desktop::deep_link::has_scheme(value) || (!explicit && !path_like) {
                return false;
            }
            folder = true;
        }
    }
    true
}

/// `dir` の `mcp-endpoint.json` で接続先を決める。`caller` は、このコマンドを実行したエージェントのキー。成功は 0、失敗・許可の要求・時間切れは 2 か 1。
pub fn run(args: &[String], dir: &Path, caller: Option<&str>, out: &mut dyn Write, err: &mut dyn Write) -> i32 {
    if let Some(help) = help_text(args) {
        return if writeln!(out, "{help}").is_ok() { 0 } else { 1 };
    }
    match command(args, dir, caller, out, err) {
        Ok(code) => code,
        Err(message) => {
            let _ = writeln!(err, "{message}");
            1
        }
    }
}

struct Options {
    values: Vec<(&'static str, String)>,
    json: bool,
    no_wait: bool,
    rest: Vec<String>,
}

impl Options {
    fn parse(args: &[String], flags: &[(&str, &'static str)]) -> Self {
        let mut options = Self { values: Vec::new(), json: false, no_wait: false, rest: Vec::new() };
        let mut iter = args.iter().peekable();
        while let Some(arg) = iter.next() {
            if let Some((_, key)) = flags.iter().find(|(flag, _)| flag == arg) {
                if let Some(value) = iter.next() {
                    options.values.push((key, value.clone()));
                    continue;
                }
            }
            match arg.as_str() {
                "--json" => options.json = true,
                "--no-wait" => options.no_wait = true,
                _ => options.rest.push(arg.clone()),
            }
        }
        options
    }

    fn get(&self, key: &str) -> Option<&str> {
        self.values.iter().rev().find(|(name, _)| *name == key).map(|(_, value)| value.as_str())
    }

    fn timeout(&self) -> Result<Option<Duration>, String> {
        match self.get("timeout") {
            None => Ok(None),
            Some(text) => text
                .parse::<u64>()
                .map(|secs| (secs > 0).then(|| Duration::from_secs(secs)))
                .map_err(|_| "--timeout には秒数を指定してください".to_owned()),
        }
    }
}

fn command(
    args: &[String], dir: &Path, caller: Option<&str>, out: &mut dyn Write, err: &mut dyn Write,
) -> Result<i32, String> {
    let rest = &args[1..];
    match args[0].as_str() {
        "run" => {
            let options = Options::parse(rest, &[
                ("--provider", "provider"), ("--folder", "folder"), ("--model", "model"),
                ("--effort", "effort"), ("--timeout", "timeout"), ("--account", "account"),
                ("--permission-mode", "permission_mode"),
            ]);
            if options.rest.iter().any(|arg| arg == "--permission-mode") {
                return Err("--permission-mode には承認方法を指定してください: supervised, auto_edits, auto_review, auto, full_access".into());
            }
            for (_, value) in options.values.iter().filter(|(key, _)| *key == "permission_mode") {
                if !matches!(value.as_str(), "supervised" | "auto_edits" | "auto_review" | "auto" | "full_access") {
                    return Err(format!("--permission-mode の値が正しくありません: {value}（supervised, auto_edits, auto_review, auto, full_access）"));
                }
            }
            let provider = options.get("provider").filter(|_| !options.rest.is_empty()).ok_or(USAGE_RUN)?;
            let timeout = options.timeout()?;
            let folder = std::path::absolute(options.get("folder").unwrap_or("."))
                .map_err(|error| format!("作業フォルダーを確認できませんでした: {error}"))?;
            let mut launch = json!({
                "provider": provider,
                "folder": folder.to_string_lossy(),
                "prompt": options.rest.join(" "),
                "from": "端末のコマンド",
            });
            for key in ["model", "effort", "account", "permission_mode"] {
                if let Some(value) = options.get(key) {
                    launch[key] = json!(value);
                }
            }
            let client = Client::connect(dir, caller)?;
            let started = client.call("thread_launch", launch)?;
            finish(&client, &started, None, &options, timeout, out, err)
        }
        "say" => {
            let options = Options::parse(rest, &[("--timeout", "timeout")]);
            let [thread, prompt @ ..] = options.rest.as_slice() else { return Err(USAGE_SAY.into()) };
            if prompt.is_empty() {
                return Err(USAGE_SAY.into());
            }
            let timeout = options.timeout()?;
            let client = Client::connect(dir, caller)?;
            let sent = client.call("thread_send", json!({
                "thread_id": thread, "prompt": prompt.join(" "), "from": "端末のコマンド",
            }))?;
            finish(&client, &sent, Some(thread), &options, timeout, out, err)
        }
        _ => {
            let options = Options::parse(rest, &[("--timeout", "timeout")]);
            let [thread] = options.rest.as_slice() else { return Err(USAGE_WAIT.into()) };
            let timeout = options.timeout()?;
            let client = Client::connect(dir, caller)?;
            wait(&client, thread, None, options.json, timeout, out, err)
        }
    }
}

/// 開始・送信の結果を受け、`--no-wait` ならスレッド ID を出し、そうでなければ終わるまで待つ。
fn finish(
    client: &Client,
    response: &Value,
    thread: Option<&String>,
    options: &Options,
    timeout: Option<Duration>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, String> {
    let started = thread.is_none();
    let thread = match thread {
        Some(thread) => thread.clone(),
        None => response["thread_id"].as_str().ok_or("会話を始められませんでした")?.to_owned(),
    };
    if options.no_wait {
        let line = match (options.json, started) {
            (true, _) => response.to_string(),
            (false, true) => thread,
            (false, false) => "ok".to_owned(),
        };
        writeln!(out, "{line}").map_err(|error| error.to_string())?;
        return Ok(0);
    }
    let after = response["after_seq"].as_u64();
    wait(client, &thread, after, options.json, timeout, out, err)
}

fn wait(
    client: &Client,
    thread: &str,
    mut after: Option<u64>,
    as_json: bool,
    timeout: Option<Duration>,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<i32, String> {
    let deadline = timeout.map(|timeout| Instant::now() + timeout);
    let (reason, polled) = loop {
        let mut arguments = json!({"thread_id": thread, "timeout_ms": 25000});
        if let Some(after) = after {
            arguments["after_seq"] = json!(after);
        }
        let polled = client.call("thread_wait", arguments)?;
        // 履歴の先頭から読む待ちは、イベントを受けるまで after_seq を付けない。
        if let Some(next) = polled["next_seq"].as_u64().filter(|next| *next > 0 || after.is_some()) {
            after = Some(next);
        }
        let reason = polled["reason"].as_str().unwrap_or_default().to_owned();
        if matches!(reason.as_str(), "turn_end" | "exited" | "approval" | "question") {
            break (reason, polled);
        }
        if deadline.is_some_and(|deadline| Instant::now() > deadline) {
            break ("timeout".to_owned(), polled);
        }
    };
    let reply = last_reply(client, thread)?;
    let last_error = polled["last_error"].as_str().map(str::to_owned);
    let write = |error: std::io::Error| error.to_string();
    let program = std::env::args_os()
        .next()
        .and_then(|path| Path::new(&path).file_stem().map(|name| name.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "hisyocode".into());
    if as_json {
        let result = json!({
            "thread_id": thread, "reason": reason, "status": polled["status"],
            "next_seq": after.unwrap_or(0), "reply": reply, "last_error": last_error,
        });
        writeln!(out, "{}", serde_json::to_string_pretty(&result).map_err(|error| error.to_string())?).map_err(write)?;
    } else {
        match reason.as_str() {
            "approval" | "question" => writeln!(err, "許可を求めています。アプリで答えてください ({thread})"),
            "timeout" => writeln!(err, "まだ実行中です: {program} wait {thread}"),
            _ => match &last_error {
                Some(message) => writeln!(err, "{message}"),
                None => Ok(()),
            },
        }
        .map_err(write)?;
        if !reply.is_empty() {
            writeln!(out, "{reply}").map_err(write)?;
        }
    }
    let done = reason == "turn_end" || (reason == "exited" && !reply.is_empty());
    Ok(if done && last_error.is_none() { 0 } else { 2 })
}

fn last_reply(client: &Client, thread: &str) -> Result<String, String> {
    let read = client.call("thread_read", json!({"thread_id": thread, "limit": 1}))?;
    let texts: Vec<&str> = read["turns"]
        .as_array()
        .and_then(|turns| turns.last())
        .and_then(|turn| turn["items"].as_array())
        .into_iter()
        .flatten()
        .filter_map(|item| item["AssistantMessage"]["text"].as_str())
        .collect();
    Ok(texts.join("\n\n"))
}

struct Client {
    url: String,
    token: String,
    http: reqwest::blocking::Client,
}

impl Client {
    fn connect(dir: &Path, caller: Option<&str>) -> Result<Self, String> {
        let text = std::fs::read_to_string(dir.join("mcp-endpoint.json"))
            .map_err(|_| "hisyocode が起動していません。アプリでサーバーを開始してください".to_owned())?;
        let endpoint: Value = serde_json::from_str(&text).map_err(|_| "接続先を読めませんでした".to_owned())?;
        let field = |name: &str| endpoint[name].as_str().map(str::to_owned).ok_or("接続先を読めませんでした".to_owned());
        let http = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(60))
            .build()
            .map_err(|error| error.to_string())?;
        let mut token = field("token")?;
        if let Some(caller) = caller {
            token = format!("{token}.{caller}");
        }
        Ok(Self { url: field("url")?, token, http })
    }

    fn call(&self, tool: &str, arguments: Value) -> Result<Value, String> {
        let body = json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": format!("hisyocode_{tool}"), "arguments": arguments},
        });
        let text = self
            .http
            .post(&self.url)
            .bearer_auth(&self.token)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .body(body.to_string())
            .send()
            .and_then(|response| response.text())
            .map_err(|error| format!("hisyocode に接続できませんでした: {error}"))?;
        let response: Value = serde_json::from_str(&text).map_err(|_| "応答を読めませんでした".to_owned())?;
        if let Some(error) = response.get("error") {
            return Err(error["message"].as_str().unwrap_or("失敗しました").to_owned());
        }
        let result = &response["result"];
        if result["isError"].as_bool() == Some(true) {
            return Err(result["content"][0]["text"].as_str().unwrap_or("失敗しました").to_owned());
        }
        match result.get("structuredContent") {
            Some(value) if !value.is_null() => Ok(value.clone()),
            _ => serde_json::from_str(result["content"][0]["text"].as_str().unwrap_or("null"))
                .map_err(|_| "応答を読めませんでした".to_owned()),
        }
    }
}

/// Windows のリリース版は GUI サブシステムで、起動元の端末に出力が出ない。起動元の端末へつなぎ直す。
fn attach_parent_console() {
    #[cfg(windows)]
    {
        use std::os::windows::io::IntoRawHandle;
        use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
        use windows_sys::Win32::System::Console::{
            AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
        };
        // SAFETY: Win32 の呼び出しだけで、渡すハンドルは直前に開いた有効なものか既存のもの。
        unsafe { AttachConsole(ATTACH_PARENT_PROCESS) };
        for slot in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            let current = unsafe { GetStdHandle(slot) };
            if !current.is_null() && current != INVALID_HANDLE_VALUE {
                continue;
            }
            if let Ok(console) = std::fs::OpenOptions::new().write(true).open("CONOUT$") {
                unsafe { SetStdHandle(slot, console.into_raw_handle() as _) };
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    /// 受けた呼び出し（ツール名と引数）を記録し、`respond` の返す値を返す接続サーバー。
    fn server(
        dir: &Path,
        respond: impl Fn(&str, &Value) -> Result<Value, String> + Send + 'static,
    ) -> Arc<Mutex<Vec<(String, Value)>>> {
        server_for(dir, "secret", respond)
    }

    fn server_for(
        dir: &Path, bearer: &'static str,
        respond: impl Fn(&str, &Value) -> Result<Value, String> + Send + 'static,
    ) -> Arc<Mutex<Vec<(String, Value)>>> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        std::fs::write(dir.join("mcp-endpoint.json"), json!({"url": url, "token": "secret"}).to_string()).unwrap();
        let calls = Arc::new(Mutex::new(Vec::new()));
        let log = calls.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut length = 0;
                let mut authorized = false;
                loop {
                    let mut line = String::new();
                    reader.read_line(&mut line).unwrap();
                    let lower = line.to_ascii_lowercase();
                    authorized |= lower.trim_end() == format!("authorization: bearer {bearer}");
                    if let Some(value) = lower.strip_prefix("content-length:") {
                        length = value.trim().parse().unwrap();
                    }
                    if line == "\r\n" {
                        break;
                    }
                }
                let mut body = vec![0; length];
                reader.read_exact(&mut body).unwrap();
                let request: Value = serde_json::from_slice(&body).unwrap();
                let tool = request["params"]["name"].as_str().unwrap().trim_start_matches("hisyocode_").to_owned();
                let arguments = request["params"]["arguments"].clone();
                let result = if authorized { respond(&tool, &arguments) } else { Err("認証".into()) };
                log.lock().unwrap().push((tool, arguments));
                let result = match result {
                    Ok(value) => json!({"content":[{"type":"text","text":value.to_string()}],"structuredContent":value,"isError":false}),
                    Err(text) => json!({"content":[{"type":"text","text":text}],"isError":true}),
                };
                let payload = json!({"jsonrpc":"2.0","id":1,"result":result}).to_string();
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}", payload.len()).unwrap();
            }
        });
        calls
    }

    fn strings(args: &[&str]) -> Vec<String> {
        args.iter().map(|arg| (*arg).to_owned()).collect()
    }

    fn execute(args: &[&str], dir: &Path) -> (i32, String, String) {
        execute_as(None, args, dir)
    }

    fn execute_as(caller: Option<&str>, args: &[&str], dir: &Path) -> (i32, String, String) {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run(&strings(args), dir, caller, &mut out, &mut err);
        (code, String::from_utf8(out).unwrap(), String::from_utf8(err).unwrap())
    }

    fn finished(tool: &str, arguments: &Value) -> Result<Value, String> {
        Ok(match tool {
            "thread_launch" => json!({"thread_id": "t-1", "after_seq": 0}),
            "thread_send" => json!({"after_seq": 7}),
            "thread_wait" => json!({"reason": "turn_end", "status": "完了", "next_seq": 9, "last_error": null}),
            "thread_read" => {
                assert_eq!(arguments["thread_id"], "t-1");
                json!({"turns": [
                    {"items": [{"AssistantMessage": {"text": "前の返答"}}]},
                    {"items": [{"UserMessage": {"text": "依頼"}}, {"AssistantMessage": {"text": "一つ目"}}, {"AssistantMessage": {"text": "二つ目"}}]},
                ]})
            }
            other => return Err(format!("想定外: {other}")),
        })
    }

    #[test]
    fn commands_of_an_agent_carry_its_key() {
        let dir = tempfile::tempdir().unwrap();
        server_for(dir.path(), "secret.h-1", finished);
        let (code, _, error) = execute_as(Some("h-1"), &["say", "--no-wait", "t-1", "依頼"], dir.path());
        assert_eq!(code, 0, "{error}");
    }

    #[test]
    fn dispatch_ignores_other_commands() {
        assert_eq!(dispatch(&strings(&["--open", "/tmp"])), None);
        assert_eq!(dispatch(&[]), None);
        assert_eq!(dispatch(&strings(&["/tmp/work"])), None);
    }

    #[test]
    fn desktop_unknown_cli_does_not_open_another_gui() {
        for args in [
            vec!["list", "--limit", "20"],
            vec!["not-a-real-cli-command-7f1d"],
            vec!["--unknown"],
            vec!["--open"],
            vec!["--url"],
            vec!["--open", "--limit"],
            vec!["--open", "/tmp/work", "--unknown"],
            vec!["/tmp/work", "list"],
        ] {
            assert_eq!(dispatch_gui(&strings(&args)), Some(1), "{args:?}");
        }
    }

    #[test]
    fn desktop_launch_still_accepts_folders_and_links() {
        let url = "HISYOCODE://thread/codex%2Fabc";
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().to_str().unwrap();
        let inline = format!("--url={url}");
        for args in [
            vec![],
            vec!["."],
            vec![folder],
            vec!["relative/folder"],
            vec!["--open", "folder"],
            vec!["--open=/tmp/work"],
            vec![url],
            vec!["--url", url],
            vec![inline.as_str()],
            vec![url, "--open", folder],
            vec![folder, url],
            vec!["--url", "https://example.com"],
        ] {
            assert_eq!(dispatch_gui(&strings(&args)), None, "{args:?}");
        }
        #[cfg(target_os = "macos")]
        assert_eq!(dispatch_gui(&strings(&["-psn_0_123"])), None);
        assert_eq!(dispatch_gui(&strings(&["--help"])), Some(0));
        // 同じ dispatch を利用する接続サーバーの起動引数は従来通り。
        assert_eq!(dispatch(&strings(&["--desktop-background"])), None);
    }

    #[test]
    fn help_is_handled_by_cli_instead_of_opening_the_app() {
        assert_eq!(dispatch(&strings(&["--help"])), Some(0));
    }

    #[test]
    fn help_works_without_a_connection_server() {
        let dir = tempfile::tempdir().unwrap();
        for flag in ["help", "--help", "-h"] {
            let (code, out, err) = execute(&[flag], dir.path());
            assert_eq!((code, err.as_str()), (0, ""));
            assert!(out.starts_with("使い方:\n"));
            assert!(out.contains("hisyocode run"));
            assert!(out.contains("hisyocode say"));
            assert!(out.contains("hisyocode wait"));
        }
        for (command, usage) in [("run", USAGE_RUN), ("say", USAGE_SAY), ("wait", USAGE_WAIT)] {
            for flag in ["--help", "-h"] {
                assert_eq!(execute(&[command, flag], dir.path()), (0, format!("{usage}\n"), String::new()));
            }
            assert_eq!(execute(&["help", command], dir.path()), (0, format!("{usage}\n"), String::new()));
        }
        assert_eq!(help_text(&strings(&["say", "t-1", "--help"])), None);
    }

    #[test]
    fn run_starts_a_thread_and_prints_the_last_turn() {
        let dir = tempfile::tempdir().unwrap();
        let calls = server(dir.path(), finished);
        let (code, out, err) = execute(
            &["run", "--provider", "claude", "--folder", "/work/app", "--model", "m", "--account", "sub", "調べて", "ください"],
            dir.path(),
        );
        assert_eq!((code, out.as_str(), err.as_str()), (0, "一つ目\n\n二つ目\n", ""));
        let calls = calls.lock().unwrap();
        let (tool, launch) = &calls[0];
        assert_eq!(tool, "thread_launch");
        assert_eq!(launch["provider"], "claude");
        assert_eq!(launch["prompt"], "調べて ください");
        assert_eq!(launch["model"], "m");
        assert_eq!(launch["account"], "sub");
        assert_eq!(launch["from"], "端末のコマンド");
        assert!(launch.get("effort").is_none());
        assert_eq!(calls[1].0, "thread_wait");
        assert_eq!(calls[1].1["after_seq"], 0);
    }

    #[test]
    fn run_passes_an_explicit_permission_mode_to_thread_launch() {
        for mode in ["supervised", "auto_edits", "auto_review", "auto", "full_access"] {
            let dir = tempfile::tempdir().unwrap();
            let calls = server(dir.path(), finished);
            let (code, _, err) = execute(
                &["run", "--provider", "codex", "--no-wait", "--permission-mode", mode, "依頼"],
                dir.path(),
            );
            assert_eq!(code, 0, "mode={mode}: {err}");
            assert_eq!(calls.lock().unwrap()[0].1["permission_mode"], mode);
        }
    }

    #[test]
    fn run_omits_permission_mode_when_not_specified() {
        let dir = tempfile::tempdir().unwrap();
        let calls = server(dir.path(), finished);
        let (code, _, err) = execute(&["run", "--provider", "codex", "--no-wait", "依頼"], dir.path());
        assert_eq!(code, 0, "{err}");
        assert!(calls.lock().unwrap()[0].1.get("permission_mode").is_none());
    }

    #[test]
    fn run_rejects_unknown_or_missing_permission_mode_before_connecting() {
        let dir = tempfile::tempdir().unwrap();
        for (args, expected) in [
            (&["run", "--provider", "codex", "--permission-mode", "unsafe", "依頼"][..], "値が正しくありません"),
            (&["run", "--provider", "codex", "--permission-mode", "unsafe", "--permission-mode", "auto", "依頼"][..], "値が正しくありません"),
            (&["run", "--provider", "codex", "--permission-mode"][..], "承認方法を指定してください"),
        ] {
            let (code, _, err) = execute(args, dir.path());
            assert_eq!(code, 1);
            assert!(err.contains(expected), "{err}");
        }
    }

    #[test]
    fn run_can_return_after_the_launch() {
        let dir = tempfile::tempdir().unwrap();
        let calls = server(dir.path(), finished);
        assert_eq!(execute(&["run", "--provider", "codex", "--no-wait", "依頼"], dir.path()), (0, "t-1\n".into(), String::new()));
        let (code, out, _) = execute(&["run", "--provider", "codex", "--no-wait", "--json", "依頼"], dir.path());
        assert_eq!(code, 0);
        assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["thread_id"], "t-1");
        assert!(calls.lock().unwrap().iter().all(|(tool, _)| tool == "thread_launch"));
    }

    #[test]
    fn say_waits_after_the_sent_message() {
        let dir = tempfile::tempdir().unwrap();
        let calls = server(dir.path(), finished);
        let (code, out, _) = execute(&["say", "--json", "t-1", "続けて"], dir.path());
        assert_eq!(code, 0);
        let result: Value = serde_json::from_str(&out).unwrap();
        assert_eq!((result["reason"].as_str(), result["reply"].as_str()), (Some("turn_end"), Some("一つ目\n\n二つ目")));
        let calls = calls.lock().unwrap();
        assert_eq!(calls[0].1["thread_id"], "t-1");
        assert_eq!(calls[0].1["prompt"], "続けて");
        assert_eq!(calls[1].1["after_seq"], 7);
    }

    #[test]
    fn wait_reads_from_the_current_state() {
        let dir = tempfile::tempdir().unwrap();
        let calls = server(dir.path(), finished);
        assert_eq!(execute(&["wait", "t-1"], dir.path()).0, 0);
        assert!(calls.lock().unwrap()[0].1.get("after_seq").is_none());
    }

    #[test]
    fn approvals_and_failures_exit_with_2() {
        let dir = tempfile::tempdir().unwrap();
        server(dir.path(), |tool, arguments| match tool {
            "thread_wait" => Ok(json!({"reason": "approval", "next_seq": 3})),
            _ => finished(tool, arguments),
        });
        let (code, out, err) = execute(&["wait", "t-1"], dir.path());
        assert_eq!(code, 2);
        assert!(err.contains("許可を求めています"));
        assert!(out.contains("二つ目"));

        let dir = tempfile::tempdir().unwrap();
        server(dir.path(), |tool, arguments| match tool {
            "thread_wait" => Ok(json!({"reason": "turn_end", "next_seq": 3, "last_error": "失敗しました"})),
            _ => finished(tool, arguments),
        });
        let (code, _, err) = execute(&["wait", "t-1"], dir.path());
        assert_eq!((code, err.as_str()), (2, "失敗しました\n"));
    }

    #[test]
    fn a_running_thread_is_polled_until_the_timeout() {
        let dir = tempfile::tempdir().unwrap();
        let calls = server(dir.path(), |tool, arguments| match tool {
            "thread_wait" => Ok(json!({"reason": "timeout", "next_seq": 0})),
            _ => finished(tool, arguments),
        });
        let (code, _, err) = execute(&["wait", "--timeout", "1", "t-1"], dir.path());
        assert_eq!(code, 2);
        assert!(err.contains(" wait t-1"));
        assert!(calls.lock().unwrap().iter().all(|(_, arguments)| arguments.get("after_seq").is_none()));
    }

    #[test]
    fn errors_are_reported_without_a_running_app() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(execute(&["wait", "t-1"], dir.path()), (1, String::new(), "hisyocode が起動していません。アプリでサーバーを開始してください\n".into()));
        assert_eq!(execute(&["run", "依頼"], dir.path()).2, format!("{USAGE_RUN}\n"));
        assert_eq!(execute(&["say", "t-1"], dir.path()).2, format!("{USAGE_SAY}\n"));
        assert_eq!(execute(&["wait"], dir.path()).2, format!("{USAGE_WAIT}\n"));
        assert_eq!(execute(&["wait", "--timeout", "x", "t-1"], dir.path()).2, "--timeout には秒数を指定してください\n");

        let calls = server(dir.path(), |_, _| Err("このプロバイダーは使えません".into()));
        let (code, _, err) = execute(&["run", "--provider", "x", "依頼"], dir.path());
        assert_eq!((code, err.as_str()), (1, "このプロバイダーは使えません\n"));
        assert_eq!(calls.lock().unwrap().len(), 1);
    }
}
