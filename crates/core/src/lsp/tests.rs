use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use crate::agent::location::Location;
use crate::ui_prefs::LspStartMode;

use super::catalog::{self, InstallRecipe, ServerSpec};
use super::client::CancelToken;
use super::manager;
use super::pool::{LspPool, LspPoolConfig, ServerAction, fallback_symbol_search};
use super::protocol::{ServerSourceKind, ServerState};
use super::LspError;

const MOCK_SERVER_SRC: &str = r##"
use std::fs::OpenOptions;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::thread;
use std::time::Duration;

fn log_event(path: &str, line: &str) {
    if path.is_empty() { return; }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(f, "{line}");
    }
}

fn read_msg<R: BufRead>(reader: &mut R) -> Option<String> {
    let mut content_len: Option<usize> = None;
    let mut line = String::new();
    let mut saw = false;
    loop {
        line.clear();
        let n = reader.read_line(&mut line).ok()?;
        if n == 0 {
            return None;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            if saw { break; }
            continue;
        }
        saw = true;
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_len = v.trim().parse().ok();
            }
        }
    }
    let len = content_len?;
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf).ok()?;
    String::from_utf8(buf).ok()
}

fn send_msg(stdout: &mut io::StdoutLock<'_>, json: &str) {
    let header = format!("Content-Length: {}\r\n\r\n", json.len());
    let _ = stdout.write_all(header.as_bytes());
    let _ = stdout.write_all(json.as_bytes());
    let _ = stdout.flush();
}

fn extract_id(msg: &str) -> Option<String> {
    let idx = msg.find("\"id\":")?;
    let rest = msg[idx + 5..].trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit() && c != '-').unwrap_or(rest.len());
    (end > 0).then(|| rest[..end].to_owned())
}

fn extract_str(msg: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\":\"");
    let idx = msg.find(&pat)?;
    let rest = &msg[idx + pat.len()..];
    let mut out = String::new();
    let mut escaped = false;
    for ch in rest.chars() {
        if escaped {
            out.push(ch);
            escaped = false;
        } else if ch == '\\' {
            escaped = true;
        } else if ch == '"' {
            return Some(out);
        } else {
            out.push(ch);
        }
    }
    None
}

fn extract_u32(msg: &str, key: &str) -> Option<u32> {
    let pat = format!("\"{key}\":");
    let idx = msg.find(&pat)?;
    let rest = msg[idx + pat.len()..].trim_start();
    let end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
    rest[..end].parse().ok()
}

fn main() {
    let log_path = std::env::var("HISYOCODE_MOCK_LOG").unwrap_or_default();
    let encoding = std::env::var("HISYOCODE_MOCK_ENCODING").unwrap_or_else(|_| "utf-16".into());
    let stdin = io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut last_uri = String::new();

    while let Some(msg) = read_msg(&mut reader) {
        let method = extract_str(&msg, "method").unwrap_or_default();
        let id = extract_id(&msg);
        match method.as_str() {
            "initialize" => {
                log_event(&log_path, "initialize");
                let id = id.unwrap_or_else(|| "1".into());
                let resp = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"capabilities":{{"positionEncoding":"{encoding}","definitionProvider":true,"typeDefinitionProvider":true,"implementationProvider":true,"referencesProvider":true,"hoverProvider":true,"documentSymbolProvider":true,"workspaceSymbolProvider":true}}}}}}"#
                );
                send_msg(&mut out, &resp);
            }
            "initialized" => {
                log_event(&log_path, "initialized");
            }
            "textDocument/didOpen" => {
                if let Some(uri) = extract_str(&msg, "uri") {
                    last_uri = uri.clone();
                }
                let ver = extract_u32(&msg, "version").unwrap_or(0);
                log_event(&log_path, &format!("didOpen:v{ver}"));
                if msg.contains("TRIGGER_PROGRESS") {
                    send_msg(
                        &mut out,
                        r#"{"jsonrpc":"2.0","id":900,"method":"window/workDoneProgress/create","params":{"token":"idx-1"}}"#,
                    );
                    send_msg(
                        &mut out,
                        r#"{"jsonrpc":"2.0","method":"$/progress","params":{"token":"idx-1","value":{"kind":"begin","title":"Indexing","percentage":25}}}"#,
                    );
                    send_msg(
                        &mut out,
                        r#"{"jsonrpc":"2.0","method":"$/progress","params":{"token":"idx-1","value":{"kind":"report","percentage":75}}}"#,
                    );
                }
                if msg.contains("FINISH_PROGRESS") {
                    send_msg(
                        &mut out,
                        r#"{"jsonrpc":"2.0","method":"$/progress","params":{"token":"idx-1","value":{"kind":"end","message":"Done"}}}"#,
                    );
                }
            }
            "textDocument/didClose" => {
                log_event(&log_path, "didClose");
            }
            "workspace/didChangeWatchedFiles" => {
                log_event(&log_path, "didChangeWatchedFiles");
            }
            "$/cancelRequest" => {
                let cid = id.unwrap_or_default();
                log_event(&log_path, &format!("cancel:{cid}"));
            }
            "textDocument/definition" => {
                let id = id.unwrap_or_else(|| "0".into());
                let ch = extract_u32(&msg, "character").unwrap_or(0);
                log_event(&log_path, &format!("definition:char={ch}"));
                let resp = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"uri":"{last_uri}","range":{{"start":{{"line":0,"character":{ch}}},"end":{{"line":0,"character":{}}}}}}}}}"#,
                    ch + 2
                );
                send_msg(&mut out, &resp);
            }
            "textDocument/typeDefinition" | "textDocument/implementation" => {
                let id = id.unwrap_or_else(|| "0".into());
                let resp = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":[{{"uri":"{last_uri}","range":{{"start":{{"line":0,"character":0}},"end":{{"line":0,"character":3}}}}}}]}}"#
                );
                send_msg(&mut out, &resp);
            }
            "textDocument/references" => {
                let id = id.unwrap_or_else(|| "0".into());
                let resp = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":[{{"uri":"{last_uri}","range":{{"start":{{"line":0,"character":4}},"end":{{"line":0,"character":8}}}}}}]}}"#
                );
                send_msg(&mut out, &resp);
            }
            "textDocument/hover" => {
                let line = extract_u32(&msg, "line").unwrap_or(0);
                let id = id.unwrap_or_else(|| "0".into());
                if line == 99 {
                    log_event(&log_path, &format!("hover:slow:{id}"));
                    // Wait for cancel notification without blocking shutdown indefinitely.
                    thread::sleep(Duration::from_millis(800));
                    continue;
                }
                let resp = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":{{"contents":{{"kind":"markdown","value":"fn sample() -> usize"}},"range":{{"start":{{"line":0,"character":4}},"end":{{"line":0,"character":10}}}}}}}}"#
                );
                send_msg(&mut out, &resp);
            }
            "textDocument/documentSymbol" => {
                let id = id.unwrap_or_else(|| "0".into());
                let resp = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":[{{"name":"Sample","kind":23,"range":{{"start":{{"line":0,"character":0}},"end":{{"line":3,"character":1}}}},"selectionRange":{{"start":{{"line":0,"character":7}},"end":{{"line":0,"character":13}}}},"children":[{{"name":"run","kind":6,"range":{{"start":{{"line":1,"character":4}},"end":{{"line":2,"character":5}}}},"selectionRange":{{"start":{{"line":1,"character":7}},"end":{{"line":1,"character":10}}}}}}]}}]}}"#
                );
                send_msg(&mut out, &resp);
            }
            "workspace/symbol" => {
                let id = id.unwrap_or_else(|| "0".into());
                let resp = format!(
                    r#"{{"jsonrpc":"2.0","id":{id},"result":[{{"name":"Sample","kind":23,"location":{{"uri":"{last_uri}","range":{{"start":{{"line":0,"character":0}},"end":{{"line":0,"character":6}}}}}}}}]}}"#
                );
                send_msg(&mut out, &resp);
            }
            "shutdown" => {
                log_event(&log_path, "shutdown");
                let id = id.unwrap_or_else(|| "0".into());
                send_msg(&mut out, &format!(r#"{{"jsonrpc":"2.0","id":{id},"result":null}}"#));
            }
            "exit" => {
                log_event(&log_path, "exit");
                break;
            }
            _ => {}
        }
    }
}
"##;

fn mock_server_binary() -> PathBuf {
    static BIN: OnceLock<PathBuf> = OnceLock::new();
    BIN.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("hisyocode-mock-lsp-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("mock_lsp.rs");
        let bin_name = if cfg!(windows) { "mock_lsp.exe" } else { "mock_lsp" };
        let bin = dir.join(bin_name);
        std::fs::write(&src, MOCK_SERVER_SRC).unwrap();
        let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
        let status = crate::sys::cmd(rustc)
            .args(["--edition=2021", "-O"])
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .status()
            .expect("compile mock LSP server");
        assert!(status.success(), "mock LSP compilation failed");
        bin
    })
    .clone()
}

fn mock_spec(id: &str, bin: &Path, log: &Path, ext: &str) -> ServerSpec {
    // Wrap via a small helper or pass env through `servers.toml`/override?
    // Wait: our `SpawnSpec` uses the binary path directly; create a tiny wrapper on Unix
    // or use env vars? Let's write a tiny compiled wrapper? Even simpler:
    // accept env args in a per-test launcher? Wait: `mock_lsp` reads `HISYOCODE_MOCK_LOG`.
    let _ = log;
    ServerSpec {
        id: id.into(),
        display_name: id.into(),
        command: bin.to_string_lossy().into_owned(),
        args: Vec::new(),
        extensions: vec![ext.into()],
        language_ids: Default::default(),
        default_language_id: Some("rust".into()),
        root_markers: vec!["Cargo.toml".into()],
        initialization_options: None,
        install: InstallRecipe::SystemOnly,
    }
}

fn make_logged_mock_bin(dir: &Path, name: &str, log_file: &Path, encoding: &str) -> PathBuf {
    let base = mock_server_binary();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let wrapper = dir.join(name);
        std::fs::write(
            &wrapper,
            format!(
                "#!/bin/sh\nHISYOCODE_MOCK_LOG='{}' HISYOCODE_MOCK_ENCODING='{}' exec '{}'\n",
                log_file.display(),
                encoding,
                base.display()
            ),
        )
        .unwrap();
        let mut perms = std::fs::metadata(&wrapper).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&wrapper, perms).unwrap();
        wrapper
    }
    #[cfg(not(unix))]
    {
        let _ = (dir, name, log_file, encoding);
        base
    }
}

fn read_log(log_file: &Path) -> Vec<String> {
    std::fs::read_to_string(log_file)
        .unwrap_or_default()
        .lines()
        .map(str::to_owned)
        .collect()
}

fn wait_for_log(log_file: &Path, needle: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if read_log(log_file).iter().any(|l| l.contains(needle)) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    false
}

#[test]
fn catalog_presets_and_custom_toml_overrides() {
    let list = catalog::presets();
    for expected in [
        "rust-analyzer",
        "vtsls",
        "typescript-language-server",
        "gopls",
        "basedpyright-langserver",
        "pyright",
        "clangd",
        "zls",
        "sourcekit-lsp",
        "lua-language-server",
        "taplo",
        "vscode-json-language-server",
    ] {
        assert!(list.iter().any(|s| s.id == expected), "missing preset {expected}");
    }

    let global = r#"
[servers.rust-analyzer]
args = ["--log-file", "/tmp/ra.log"]

[servers.custom-ls]
display_name = "Custom LS"
command = "custom-ls"
args = ["--stdio"]
extensions = ["cu"]
language_id = "custom"
root_markers = ["custom.toml"]
"#;
    let project = r#"
[servers.custom-ls]
args = ["--stdio", "--project"]
"#;
    let merged = catalog::load_catalog_toml(Some(global), Some(project)).unwrap();
    let ra = merged.iter().find(|s| s.id == "rust-analyzer").unwrap();
    assert_eq!(ra.args, vec!["--log-file", "/tmp/ra.log"]);
    let custom = merged.iter().find(|s| s.id == "custom-ls").unwrap();
    assert_eq!(custom.args, vec!["--stdio", "--project"]);
    assert_eq!(
        catalog::language_id_for_path(Path::new("a.cu"), &merged).as_deref(),
        Some("custom")
    );
    assert_eq!(catalog::candidates_for_path(Path::new("a.rs"), &merged).len(), 1);
}

#[test]
fn manager_refuses_to_remove_non_managed_servers() {
    let home = tempfile::tempdir().unwrap();
    let err = manager::remove_managed_server("sourcekit-lsp", home.path(), &Location::Native)
        .unwrap_err();
    assert!(matches!(err, LspError::Unsupported(_)));
    let err = manager::remove_managed_server("gopls", home.path(), &Location::Native);
    assert!(err.is_ok(), "missing managed dir should be a no-op");
    // When managed dir exists without gopls binary, refuse rather than touching system PATH.
    std::fs::create_dir_all(manager::managed_dir(home.path()).join("bin")).unwrap();
    let err = manager::remove_managed_server("gopls", home.path(), &Location::Native).unwrap_err();
    assert!(matches!(err, LspError::Unsupported(_)));
}

#[cfg(unix)]
#[tokio::test]
async fn end_to_end_queries_utf16_progress_cancel_and_timeout() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("main.rs");
    // Byte offsets: "let " = 4, "🚀" = 4 (8), "名" = 3 (11), "前" = 3 (14)
    // UTF-16 units: "let " = 4, "🚀" = 2 (6), "名" = 1 (7), "前" = 1 (8)
    let source = "let 🚀名前 = 1;\nfn run() {}\n";
    std::fs::write(&file, source).unwrap();
    let log = tmp.path().join("mock.log");
    let wrapper = make_logged_mock_bin(tmp.path(), "mock-wrap", &log, "utf-16");

    let pool = LspPool::new(
        tmp.path().to_path_buf(),
        LspPoolConfig {
            start_mode: LspStartMode::OnDemand,
            idle_timeout: Duration::from_secs(60),
            max_running: 2,
            request_timeout: Duration::from_millis(250),
            disabled_servers: Vec::new(),
        },
    );
    pool.register_override(mock_spec("mock-rs", &wrapper, &log, "rs"));

    // 1. ensure_open + UTF-16 round-trip definition
    pool.ensure_open(&root, &Location::Native, "mock-rs", &file, source, "rust")
        .await
        .unwrap();
    let defs = pool
        .definition(&root, &Location::Native, "mock-rs", &file, 0, 14, None)
        .await
        .unwrap();
    assert_eq!(defs.len(), 1);
    assert_eq!(defs[0].path, file);
    assert_eq!(defs[0].character, 14);
    assert!(wait_for_log(&log, "definition:char=8", Duration::from_secs(2)));

    // 2. references / hover / documentSymbol / workspaceSymbol / type_definition / implementation
    let refs = pool
        .references(&root, &Location::Native, "mock-rs", &file, 0, 4, true, None)
        .await
        .unwrap();
    assert_eq!(refs.len(), 1);
    let hover = pool
        .hover(&root, &Location::Native, "mock-rs", &file, 0, 4, None)
        .await
        .unwrap()
        .unwrap();
    assert!(hover.markdown.contains("fn sample()"));
    let syms = pool
        .document_symbol(&root, &Location::Native, "mock-rs", &file, None)
        .await
        .unwrap();
    assert_eq!(syms.len(), 1);
    assert_eq!(syms[0].name, "Sample");
    assert_eq!(syms[0].children[0].name, "run");
    let ws = pool
        .workspace_symbol(&root, &Location::Native, "mock-rs", "Sample", None)
        .await
        .unwrap();
    assert_eq!(ws.len(), 1);
    assert!(!pool
        .type_definition(&root, &Location::Native, "mock-rs", &file, 0, 0, None)
        .await
        .unwrap()
        .is_empty());
    assert!(!pool
        .implementation(&root, &Location::Native, "mock-rs", &file, 0, 0, None)
        .await
        .unwrap()
        .is_empty());

    // 3. $/progress Indexing -> Ready
    pool.reload_open(
        &root,
        &Location::Native,
        "mock-rs",
        &file,
        "TRIGGER_PROGRESS\n",
        "rust",
    )
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let snaps = pool.status_for_project(&root, &Location::Native);
        if snaps
            .iter()
            .any(|s| s.state == ServerState::Indexing && s.progress_percent == Some(75))
        {
            break;
        }
        assert!(Instant::now() < deadline, "did not observe Indexing progress: {snaps:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    pool.reload_open(
        &root,
        &Location::Native,
        "mock-rs",
        &file,
        "FINISH_PROGRESS\n",
        "rust",
    )
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let snaps = pool.status_for_project(&root, &Location::Native);
        if snaps.iter().any(|s| s.state == ServerState::Ready && s.progress_percent.is_none()) {
            break;
        }
        assert!(Instant::now() < deadline, "did not return to Ready: {snaps:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 4. Explicit cancellation sends $/cancelRequest
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        c2.cancel();
    });
    let err = pool
        .hover(&root, &Location::Native, "mock-rs", &file, 99, 0, Some(cancel))
        .await
        .unwrap_err();
    assert_eq!(err, LspError::Cancelled);
    assert!(wait_for_log(&log, "cancel:", Duration::from_secs(2)));

    // 5. Timeout sends $/cancelRequest
    let before_cancels = read_log(&log).iter().filter(|l| l.starts_with("cancel:")).count();
    let err = pool
        .hover(&root, &Location::Native, "mock-rs", &file, 99, 0, None)
        .await
        .unwrap_err();
    assert_eq!(err, LspError::Timeout);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let count = read_log(&log).iter().filter(|l| l.starts_with("cancel:")).count();
        if count > before_cancels {
            break;
        }
        assert!(Instant::now() < deadline, "timeout did not send $/cancelRequest");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 6. RSS populated for running native server
    let snaps = pool.status_for_project(&root, &Location::Native);
    assert!(snaps[0].rss_bytes.is_some_and(|b| b > 0));
    assert_eq!(snaps[0].source_kind, ServerSourceKind::SystemPath);

    // 7. Grep fallback finds symbols when server isn't used
    let hits = fallback_symbol_search(&root, "名前", &Location::Native);
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].path, file);
    assert_eq!(hits[0].line, 0);

    pool.shutdown_all().await;
    assert!(wait_for_log(&log, "shutdown", Duration::from_secs(2)));
    assert!(wait_for_log(&log, "exit", Duration::from_secs(2)));
}

#[cfg(unix)]
#[tokio::test]
async fn pool_idle_timeout_lru_eviction_and_file_reload() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("main.rs");
    std::fs::write(&file, "fn one() {}\n").unwrap();
    let log_a = tmp.path().join("a.log");
    let log_b = tmp.path().join("b.log");
    let bin_a = make_logged_mock_bin(tmp.path(), "mock-a", &log_a, "utf-8");
    let bin_b = make_logged_mock_bin(tmp.path(), "mock-b", &log_b, "utf-8");

    // Test LRU eviction (max_running = 1).
    let pool = LspPool::new(
        tmp.path().to_path_buf(),
        LspPoolConfig {
            start_mode: LspStartMode::OnDemand,
            idle_timeout: Duration::from_millis(400),
            max_running: 1,
            request_timeout: Duration::from_secs(2),
            disabled_servers: Vec::new(),
        },
    );
    pool.register_override(mock_spec("srv-a", &bin_a, &log_a, "rs"));
    pool.register_override(mock_spec("srv-b", &bin_b, &log_b, "rs"));

    pool.ensure_open(&root, &Location::Native, "srv-a", &file, "fn one() {}\n", "rust")
        .await
        .unwrap();
    assert!(wait_for_log(&log_a, "didOpen:v1", Duration::from_secs(2)));

    // File mtime change reloads open document with didClose + didOpen v2.
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&file, "fn one_updated() {}\n").unwrap();
    let reloaded = pool.refresh_open_files_mtime().await.unwrap();
    assert_eq!(reloaded, 1);
    assert!(wait_for_log(&log_a, "didClose", Duration::from_secs(2)));
    assert!(wait_for_log(&log_a, "didOpen:v2", Duration::from_secs(2)));
    assert!(wait_for_log(&log_a, "didChangeWatchedFiles", Duration::from_secs(2)));

    // Starting srv-b evicts srv-a due to max_running = 1.
    pool.control(root.clone(), Location::Native, "srv-b".into(), ServerAction::Start)
        .await
        .unwrap();
    let snaps = pool.status_for_project(&root, &Location::Native);
    assert_eq!(
        snaps.iter().find(|s| s.server_id == "srv-a").unwrap().state,
        ServerState::Stopped
    );
    assert_eq!(
        snaps.iter().find(|s| s.server_id == "srv-b").unwrap().state,
        ServerState::Ready
    );

    // Idle timeout stops srv-b automatically.
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let snaps = pool.status_for_project(&root, &Location::Native);
        if snaps.iter().find(|s| s.server_id == "srv-b").is_some_and(|s| s.state == ServerState::Stopped) {
            break;
        }
        assert!(Instant::now() < deadline, "idle server did not stop: {snaps:?}");
        tokio::time::sleep(Duration::from_millis(40)).await;
    }

    // Manual mode refuses implicit start on query.
    pool.update_config(LspPoolConfig {
        start_mode: LspStartMode::Manual,
        idle_timeout: Duration::from_secs(60),
        max_running: 3,
        request_timeout: Duration::from_secs(2),
        disabled_servers: Vec::new(),
    });
    let err = pool
        .hover(&root, &Location::Native, "srv-a", &file, 0, 0, None)
        .await
        .unwrap_err();
    assert!(matches!(err, LspError::NotRunning(_)));
}
