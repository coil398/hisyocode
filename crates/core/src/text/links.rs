//! PC 間リンクの保存とリンク URL の解析。

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
#[cfg(unix)]
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use subtle::ConstantTimeEq;

static REVISION: AtomicU64 = AtomicU64::new(0);

pub fn revision() -> u64 {
    REVISION.load(Ordering::Acquire)
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Link {
    pub id: String,
    pub name: String,
    pub digest: String,
    pub created_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Remote {
    pub id: String,
    pub name: String,
    pub origin: String,
    pub token: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<Route>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Route {
    Url { kind: UrlRouteKind, origin: String },
    Ssh {
        alias: String,
        hostname: String,
        proxy_jump: Option<String>,
        server_port: u16,
    },
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum UrlRouteKind {
    Lan,
    Tailnet,
    Relay,
}

impl UrlRouteKind {
    pub const ALL: [Self; 3] = [Self::Lan, Self::Tailnet, Self::Relay];

    pub fn label(self) -> &'static str {
        match self {
            Self::Lan => "LAN",
            Self::Tailnet => "Tailnet",
            Self::Relay => "リレー",
        }
    }
}

impl Route {
    pub fn direct(origin: String) -> Self {
        let host = origin.split_once("://").map_or(origin.as_str(), |(_, authority)| authority)
            .trim_end_matches('/').split(':').next().unwrap_or_default();
        let kind = if host.ends_with(".ts.net") || host.parse::<std::net::Ipv4Addr>().is_ok_and(|ip| {
            let octets = ip.octets();
            octets[0] == 100 && (64..=127).contains(&octets[1])
        }) { UrlRouteKind::Tailnet } else { UrlRouteKind::Lan };
        Self::Url { kind, origin }
    }

    pub fn ssh(host: &crate::remote::ssh_config::Host, server_port: u16) -> Self {
        Self::Ssh {
            alias: host.alias.clone(),
            hostname: host.hostname.clone(),
            proxy_jump: host.proxy_jump.clone(),
            server_port,
        }
    }

    pub fn kind_label(&self) -> &'static str {
        match self {
            Self::Url { kind, .. } => kind.label(),
            Self::Ssh { proxy_jump: Some(_), .. } => "SSH 踏み台経由",
            Self::Ssh { .. } => "SSH",
        }
    }

    pub fn display(&self, lang: crate::ui_prefs::UiLanguage) -> String {
        format!("{} · {}", crate::i18n::ui_label(lang, self.kind_label()), self.destination())
    }

    pub fn destination(&self) -> String {
        match self {
            Self::Url { origin, .. } => origin.clone(),
            Self::Ssh { alias, hostname, proxy_jump, server_port } => {
                let host = if alias == hostname { alias.clone() } else { format!("{alias} ({hostname})") };
                match proxy_jump {
                    Some(jump) => format!("{jump} → {host}:{server_port}"),
                    None => format!("{host}:{server_port}"),
                }
            }
        }
    }
}

impl Remote {
    pub fn routes(&self) -> Vec<Route> {
        if self.routes.is_empty() {
            vec![Route::direct(self.origin.clone())]
        } else {
            self.routes.clone()
        }
    }
}

fn home_path(file: &str) -> PathBuf {
    crate::sys::home_dir().join(".hisyocode").join(file)
}

fn read_rows<T: for<'de> Deserialize<'de>>(path: &Path) -> Result<Vec<T>, String> {
    match fs::read(path) {
        Ok(data) => serde_json::from_slice(&data).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn write_rows<T: Serialize>(path: &Path, rows: &[T]) -> Result<(), String> {
    let parent = path.parent().ok_or("保存先がありません")?;
    crate::events::ensure_dir(parent).map_err(|e| e.to_string())?;
    let bytes = serde_json::to_vec_pretty(rows).map_err(|e| e.to_string())?;
    crate::events::save_atomic(parent, path, &bytes).map_err(|e| e.to_string())
}

pub(crate) fn token() -> Result<String, String> {
    let mut bytes = [0; 32];
    #[cfg(unix)]
    {
        fs::File::open("/dev/urandom")
            .and_then(|mut f| f.read_exact(&mut bytes))
            .map_err(|e| e.to_string())?;
    }
    #[cfg(windows)]
    {
        #[link(name = "advapi32")]
        extern "system" {
            fn SystemFunction036(buf: *mut u8, len: u32) -> u8;
        }
        if unsafe { SystemFunction036(bytes.as_mut_ptr(), bytes.len() as u32) } == 0 {
            return Err("乱数を取得できません".into());
        }
    }
    #[cfg(not(any(unix, windows)))]
    return Err("乱数を取得できません".into());
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

fn digest(token: &str) -> String {
    Sha256::digest(token.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .min(u64::MAX as u128) as u64
}

pub fn issue(name: &str) -> Result<(String, String), String> {
    let registration = issue_at(&home_path("links.json"), name)?;
    REVISION.fetch_add(1, Ordering::Release);
    Ok(registration)
}
pub fn issue_at(path: &Path, name: &str) -> Result<(String, String), String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 64 {
        return Err("PC 名は 1〜64 文字".into());
    }
    let secret = token()?;
    let mut rows: Vec<Link> = read_rows(path)?;
    let id: String = token()?.chars().take(16).collect();
    rows.push(Link {
        id: id.clone(),
        name: name.into(),
        digest: digest(&secret),
        created_ms: now_ms(),
    });
    write_rows(path, &rows)?;
    Ok((id, secret))
}
pub fn verify(token: &str) -> Result<Option<String>, String> {
    verify_at(&home_path("links.json"), token)
}
pub fn verify_at(path: &Path, token: &str) -> Result<Option<String>, String> {
    let wanted = digest(token);
    let rows: Vec<Link> = read_rows(path)?;
    Ok(rows
        .into_iter()
        .find(|row| row.digest.as_bytes().ct_eq(wanted.as_bytes()).into())
        .map(|row| row.id))
}
pub fn list() -> Result<Vec<Link>, String> {
    list_at_home(&crate::sys::home_dir())
}
pub fn list_at_home(home: &Path) -> Result<Vec<Link>, String> {
    read_rows(&home.join(".hisyocode/links.json"))
}
pub fn revoke(id: &str) -> Result<(), String> {
    revoke_at(&home_path("links.json"), id)?;
    REVISION.fetch_add(1, Ordering::Release);
    Ok(())
}
pub fn revoke_at(path: &Path, id: &str) -> Result<(), String> {
    let mut rows: Vec<Link> = read_rows(path)?;
    rows.retain(|row| row.id != id);
    write_rows(path, &rows)
}
pub(crate) const BACKGROUND_REMOTE_ID: &str = "local-background";
#[cfg(target_os = "macos")]
const BACKGROUND_NAME: &str = "このMacのバックグラウンド";
#[cfg(not(target_os = "macos"))]
const BACKGROUND_NAME: &str = "このPCのバックグラウンド";

#[derive(Serialize, Deserialize)]
pub struct BackgroundEndpoint {
    pub remote: Remote,
    pid: u32,
    started: String,
}

fn background_remote_path(home: &Path) -> PathBuf {
    home.join(".hisyocode/resident/desktop.json")
}

pub fn background_credential() -> Result<(Link, String), String> {
    let secret = token()?;
    Ok((Link {
        id: BACKGROUND_REMOTE_ID.into(), name: BACKGROUND_NAME.into(),
        digest: digest(&secret), created_ms: now_ms(),
    }, secret))
}

/// Publish only after binding the dedicated, authenticated loopback host.
pub fn publish_background_remote(home: &Path, addr: std::net::SocketAddr, secret: String) -> Result<(), String> {
    if !addr.ip().is_loopback() || addr.port() == 0 {
        return Err("バックグラウンド接続はこのPC内のみ".into());
    }
    let pid = std::process::id();
    let started = crate::agent::process_start(pid).map_err(|e| e.to_string())?
        .ok_or("バックグラウンドの起動を確認できません")?;
    let origin = format!("http://{addr}");
    write_rows(&background_remote_path(home), &[BackgroundEndpoint {
        remote: Remote {
            id: BACKGROUND_REMOTE_ID.into(), name: BACKGROUND_NAME.into(), origin: origin.clone(),
            token: secret, routes: vec![Route::direct(origin)],
        },
        pid, started,
    }])
}

pub fn background_remote_at(home: &Path) -> Result<Option<Remote>, String> {
    Ok(background_endpoint_at(home)?.map(|endpoint| endpoint.remote))
}

impl BackgroundEndpoint {
    pub fn is_running(&self) -> Result<bool, String> {
        let live = crate::agent::process_start(self.pid).map_err(|error| error.to_string())?;
        Ok(live.as_deref() == Some(self.started.as_str()))
    }
}

pub fn background_endpoint_at(home: &Path) -> Result<Option<BackgroundEndpoint>, String> {
    let path = background_remote_path(home);
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.to_string()),
    };
    if !meta.is_file() {
        return Err("バックグラウンド接続ファイルを確認".into());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o777 != 0o600 || meta.uid() != unsafe { libc::geteuid() } {
            return Err("バックグラウンド接続ファイルの所有者と権限を確認".into());
        }
    }
    let mut rows: Vec<BackgroundEndpoint> = read_rows(&path)?;
    let Some(endpoint) = rows.pop() else { return Ok(None) };
    let r = &endpoint.remote;
    if !rows.is_empty() || r.id != BACKGROUND_REMOTE_ID || r.name != BACKGROUND_NAME
        || r.routes != vec![Route::direct(r.origin.clone())]
        || r.token.len() != 64 || !r.token.bytes().all(|b| b.is_ascii_hexdigit())
        || !r.origin.strip_prefix("http://").and_then(|host| host.parse::<std::net::SocketAddr>().ok())
            .is_some_and(|addr| addr.ip().is_loopback() && addr.port() != 0)
    {
        return Err("バックグラウンド接続の設定を確認".into());
    }
    Ok(endpoint.is_running()?.then_some(endpoint))
}

pub fn unpublish_background_remote(home: &Path) {
    let path = background_remote_path(home);
    if let Ok(rows) = read_rows::<BackgroundEndpoint>(&path) {
        let pid = std::process::id();
        let started = crate::agent::process_start(pid).ok().flatten();
        if rows.len() == 1 && rows[0].pid == pid && started.as_deref() == Some(rows[0].started.as_str()) {
            let _ = fs::remove_file(path);
        }
    }
}

fn background_view_path(home: &Path) -> PathBuf {
    home.join(".hisyocode/resident/desktop-view.json")
}

pub fn save_background_view(home: &Path, thread: &str) -> Result<(), String> {
    write_rows(&background_view_path(home), &[thread])
}

pub fn load_background_view(home: &Path) -> Option<String> {
    read_rows::<String>(&background_view_path(home)).ok()?.into_iter().next()
}

pub fn clear_background_view(home: &Path) {
    let _ = fs::remove_file(background_view_path(home));
}

pub fn clear_background_remote(home: &Path) -> Result<(), String> {
    match fs::remove_file(background_remote_path(home)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        result => result.map_err(|error| error.to_string()),
    }
}

pub fn remotes() -> Result<Vec<Remote>, String> {
    remotes_at_home(&crate::sys::home_dir())
}
pub fn remotes_at_home(home: &Path) -> Result<Vec<Remote>, String> {
    // Writers publish atomically, so readers can load the last complete list without a lease.
    read_rows(&home.join(".hisyocode/remotes.json"))
}

static REMOTE_WRITES: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn remote_lease(path: &Path) -> Result<fs::File, String> {
    let lease = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(path.with_extension("lease")).map_err(|error| error.to_string())?;
    lease.lock().map_err(|error| error.to_string())?;
    Ok(lease)
}

fn update_remotes<T>(
    path: &Path,
    edit: impl FnOnce(&mut Vec<Remote>) -> Result<T, String>,
) -> Result<T, String> {
    let _write = REMOTE_WRITES.lock().unwrap_or_else(|error| error.into_inner());
    let parent = path.parent().ok_or("保存先がありません")?;
    crate::events::ensure_dir(parent).map_err(|error| error.to_string())?;
    let _lease = remote_lease(path)?;
    let mut rows = read_rows(path)?;
    let result = edit(&mut rows)?;
    write_rows(path, &rows)?;
    Ok(result)
}

pub fn add_remote(remote: Remote) -> Result<(), String> {
    add_remote_at(&home_path("remotes.json"), remote)
}

fn add_remote_at(path: &Path, mut remote: Remote) -> Result<(), String> {
    update_remotes(path, |rows| {
        let base = remote.id.clone();
        let mut suffix = 2;
        while rows.iter().any(|row| row.id == remote.id) {
            remote.id = format!("{base}-{suffix}");
            suffix += 1;
        }
        rows.push(remote);
        Ok(())
    })
}

pub fn add_route(id: &str, token: &str, route: Route) -> Result<(), String> {
    save_routes(id, token, |routes| {
        if !routes.contains(&route) {
            routes.push(route);
        }
        Ok(())
    })
}

pub fn save_routes(id: &str, token: &str, edit: impl FnOnce(&mut Vec<Route>) -> Result<(), String>) -> Result<(), String> {
    save_routes_at(&home_path("remotes.json"), id, token, edit)
}

fn save_routes_at(path: &Path, id: &str, token: &str, edit: impl FnOnce(&mut Vec<Route>) -> Result<(), String>) -> Result<(), String> {
    update_remotes(path, |rows| {
        let remote = rows.iter_mut().find(|remote| remote.id == id && remote.token == token)
            .ok_or("つないだ PC が見つかりません")?;
        let previous = remote.routes();
        let mut routes = previous.clone();
        edit(&mut routes)?;
        if routes.is_empty() {
            return Err("最後の接続経路は削除できませんでした".into());
        }
        if routes == previous {
            return Ok(());
        }
        remote.origin = match &routes[0] {
            Route::Url { origin, .. } => origin.clone(),
            Route::Ssh { .. } => String::new(),
        };
        remote.routes = routes;
        Ok(())
    })
}

pub fn remove_remote(id: &str) -> Result<(), String> {
    update_remotes(&home_path("remotes.json"), |rows| {
        rows.retain(|remote| remote.id != id);
        Ok(())
    })
}

pub fn parse_link_url(input: &str) -> Result<(String, String), String> {
    let (scheme, rest) = input
        .trim()
        .split_once("://")
        .ok_or("URL を確認")?;
    if !matches!(scheme, "http" | "https") {
        return Err("http か https の URL を入力".into());
    }
    let (authority, fragment) = rest.split_once('#').ok_or("リンク URL が必要")?;
    let authority = authority.strip_suffix('/').unwrap_or(authority);
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('/')
        || authority.contains('?')
    {
        return Err("URL を確認".into());
    }
    let code = fragment
        .strip_prefix("link=")
        .filter(|c| !c.is_empty() && !c.contains('&'))
        .ok_or("リンク URL が必要")?;
    Ok((format!("{scheme}://{authority}"), code.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn issue_verify_revoke_and_private_file() {
        let dir = std::env::temp_dir().join(format!("hisyocode-links-{}", now_ms()));
        let path = dir.join("links.json");
        let (id, secret) = issue_at(&path, "laptop B").unwrap();
        assert_eq!(verify_at(&path, &secret).unwrap(), Some(id.clone()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        revoke_at(&path, &id).unwrap();
        assert_eq!(verify_at(&path, &secret).unwrap(), None);
        let _ = fs::remove_dir_all(dir);
    }
    #[test]
    #[cfg(unix)]
    fn desktop_endpoint_is_private_and_not_reused_for_another_process() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let (credential, secret) = background_credential().unwrap();
        let endpoint = background_remote_path(home.path());
        assert_eq!(credential.id, BACKGROUND_REMOTE_ID);
        assert_eq!(credential.digest, digest(&secret));
        assert!(publish_background_remote(home.path(), "192.0.2.1:17475".parse().unwrap(), secret.clone()).is_err());
        publish_background_remote(home.path(), "127.0.0.1:17477".parse().unwrap(), secret).unwrap();
        assert_eq!(fs::metadata(&endpoint).unwrap().permissions().mode() & 0o777, 0o600);
        let remote = background_remote_at(home.path()).unwrap().unwrap();
        assert!(!remote.routes.is_empty(), "the client must use signed link authentication");
        assert!(!home.path().join(".hisyocode/links.json").exists());
        fs::set_permissions(&endpoint, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(background_remote_at(home.path()).is_err());
        let mut stale: Vec<BackgroundEndpoint> = read_rows(&endpoint).unwrap();
        stale[0].started.push_str(":different");
        write_rows(&endpoint, &stale).unwrap();
        assert!(background_remote_at(home.path()).unwrap().is_none());
        unpublish_background_remote(home.path());
        assert!(endpoint.exists(), "the process does not clear another publication");
    }

    #[test]
    fn desktop_view_is_kept_until_the_window_consumes_it() {
        let home = tempfile::tempdir().unwrap();
        save_background_view(home.path(), "running").unwrap();
        assert_eq!(load_background_view(home.path()).as_deref(), Some("running"));
        assert_eq!(load_background_view(home.path()).as_deref(), Some("running"));
        clear_background_view(home.path());
        assert!(load_background_view(home.path()).is_none());
    }

    #[test]
    fn loads_legacy_remote_and_persists_ordered_routes_with_the_same_identity() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".hisyocode/remotes.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let legacy = r#"[{"id":"lab","name":"Lab","origin":"http://192.168.1.8:17475","token":"key"}]"#;
        fs::write(&path, legacy).unwrap();
        let old = remotes_at_home(home.path()).unwrap().remove(0);
        let primary = Route::direct(old.origin.clone());
        assert_eq!(old.routes(), vec![primary.clone()]);
        let tailnet = Route::direct("http://100.99.0.1:17475".into());
        let ssh = Route::ssh(&crate::remote::ssh_config::Host {
            alias: "lab".into(), hostname: "lab.internal".into(), user: Some("dev".into()),
            port: 2222, proxy_jump: Some("bastion".into()),
        }, 17475);
        save_routes_at(&path, "lab", &old.token, |routes| {
            routes.push(tailnet.clone());
            routes.push(ssh.clone());
            routes.swap(0, 2);
            Ok(())
        }).unwrap();
        let saved = remotes_at_home(home.path()).unwrap().remove(0);
        assert_eq!(saved.routes(), vec![ssh.clone(), tailnet.clone(), primary]);
        assert_eq!((&saved.id, &saved.name, &saved.token), (&old.id, &old.name, &old.token));
        save_routes_at(&path, "lab", &old.token, |routes| {
            routes.remove(2);
            routes.swap(0, 1);
            Ok(())
        }).unwrap();
        let saved = remotes_at_home(home.path()).unwrap().remove(0);
        assert_eq!(saved.routes(), vec![tailnet, ssh]);
        assert_eq!(saved.origin, "http://100.99.0.1:17475");
    }

    #[test]
    fn new_registrations_with_the_same_name_and_id_are_kept_separate() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".hisyocode/remotes.json");
        let original = Remote {
            id: "original".into(), name: "Lab".into(), origin: "http://lan:17475".into(),
            token: "original token".into(), routes: Vec::new(),
        };
        add_remote_at(&path, original.clone()).unwrap();
        for index in 2..=3 {
            add_remote_at(&path, Remote { token: format!("token {index}"), ..original.clone() }).unwrap();
        }
        assert!(save_routes_at(&path, &original.id, "stale token", |_| unreachable!()).is_err());
        let rows = remotes_at_home(home.path()).unwrap();
        assert_eq!(rows[0], original);
        assert_eq!(rows.iter().map(|row| row.id.as_str()).collect::<Vec<_>>(), ["original", "original-2", "original-3"]);
        assert_eq!(rows[1].token, "token 2");
        assert_eq!(rows[2].token, "token 3");
    }

    #[test]
    fn remotes_lease_child_updates() {
        let Some(path) = std::env::var_os("HISYOCODE_REMOTE_LEASE_TEST_PATH") else { return; };
        let path = PathBuf::from(path);
        let lease = fs::OpenOptions::new().read(true).write(true).open(path.with_extension("lease")).unwrap();
        assert!(matches!(lease.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        let process = std::process::id();
        fs::write(path.with_extension(format!("ready-{process}")), "").unwrap();
        for i in 0..12 {
            let id = format!("{process}-{i}");
            add_remote_at(&path, Remote {
                name: id.clone(), id, origin: "http://localhost:17475".into(),
                token: "token".into(), routes: Vec::new(),
            }).unwrap();
        }
    }

    #[test]
    fn remotes_lease_serializes_updates_across_processes() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join(".hisyocode/remotes.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let lease = remote_lease(&path).unwrap();
        let spawn = || crate::sys::cmd(std::env::current_exe().unwrap())
            .args(["--exact", concat!(module_path!(), "::remotes_lease_child_updates").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::"))])
            .env("HISYOCODE_REMOTE_LEASE_TEST_PATH", &path)
            .stdout(std::process::Stdio::null())
            .spawn().unwrap();
        let mut first = spawn();
        let mut second = spawn();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        for child in [&first, &second] {
            let marker = path.with_extension(format!("ready-{}", child.id()));
            while !marker.exists() {
                assert!(std::time::Instant::now() < deadline);
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        assert!(!path.exists(), "a concurrent writer bypassed the lease");
        drop(lease);
        assert!(first.wait().unwrap().success());
        assert!(second.wait().unwrap().success());
        assert_eq!(remotes_at_home(home.path()).unwrap().len(), 24);
    }

    #[test]
    fn parses_link_url() {
        assert_eq!(
            parse_link_url("http://100.64.0.2:17475/#link=abc").unwrap(),
            ("http://100.64.0.2:17475".into(), "abc".into())
        );
        assert_eq!(
            parse_link_url("https://host:1/#link=x").unwrap().0,
            "https://host:1"
        );
        assert!(parse_link_url("http://host/#k=x").is_err());
    }
}
