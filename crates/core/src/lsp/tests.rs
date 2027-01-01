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
            ..Default::default()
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

    // 6. RSS omitted on lightweight snapshot, populated via status_for_project_with_rss
    let snaps = pool.status_for_project(&root, &Location::Native);
    assert_eq!(snaps[0].rss_bytes, None);
    let snaps = pool.status_for_project_with_rss(&root, &Location::Native);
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
            ..Default::default()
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
        ..Default::default()
    });
    let err = pool
        .hover(&root, &Location::Native, "srv-a", &file, 0, 0, None)
        .await
        .unwrap_err();
    assert!(matches!(err, LspError::NotRunning(_)));
}

#[test]
fn project_command_approval_and_append_custom_server_to_toml() {
    use std::collections::BTreeMap;

    let home = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let cfg_dir = project.path().join(".hisyocode");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let project_toml = cfg_dir.join("lsp.toml");

    // Only initialization_options (no command) requires no approval.
    std::fs::write(
        &project_toml,
        r#"
[servers.rust-analyzer]
initialization_options = { checkOnSave = false }
"#,
    )
    .unwrap();
    let ra = catalog::presets()
        .into_iter()
        .find(|s| s.id == "rust-analyzer")
        .unwrap();
    let mut approved = BTreeMap::new();
    assert!(!catalog::project_command_requires_approval(
        project.path(),
        &ra,
        &approved
    ));

    // Specifying custom command requires approval until approved map includes its key.
    std::fs::write(
        &project_toml,
        r#"
[servers.custom-ls]
display_name = "Custom LS"
command = "./scripts/custom-ls"
args = ["--stdio"]
extensions = ["cu"]
"#,
    )
    .unwrap();
    let specs = catalog::load_catalog(home.path(), Some(project.path()));
    let custom = specs.iter().find(|s| s.id == "custom-ls").unwrap();
    assert!(catalog::project_command_requires_approval(
        project.path(),
        custom,
        &approved
    ));
    approved.insert(
        project.path().to_string_lossy().into_owned(),
        vec![catalog::project_command_approval_key(
            "custom-ls",
            "./scripts/custom-ls",
        )],
    );
    assert!(!catalog::project_command_requires_approval(
        project.path(),
        custom,
        &approved
    ));

    // append_custom_server_to_toml preserves comments, creates valid TOML, and rejects duplicate.
    let servers_toml = manager::ensure_servers_toml_template(home.path()).unwrap();
    let new_spec = ServerSpec {
        id: "demo-ls".into(),
        display_name: "Demo LS".into(),
        command: "demo-ls".into(),
        args: vec!["--stdio".into()],
        extensions: vec!["demo".into()],
        language_ids: Default::default(),
        default_language_id: Some("demo".into()),
        root_markers: vec!["demo.toml".into()],
        initialization_options: Some(serde_json::json!({ "strict": true })),
        install: InstallRecipe::SystemOnly,
    };
    catalog::append_custom_server_to_toml(&servers_toml, &new_spec).unwrap();
    let content = std::fs::read_to_string(&servers_toml).unwrap();
    assert!(content.contains("# hisyocode カスタム LSP 設定"));
    let reloaded = catalog::load_catalog(home.path(), None);
    let demo = reloaded.iter().find(|s| s.id == "demo-ls").unwrap();
    assert_eq!(demo.command, "demo-ls");
    assert_eq!(demo.args, vec!["--stdio"]);
    assert_eq!(demo.default_language_id.as_deref(), Some("demo"));
    assert!(catalog::append_custom_server_to_toml(&servers_toml, &new_spec).is_err());

    // rust-analyzer preset uses direct GitHub Release by default.
    assert!(matches!(
        ra.install,
        InstallRecipe::GitHubRelease { ref repo, .. } if repo == "rust-lang/rust-analyzer"
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn multi_root_resolution_uses_nearest_subcrate_marker_and_project_controls() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("monorepo");
    let sub_a = workspace.join("crates/alpha");
    let sub_b = workspace.join("crates/beta");
    std::fs::create_dir_all(sub_a.join("src")).unwrap();
    std::fs::create_dir_all(sub_b.join("src")).unwrap();
    std::fs::write(workspace.join("Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(sub_a.join("Cargo.toml"), "[package]\nname = \"alpha\"\n").unwrap();
    std::fs::write(sub_b.join("Cargo.toml"), "[package]\nname = \"beta\"\n").unwrap();
    let file_a = sub_a.join("src/lib.rs");
    let file_b = sub_b.join("src/lib.rs");
    let file_plain = workspace.join("notes/main.rs");
    std::fs::create_dir_all(file_plain.parent().unwrap()).unwrap();
    std::fs::write(&file_a, "pub fn a() {}\n").unwrap();
    std::fs::write(&file_b, "pub fn b() {}\n").unwrap();
    std::fs::write(&file_plain, "pub fn w() {}\n").unwrap();

    let markers = vec!["Cargo.toml".to_owned()];
    assert_eq!(catalog::resolve_project_root(&file_a, &workspace, &markers), sub_a);
    assert_eq!(catalog::resolve_project_root(&file_b, &workspace, &markers), sub_b);
    assert_eq!(
        catalog::resolve_project_root(&file_plain, &workspace, &markers),
        workspace
    );

    let log = tmp.path().join("multi.log");
    let wrapper = make_logged_mock_bin(tmp.path(), "mock-multi", &log, "utf-16");
    let pool = LspPool::new(
        tmp.path().to_path_buf(),
        LspPoolConfig {
            idle_timeout: Duration::from_secs(60),
            max_running: 4,
            request_timeout: Duration::from_secs(2),
            ..Default::default()
        },
    );
    pool.register_override(mock_spec("mock-rs", &wrapper, &log, "rs"));

    pool.ensure_open(&workspace, &Location::Native, "mock-rs", &file_a, "pub fn a() {}\n", "rust")
        .await
        .unwrap();
    pool.ensure_open(&workspace, &Location::Native, "mock-rs", &file_b, "pub fn b() {}\n", "rust")
        .await
        .unwrap();
    let snaps = pool.status_for_project(&workspace, &Location::Native);
    assert_eq!(snaps.len(), 2);
    assert!(snaps.iter().any(|s| s.root == sub_a));
    assert!(snaps.iter().any(|s| s.root == sub_b));

    // Per-project disable blocks starting for that project only.
    let mut cfg = LspPoolConfig {
        idle_timeout: Duration::from_secs(60),
        max_running: 4,
        request_timeout: Duration::from_secs(2),
        ..Default::default()
    };
    cfg.disabled_project_servers
        .insert(sub_a.to_string_lossy().into_owned(), vec!["mock-rs".into()]);
    pool.update_config(cfg);
    let err = pool
        .hover(&workspace, &Location::Native, "mock-rs", &file_a, 0, 0, None)
        .await
        .unwrap_err();
    assert!(matches!(err, LspError::Disabled(_)));
    assert!(pool
        .hover(&workspace, &Location::Native, "mock-rs", &file_b, 0, 0, None)
        .await
        .is_ok());

    // Unapproved project custom command returns ApprovalRequired.
    let custom_proj = tmp.path().join("custom-proj");
    std::fs::create_dir_all(custom_proj.join(".hisyocode")).unwrap();
    std::fs::write(
        custom_proj.join(".hisyocode/lsp.toml"),
        format!(
            "[servers.proj-cmd]\ncommand = \"{}\"\nextensions = [\"rs\"]\n",
            wrapper.display()
        ),
    )
    .unwrap();
    let err = pool
        .control(
            custom_proj.clone(),
            Location::Native,
            "proj-cmd".into(),
            ServerAction::Start,
        )
        .await
        .unwrap_err();
    assert!(matches!(err, LspError::ApprovalRequired { .. }));
    let custom_snaps = pool.status_for_project(&custom_proj, &Location::Native);
    assert!(custom_snaps.iter().any(|s| s.project_command_unapproved));

    // stop_all stops every running server across subcrates and keeps pool usable.
    pool.stop_all().await;
    let snaps = pool.status_for_project(&workspace, &Location::Native);
    assert!(snaps.iter().all(|s| s.state == ServerState::Stopped));
}

#[cfg(unix)]
#[tokio::test]
async fn crash_loop_suppresses_auto_restart_after_three_crashes_and_manual_restart_resets() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let counter_file = tmp.path().join("starts.log");
    let flag_file = tmp.path().join("should_crash");
    std::fs::write(&flag_file, "1").unwrap();

    // Shell launcher that logs every start and exits immediately while `should_crash` exists.
    let base = mock_server_binary();
    let flaky = tmp.path().join("flaky-ls");
    std::fs::write(
        &flaky,
        format!(
            "#!/bin/sh\necho start >> '{}'\nif [ -f '{}' ]; then\n  exit 1\nfi\nexec '{}'\n",
            counter_file.display(),
            flag_file.display(),
            base.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&flaky).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&flaky, perms.clone()).unwrap();

    let pool = LspPool::new(
        tmp.path().to_path_buf(),
        LspPoolConfig {
            idle_timeout: Duration::from_secs(60),
            max_running: 2,
            request_timeout: Duration::from_secs(2),
            ..Default::default()
        },
    );
    pool.set_test_hooks(Some([Duration::from_millis(40), Duration::from_millis(60)]), None)
        .await;
    pool.register_override(mock_spec("flaky", &flaky, &counter_file, "rs"));

    // Start #1 fails during initialize -> triggers loop? Manually drive via start if exits immediately.
    // To observe auto-restart cleanly, make mock exit *after* initialize on first 3 runs.
    let crash_after_init = tmp.path().join("crash-after-init");
    let wrapper = tmp.path().join("flaky-after-init");
    std::fs::write(
        &wrapper,
        format!(
            "#!/bin/sh\necho start >> '{}'\nif [ -f '{}' ]; then\n  (\n    sleep 0.05\n    kill -TERM $$\n  ) &\nfi\nexec '{}'\n",
            counter_file.display(),
            crash_after_init.display(),
            base.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&wrapper, perms).unwrap();
    std::fs::write(&crash_after_init, "1").unwrap();
    pool.register_override(mock_spec("flaky2", &wrapper, &counter_file, "rs"));

    pool.control(root.clone(), Location::Native, "flaky2".into(), ServerAction::Start)
        .await
        .unwrap();

    // Wait until 3 crashes happen and auto-restart stops.
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        let snaps = pool.status_for_project(&root, &Location::Native);
        if snaps.iter().any(|s| {
            s.server_id == "flaky2"
                && s.state == ServerState::Failed
                && s.last_error
                    .as_deref()
                    .is_some_and(|m| m.contains("繰り返し終了"))
        }) {
            break;
        }
        assert!(Instant::now() < deadline, "crash loop did not suppress: {snaps:?}");
        tokio::time::sleep(Duration::from_millis(30)).await;
    }

    let starts_after_suppress = read_log(&counter_file).len();
    assert_eq!(starts_after_suppress, 3);
    // Wait a bit more to verify no 4th auto-restart occurs.
    tokio::time::sleep(Duration::from_millis(250)).await;
    assert_eq!(read_log(&counter_file).len(), 3);

    // Manual Restart clears the crash counter and succeeds once the server stops crashing.
    std::fs::remove_file(&crash_after_init).unwrap();
    pool.control(root.clone(), Location::Native, "flaky2".into(), ServerAction::Restart)
        .await
        .unwrap();
    let snaps = pool.status_for_project(&root, &Location::Native);
    assert_eq!(
        snaps.iter().find(|s| s.server_id == "flaky2").unwrap().state,
        ServerState::Ready
    );
    assert_eq!(read_log(&counter_file).len(), 4);

    pool.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn auto_install_queue_serializes_caches_failures_and_guards_official_presets() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    // Only this test needs zls and taplo absent. Other tests run rustc and git concurrently.
    const CHILD: &str = "HISYOCODE_TEST_LSP_EMPTY_PATH";
    if std::env::var_os(CHILD).is_none() {
        let name = concat!(module_path!(), "::auto_install_queue_serializes_caches_failures_and_guards_official_presets")
            .trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"));
        let output = crate::sys::cmd(std::env::current_exe().unwrap())
            .args(["--exact", name])
            .env(CHILD, "1")
            .env("PATH", "")
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success() && stdout.contains("1 passed"), "{stdout}\n{}", String::from_utf8_lossy(&output.stderr));
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let root = tempfile::tempdir().unwrap();
    let file = root.path().join("main.zig");
    std::fs::write(&file, "pub fn main() void {}\n").unwrap();

    let active = Arc::new(AtomicUsize::new(0));
    let max_concurrent = Arc::new(AtomicUsize::new(0));
    let calls = Arc::new(Mutex::new(Vec::<String>::new()));

    let active_c = Arc::clone(&active);
    let max_c = Arc::clone(&max_concurrent);
    let calls_c = Arc::clone(&calls);
    let installer: super::pool::TestInstallerFn = Arc::new(
        move |server_id, _home, _loc, _update, prog_tx, cancel| {
            let cur = active_c.fetch_add(1, Ordering::SeqCst) + 1;
            max_c.fetch_max(cur, Ordering::SeqCst);
            calls_c.lock().unwrap().push(server_id.to_owned());
            if let Some(tx) = prog_tx {
                let _ = tx.try_send(manager::InstallProgress {
                    server_id: server_id.to_owned(),
                    stage: manager::InstallStage::Downloading,
                    percent: Some(50),
                    message: Some("downloading".into()),
                });
            }
            for _ in 0..8 {
                if cancel.is_some_and(CancelToken::is_cancelled) {
                    active_c.fetch_sub(1, Ordering::SeqCst);
                    return Err(LspError::Cancelled);
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            active_c.fetch_sub(1, Ordering::SeqCst);
            if server_id == "zls" {
                Err(LspError::Spawn("offline".into()))
            } else {
                Err(LspError::Spawn("go が必要".into()))
            }
        },
    );

    let pool = LspPool::new(
        home.path().to_path_buf(),
        LspPoolConfig {
            auto_install: true,
            idle_timeout: Duration::from_secs(60),
            max_running: 2,
            request_timeout: Duration::from_secs(2),
            ..Default::default()
        },
    );
    pool.set_test_hooks(None, Some(installer)).await;

    // Official presets enqueue serially and return Installing immediately.
    let e1 = pool
        .hover(root.path(), &Location::Native, "zls", &file, 0, 0, None)
        .await
        .unwrap_err();
    let e2 = pool
        .hover(root.path(), &Location::Native, "taplo", &file, 0, 0, None)
        .await
        .unwrap_err();
    assert!(matches!(e1, LspError::Installing(ref id) if id == "zls"));
    assert!(matches!(e2, LspError::Installing(ref id) if id == "taplo"));

    // Custom project command must NOT trigger auto-install.
    let proj_custom = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(proj_custom.path().join(".hisyocode")).unwrap();
    std::fs::write(
        proj_custom.path().join(".hisyocode/lsp.toml"),
        "[servers.custom-ls]\ncommand = \"missing-custom-ls\"\nextensions = [\"cu\"]\n",
    )
    .unwrap();
    let e_custom = pool
        .control(
            proj_custom.path().to_path_buf(),
            Location::Native,
            "custom-ls".into(),
            ServerAction::Start,
        )
        .await
        .unwrap_err();
    assert!(matches!(e_custom, LspError::ApprovalRequired { .. }));

    // Wait for both queued installs to finish.
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if pool.failed_install_reason(&Location::Native, "zls").is_some()
            && pool.failed_install_reason(&Location::Native, "taplo").is_some()
        {
            break;
        }
        assert!(Instant::now() < deadline, "installs did not finish");
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    assert_eq!(max_concurrent.load(Ordering::SeqCst), 1, "queue must be strictly serial");
    assert_eq!(*calls.lock().unwrap(), vec!["zls", "taplo"]);
    assert!(
        pool.failed_install_reason(&Location::Native, "taplo")
            .unwrap()
            .contains("go が必要")
    );

    // Failure cache suppresses automatic retry within the same session.
    let e_cached = pool
        .hover(root.path(), &Location::Native, "zls", &file, 0, 0, None)
        .await
        .unwrap_err();
    assert!(matches!(e_cached, LspError::NotFound(_)));
    assert_eq!(calls.lock().unwrap().len(), 2);

    // Manual clear allows retry.
    pool.clear_install_failure(&Location::Native, "zls");
    let e_retry = pool
        .hover(root.path(), &Location::Native, "zls", &file, 0, 0, None)
        .await
        .unwrap_err();
    assert!(matches!(e_retry, LspError::Installing(ref id) if id == "zls"));

    // Cancel running install before it completes.
    pool.cancel_install(&Location::Native, "zls");
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if pool.failed_install_reason(&Location::Native, "zls").is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "cancel did not settle");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    pool.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn hot_swap_update_restarts_running_server_and_restores_open_documents() {
    use std::os::unix::fs::PermissionsExt;
    use std::sync::Arc;

    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let root = tmp.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("main.rs");
    std::fs::write(&file, "fn hot() {}\n").unwrap();

    let log = tmp.path().join("hotswap.log");
    let managed_bin = manager::managed_dir(&home).join("bin/swap-ls");
    std::fs::create_dir_all(managed_bin.parent().unwrap()).unwrap();
    let base = mock_server_binary();
    std::fs::write(
        &managed_bin,
        format!(
            "#!/bin/sh\necho version:v1 >> '{}'\nHISYOCODE_MOCK_LOG='{}' exec '{}'\n",
            log.display(),
            log.display(),
            base.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&managed_bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&managed_bin, perms.clone()).unwrap();

    let log_for_hook = log.clone();
    let base_for_hook = base.clone();
    let managed_for_hook = managed_bin.clone();
    let updater: super::pool::TestInstallerFn = Arc::new(
        move |server_id, _home, _loc, is_update, prog_tx, _cancel| {
            assert!(is_update);
            assert_eq!(server_id, "swap-ls");
            // Verify previous process already logged shutdown before binary replacement.
            assert!(
                read_log(&log_for_hook).iter().any(|l| l == "shutdown"),
                "server must be shut down before update runs"
            );
            if let Some(tx) = prog_tx {
                let _ = tx.try_send(manager::InstallProgress {
                    server_id: server_id.to_owned(),
                    stage: manager::InstallStage::Installing,
                    percent: Some(90),
                    message: Some("swapping".into()),
                });
            }
            std::fs::write(
                &managed_for_hook,
                format!(
                    "#!/bin/sh\necho version:v2 >> '{}'\nHISYOCODE_MOCK_LOG='{}' exec '{}'\n",
                    log_for_hook.display(),
                    log_for_hook.display(),
                    base_for_hook.display()
                ),
            )
            .unwrap();
            let mut p = std::fs::metadata(&managed_for_hook).unwrap().permissions();
            p.set_mode(0o755);
            std::fs::set_permissions(&managed_for_hook, p).unwrap();
            Ok(managed_for_hook.clone())
        },
    );

    let pool = LspPool::new(
        home,
        LspPoolConfig {
            idle_timeout: Duration::from_secs(60),
            max_running: 2,
            request_timeout: Duration::from_secs(2),
            ..Default::default()
        },
    );
    pool.set_test_hooks(None, Some(updater)).await;
    pool.register_override(mock_spec("swap-ls", &managed_bin, &log, "rs"));

    pool.ensure_open(&root, &Location::Native, "swap-ls", &file, "fn hot() {}\n", "rust")
        .await
        .unwrap();
    assert!(wait_for_log(&log, "version:v1", Duration::from_secs(2)));
    assert!(wait_for_log(&log, "didOpen:v1", Duration::from_secs(2)));

    let (prog_tx, prog_rx) = async_channel::unbounded();
    let updated_path = pool
        .hot_swap_update(Location::Native, "swap-ls".into(), Some(prog_tx), None)
        .await
        .unwrap();
    assert_eq!(updated_path, managed_bin);
    assert!(prog_rx.try_recv().is_ok());

    assert!(wait_for_log(&log, "version:v2", Duration::from_secs(2)));
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut restored = false;
    while Instant::now() < deadline {
        let events = read_log(&log);
        if let Some(v2_idx) = events.iter().position(|l| l == "version:v2") {
            if events[v2_idx..].iter().any(|l| l == "didOpen:v1") {
                restored = true;
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        restored,
        "didOpen must be restored after hot-swap restart: {:?}",
        read_log(&log)
    );
    let snaps = pool.status_for_project(&root, &Location::Native);
    assert_eq!(snaps[0].state, ServerState::Ready);

    pool.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn monorepo_control_stop_and_restart_from_workspace_root_manage_subcrate_servers() {
    let tmp = tempfile::tempdir().unwrap();
    let workspace = tmp.path().join("monorepo");
    let sub_a = workspace.join("crates/alpha");
    std::fs::create_dir_all(sub_a.join("src")).unwrap();
    std::fs::write(workspace.join("Cargo.toml"), "[workspace]\n").unwrap();
    std::fs::write(sub_a.join("Cargo.toml"), "[package]\nname = \"alpha\"\n").unwrap();
    let file_a = sub_a.join("src/lib.rs");
    std::fs::write(&file_a, "pub fn alpha_fn() {}\n").unwrap();

    let log = tmp.path().join("mono_ctrl.log");
    let wrapper = make_logged_mock_bin(tmp.path(), "mock-mono", &log, "utf-16");
    let pool = LspPool::new(
        tmp.path().to_path_buf(),
        LspPoolConfig {
            idle_timeout: Duration::from_secs(60),
            max_running: 4,
            request_timeout: Duration::from_secs(2),
            ..Default::default()
        },
    );
    pool.register_override(mock_spec("mock-rs", &wrapper, &log, "rs"));

    pool.ensure_open(
        &workspace,
        &Location::Native,
        "mock-rs",
        &file_a,
        "pub fn alpha_fn() {}\n",
        "rust",
    )
    .await
    .unwrap();
    assert!(wait_for_log(&log, "didOpen:", Duration::from_secs(2)));
    let snaps = pool.status_for_project(&workspace, &Location::Native);
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].root, sub_a);
    assert_eq!(snaps[0].state, ServerState::Ready);

    // Control Stop using parent workspace_root must stop the subcrate instance.
    pool.control(
        workspace.clone(),
        Location::Native,
        "mock-rs".into(),
        ServerAction::Stop,
    )
    .await
    .unwrap();
    let snaps = pool.status_for_project(&workspace, &Location::Native);
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].root, sub_a);
    assert_eq!(snaps[0].state, ServerState::Stopped);

    // Restart from subcrate to re-open, then Restart from workspace_root and confirm didOpen restore.
    pool.ensure_open(
        &workspace,
        &Location::Native,
        "mock-rs",
        &file_a,
        "pub fn alpha_fn() {}\n",
        "rust",
    )
    .await
    .unwrap();
    let before_opens = read_log(&log)
        .iter()
        .filter(|l| l.starts_with("didOpen:"))
        .count();
    pool.control(
        workspace.clone(),
        Location::Native,
        "mock-rs".into(),
        ServerAction::Restart,
    )
    .await
    .unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut reopened = false;
    while Instant::now() < deadline {
        let count = read_log(&log)
            .iter()
            .filter(|l| l.starts_with("didOpen:"))
            .count();
        if count > before_opens {
            reopened = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        reopened,
        "workspace_root Restart must restart subcrate server and restore didOpen: {:?}",
        read_log(&log)
    );
    let snaps = pool.status_for_project(&workspace, &Location::Native);
    assert_eq!(snaps.len(), 1);
    assert_eq!(snaps[0].root, sub_a);
    assert_eq!(snaps[0].state, ServerState::Ready);

    pool.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn status_for_project_skips_rss_and_with_rss_populates_it() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("main.rs");
    std::fs::write(&file, "fn main() {}\n").unwrap();

    let log = tmp.path().join("rss.log");
    let wrapper = make_logged_mock_bin(tmp.path(), "mock-rss", &log, "utf-16");
    let pool = LspPool::new(
        tmp.path().to_path_buf(),
        LspPoolConfig {
            idle_timeout: Duration::from_secs(60),
            max_running: 2,
            request_timeout: Duration::from_secs(2),
            ..Default::default()
        },
    );
    pool.register_override(mock_spec("mock-rs", &wrapper, &log, "rs"));
    pool.ensure_open(&root, &Location::Native, "mock-rs", &file, "fn main() {}\n", "rust")
        .await
        .unwrap();

    let without_rss = pool.status_for_project(&root, &Location::Native);
    assert_eq!(without_rss.len(), 1);
    assert_eq!(without_rss[0].rss_bytes, None);

    let with_rss = pool.status_for_project_with_rss(&root, &Location::Native);
    assert_eq!(with_rss.len(), 1);
    assert!(
        with_rss[0].rss_bytes.is_some_and(|b| b > 0),
        "expected Some(>0) rss_bytes, got {:?}",
        with_rss[0].rss_bytes
    );

    pool.stop_all().await;
}

#[cfg(unix)]
#[test]
fn remove_managed_server_rejects_uv_bin_symlink_outside_managed_dir() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("home");
    let outside = tmp.path().join("victim");
    std::fs::write(&outside, "keep me").unwrap();
    let uv_bin = manager::managed_dir(&home).join("uv").join("bin");
    std::fs::create_dir_all(&uv_bin).unwrap();
    let link = uv_bin.join("pyright-langserver");
    std::os::unix::fs::symlink(&outside, &link).unwrap();

    let _ = manager::remove_managed_server("pyright", &home, &Location::Native);
    assert!(outside.exists(), "outside target must not be deleted");
    assert!(link.exists(), "symlink pointing outside managed dir must not be removed");
}

#[cfg(unix)]
#[test]
fn non_tokio_thread_block_on_hover_and_definition_does_not_panic() {
    use std::future::Future;
    use std::pin::pin;
    use std::sync::Arc;
    use std::task::{Context, Poll, Wake, Waker};

    struct ParkWake(std::thread::Thread);
    impl Wake for ParkWake {
        fn wake(self: Arc<Self>) { self.0.unpark(); }
        fn wake_by_ref(self: &Arc<Self>) { self.0.unpark(); }
    }
    fn bare_block_on<F: Future>(fut: F) -> F::Output {
        let waker = Waker::from(Arc::new(ParkWake(std::thread::current())));
        let mut cx = Context::from_waker(&waker);
        let mut fut = pin!(fut);
        loop {
            match fut.as_mut().poll(&mut cx) {
                Poll::Ready(out) => return out,
                Poll::Pending => std::thread::park(),
            }
        }
    }

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("main.rs");
    let src = "fn sample() {}\n";
    std::fs::write(&file, src).unwrap();
    let log = tmp.path().join("non_tokio.log");
    let wrapper = make_logged_mock_bin(tmp.path(), "mock-nt", &log, "utf-16");

    let pool = LspPool::new(
        tmp.path().to_path_buf(),
        LspPoolConfig {
            idle_timeout: Duration::from_secs(60),
            max_running: 2,
            request_timeout: Duration::from_secs(2),
            ..Default::default()
        },
    );
    pool.register_override(mock_spec("mock-rs", &wrapper, &log, "rs"));

    // Run on a brand-new OS thread with no Tokio runtime context (reproduces C-1).
    let pool_t = pool.clone();
    let root_t = root.clone();
    let file_t = file.clone();
    std::thread::spawn(move || {
        assert!(tokio::runtime::Handle::try_current().is_err());
        bare_block_on(pool_t.ensure_open(&root_t, &Location::Native, "mock-rs", &file_t, src, "rust"))
            .unwrap();
        assert!(pool_t.is_document_open(&root_t, &Location::Native, "mock-rs", &file_t));
        let hover = bare_block_on(pool_t.hover(&root_t, &Location::Native, "mock-rs", &file_t, 0, 4, None))
            .unwrap()
            .unwrap();
        assert!(hover.markdown.contains("fn sample()"));
        let defs = bare_block_on(pool_t.definition(&root_t, &Location::Native, "mock-rs", &file_t, 0, 4, None))
            .unwrap();
        assert_eq!(defs.len(), 1);
    })
    .join()
    .expect("non-Tokio thread must not panic");

    bare_block_on(pool.shutdown_all());
}

#[cfg(unix)]
#[tokio::test]
async fn slow_starting_server_does_not_block_ready_server_and_acquire_cancels() {
    use std::os::unix::fs::PermissionsExt;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let rs_file = root.join("main.rs");
    let py_file = root.join("main.py");
    std::fs::write(&rs_file, "fn fast() {}\n").unwrap();
    std::fs::write(&py_file, "def slow(): pass\n").unwrap();

    let log_fast = tmp.path().join("fast.log");
    let log_slow = tmp.path().join("slow.log");
    let fast_bin = make_logged_mock_bin(tmp.path(), "mock-fast", &log_fast, "utf-16");
    let base = mock_server_binary();
    let slow_bin = tmp.path().join("mock-slow");
    std::fs::write(
        &slow_bin,
        format!(
            "#!/bin/sh\nsleep 1.5\nHISYOCODE_MOCK_LOG='{}' exec '{}'\n",
            log_slow.display(),
            base.display()
        ),
    )
    .unwrap();
    let mut perms = std::fs::metadata(&slow_bin).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&slow_bin, perms).unwrap();

    let pool = LspPool::new(
        tmp.path().to_path_buf(),
        LspPoolConfig {
            idle_timeout: Duration::from_secs(60),
            max_running: 4,
            request_timeout: Duration::from_secs(5),
            ..Default::default()
        },
    );
    pool.register_override(mock_spec("fast-rs", &fast_bin, &log_fast, "rs"));
    pool.register_override(mock_spec("slow-py", &slow_bin, &log_slow, "py"));

    let gen_before = pool.status_generation();
    pool.ensure_open(&root, &Location::Native, "fast-rs", &rs_file, "fn fast() {}\n", "rust")
        .await
        .unwrap();
    let gen_after = pool.status_generation();
    assert!(gen_after > gen_before, "status_generation must increment on status change");

    // Start slow-py in the background (blocks 1.5s before answering initialize).
    let cancel = CancelToken::new();
    let c2 = cancel.clone();
    let pool_slow = pool.clone();
    let root_slow = root.clone();
    let py_slow = py_file.clone();
    let slow_task = tokio::spawn(async move {
        pool_slow
            .hover(&root_slow, &Location::Native, "slow-py", &py_slow, 0, 0, Some(c2))
            .await
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    // Fast already-Ready server must respond immediately without waiting for slow-py startup.
    let started = Instant::now();
    let hover = pool
        .hover(&root, &Location::Native, "fast-rs", &rs_file, 0, 4, None)
        .await
        .unwrap()
        .unwrap();
    assert!(hover.markdown.contains("fn sample()"));
    assert!(
        started.elapsed() < Duration::from_millis(300),
        "ready server was blocked by slow startup: {:?}",
        started.elapsed()
    );

    // Cancelling slow-py acquire_client returns Cancelled promptly.
    let cancel_at = Instant::now();
    cancel.cancel();
    let err = slow_task.await.unwrap().unwrap_err();
    assert_eq!(err, LspError::Cancelled);
    assert!(cancel_at.elapsed() < Duration::from_millis(400));

    pool.stop_all().await;
}

#[cfg(unix)]
#[tokio::test]
async fn client_ensure_open_lru_cap_evicts_oldest_and_preserves_mtime_on_duplicate() {
    use super::client::{ClientStartArgs, LspClient};
    use super::transport::SpawnSpec;

    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let log = tmp.path().join("lru.log");
    let wrapper = make_logged_mock_bin(tmp.path(), "mock-lru", &log, "utf-16");

    let client = LspClient::start(ClientStartArgs {
        server_id: "lru-rs".into(),
        display_name: "lru-rs".into(),
        root: root.clone(),
        location: Location::Native,
        resolved_path: Some(wrapper.clone()),
        source_kind: ServerSourceKind::SystemPath,
        spawn: SpawnSpec {
            program: wrapper.to_string_lossy().into_owned(),
            args: Vec::new(),
            cwd: root.clone(),
            location: Location::Native,
            env: Vec::new(),
        },
        initialization_options: None,
        request_timeout: Duration::from_secs(2),
    })
    .await
    .unwrap();

    // Open 32 docs, touch doc 0 via ensure_open (returns Ok(false)), then open doc 32 -> evicts doc 1!
    let mut paths = Vec::new();
    for i in 0..33 {
        let p = root.join(format!("f{i}.rs"));
        std::fs::write(&p, format!("fn f{i}() {{}}\n")).unwrap();
        paths.push(p);
    }
    for (i, p) in paths.iter().take(32).enumerate() {
        let opened = client
            .ensure_open(p, &format!("fn f{i}() {{}}\n"), "rust")
            .unwrap();
        assert!(opened, "first open for f{i} must return true");
    }
    // Duplicate ensure_open returns Ok(false) and refreshes LRU order for f0.
    assert!(!client.ensure_open(&paths[0], "STALE", "rust").unwrap());

    // Opening the 33rd document must evict f1 (oldest), keeping f0.
    assert!(client.ensure_open(&paths[32], "fn f32() {}\n", "rust").unwrap());
    assert!(client.is_open(&paths[0]), "touched f0 must remain open");
    assert!(!client.is_open(&paths[1]), "oldest f1 must be evicted");
    assert!(client.is_open(&paths[32]));
    let deadline = Instant::now() + Duration::from_secs(2);
    while !read_log(&log).iter().any(|l| l.contains("didClose")) {
        assert!(Instant::now() < deadline, "eviction did not send didClose");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // Dropping an in-flight slow hover future sends $/cancelRequest via PendingGuard.
    let before_cancels = read_log(&log).iter().filter(|l| l.starts_with("cancel:")).count();
    {
        use std::future::Future;
        let mut fut = Box::pin(client.hover(&paths[0], 99, 0, None));
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        // Drop `fut` here without completing or using a CancelToken.
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        let count = read_log(&log).iter().filter(|l| l.starts_with("cancel:")).count();
        if count > before_cancels {
            break;
        }
        assert!(Instant::now() < deadline, "dropped request future must send $/cancelRequest");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    client.shutdown().await;
}

#[cfg(unix)]
#[tokio::test]
async fn pool_duplicate_ensure_open_does_not_overwrite_mtime() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let file = root.join("main.rs");
    std::fs::write(&file, "fn v1() {}\n").unwrap();
    let log = tmp.path().join("mtime.log");
    let wrapper = make_logged_mock_bin(tmp.path(), "mock-mtime", &log, "utf-16");

    let pool = LspPool::new(
        tmp.path().to_path_buf(),
        LspPoolConfig {
            idle_timeout: Duration::from_secs(60),
            max_running: 2,
            request_timeout: Duration::from_secs(2),
            ..Default::default()
        },
    );
    pool.register_override(mock_spec("mock-rs", &wrapper, &log, "rs"));
    pool.ensure_open(&root, &Location::Native, "mock-rs", &file, "fn v1() {}\n", "rust")
        .await
        .unwrap();

    // Modify file on disk, then call ensure_open again with stale text.
    std::thread::sleep(Duration::from_millis(25));
    std::fs::write(&file, "fn v2_on_disk() {}\n").unwrap();
    pool.ensure_open(&root, &Location::Native, "mock-rs", &file, "fn v1() {}\n", "rust")
        .await
        .unwrap();

    // refresh_open_files_mtime must still detect the disk change and reload!
    let reloaded = pool.refresh_open_files_mtime().await.unwrap();
    assert_eq!(reloaded, 1);
    assert!(wait_for_log(&log, "didOpen:v2", Duration::from_secs(2)));
    pool.stop_all().await;
}
