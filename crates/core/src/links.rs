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

fn token() -> Result<String, String> {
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
pub fn remotes() -> Result<Vec<Remote>, String> {
    remotes_at_home(&crate::sys::home_dir())
}
pub fn remotes_at_home(home: &Path) -> Result<Vec<Remote>, String> {
    read_rows(&home.join(".hisyocode/remotes.json"))
}
pub fn add_remote(remote: Remote) -> Result<(), String> {
    let path = home_path("remotes.json");
    let mut rows: Vec<Remote> = read_rows(&path)?;
    rows.retain(|r| r.id != remote.id && r.name != remote.name);
    rows.push(remote);
    write_rows(&path, &rows)
}
pub fn remove_remote(id: &str) -> Result<(), String> {
    let path = home_path("remotes.json");
    let mut rows: Vec<Remote> = read_rows(&path)?;
    rows.retain(|r| r.id != id);
    write_rows(&path, &rows)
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
