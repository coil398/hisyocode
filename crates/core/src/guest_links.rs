//! Persistent capabilities for a single conversation and its guest replies.
use std::{
    fs::{self, OpenOptions},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

const LINK_PREFIX: &str = "hsg_";
const COOKIE_PREFIX: &str = "hsgs_";
const SECRET_LEN: usize = 43;
const FILE: &str = "guest-links.json";
const STORE_ERROR: &str = "ゲストリンクを保存または読み込みできませんでした";
const INVALID: &str = "このリンクは期限切れまたは無効です";
const MAX_REPLIES: usize = 1000;
const MAX_PENDING_PER_LINK: usize = 50;
pub const MAX_AUTHOR_CHARS: usize = 80;
pub const MAX_REPLY_CHARS: usize = 4000;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuestLink {
    pub id: String,
    pub thread_id: String,
    pub title_hint: Option<String>,
    digest: String,
    pub created_at_ms: u64,
    pub expires_at_ms: u64,
    pub revoked_at_ms: Option<u64>,
    #[serde(default)]
    pub allow_replies: bool,
    pub last_seen_ms: Option<u64>,
}

impl GuestLink {
    pub fn active(&self, now_ms: u64) -> bool {
        self.revoked_at_ms.is_none() && now_ms < self.expires_at_ms
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GuestReplyStatus {
    Pending,
    Approved,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingGuestReply {
    pub id: String,
    pub link_id: String,
    pub thread_id: String,
    pub author: String,
    pub text: String,
    pub created_at_ms: u64,
    pub status: GuestReplyStatus,
    session_id: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Lifetime {
    Hour,
    Day,
    Week,
}

impl Lifetime {
    fn millis(self) -> u64 {
        match self {
            Self::Hour => 3_600_000,
            Self::Day => 86_400_000,
            Self::Week => 604_800_000,
        }
    }
}

#[derive(Serialize, Deserialize)]
struct Browser {
    id: String,
    link_id: String,
    digest: String,
}

#[derive(Default, Serialize, Deserialize)]
struct Store {
    links: Vec<GuestLink>,
    browsers: Vec<Browser>,
    replies: Vec<PendingGuestReply>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AccessError {
    Unauthorized,
    StorageError,
    Rejected(&'static str),
}

impl AccessError {
    fn message(self) -> &'static str {
        match self {
            Self::Unauthorized => INVALID,
            Self::StorageError => STORE_ERROR,
            Self::Rejected(message) => message,
        }
    }
}

fn locked<T>(
    home: &Path,
    access: impl FnOnce(&mut Store) -> Result<(T, bool), &'static str>,
) -> Result<T, &'static str> {
    locked_access(home, |store| access(store).map_err(AccessError::Rejected))
        .map_err(AccessError::message)
}

fn locked_access<T>(
    home: &Path,
    access: impl FnOnce(&mut Store) -> Result<(T, bool), AccessError>,
) -> Result<T, AccessError> {
    let dir = home.join(".hisyocode");
    crate::events::ensure_dir(&dir).map_err(|_| AccessError::StorageError)?;
    let lease = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join("guest-links.lease"))
        .map_err(|_| AccessError::StorageError)?;
    lease.lock().map_err(|_| AccessError::StorageError)?;
    let path = dir.join(FILE);
    let mut store = match fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| AccessError::StorageError)?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Store::default(),
        Err(_) => return Err(AccessError::StorageError),
    };
    let (result, changed) = access(&mut store)?;
    if changed {
        let bytes = serde_json::to_vec(&store).map_err(|_| AccessError::StorageError)?;
        crate::events::save_atomic(&dir, &path, &bytes).map_err(|_| AccessError::StorageError)?;
    }
    Ok(result)
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn token(prefix: &str) -> Result<String, &'static str> {
    let mut bytes = [0; 32];
    crate::sys::read_entropy(&mut bytes).map_err(|_| "ゲストリンクの鍵を作成できませんでした")?;
    Ok(format!("{prefix}{}", URL_SAFE_NO_PAD.encode(bytes)))
}

fn digest(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

fn matches_digest(saved: &str, presented: &str) -> bool {
    bool::from(saved.as_bytes().ct_eq(presented.as_bytes()))
}

pub fn issue(
    home: &Path,
    thread_id: &str,
    title_hint: Option<String>,
    lifetime: Lifetime,
    allow_replies: bool,
    now_ms: u64,
) -> Result<(GuestLink, String), &'static str> {
    let secret = token(LINK_PREFIX)?;
    let link = GuestLink {
        id: uuid::Uuid::new_v4().to_string(),
        thread_id: thread_id.to_owned(),
        title_hint,
        digest: digest(&secret),
        created_at_ms: now_ms,
        expires_at_ms: now_ms.saturating_add(lifetime.millis()),
        revoked_at_ms: None,
        allow_replies,
        last_seen_ms: None,
    };
    locked(home, |store| {
        store.links.push(link.clone());
        Ok(((), true))
    })?;
    crate::dlog::kv(
        "guest.issue",
        &[("link", &link.id), ("thread", &link.thread_id)],
    );
    Ok((link, secret))
}

pub fn list(home: &Path) -> Result<Vec<GuestLink>, &'static str> {
    if !home.join(".hisyocode").join(FILE).is_file() {
        return Ok(Vec::new());
    }
    locked(home, |store| Ok((std::mem::take(&mut store.links), false)))
}

// Polling clients touch the store at most once per minute per link.
fn seen(link: &mut GuestLink, now_ms: u64) -> bool {
    if link
        .last_seen_ms
        .is_none_or(|last| now_ms.saturating_sub(last) >= 60_000)
    {
        link.last_seen_ms = Some(now_ms);
        return true;
    }
    false
}

fn find_link<'a>(
    store: &'a mut Store,
    token: &str,
    now_ms: u64,
) -> Result<&'a mut GuestLink, AccessError> {
    let presented = digest(token);
    store
        .links
        .iter_mut()
        .find(|link| matches_digest(&link.digest, &presented) && link.active(now_ms))
        .ok_or(AccessError::Unauthorized)
}

pub fn authenticate(
    home: &Path,
    token: &str,
    clock: impl FnOnce() -> u64,
) -> Result<GuestLink, AccessError> {
    if !has_secret(token, LINK_PREFIX) {
        return Err(AccessError::Unauthorized);
    }
    locked_access(home, |store| {
        let now_ms = clock();
        let link = find_link(store, token, now_ms)?;
        let changed = seen(link, now_ms);
        Ok((link.clone(), changed))
    })
}

// Protected routes recognize guest credential formats without consulting the store.
pub fn is_guest_credential(token: &str) -> bool {
    has_secret(token, LINK_PREFIX) | has_secret(token, COOKIE_PREFIX)
}

fn has_secret(value: &str, prefix: &str) -> bool {
    if value.len() != prefix.len() + SECRET_LEN {
        return false;
    }
    let (head, secret) = value.as_bytes().split_at(prefix.len());
    let valid_secret = secret.iter().fold(true, |valid, &byte| {
        valid & (byte.is_ascii_alphanumeric() | (byte == b'-') | (byte == b'_'))
    });
    bool::from(head.ct_eq(prefix.as_bytes())) & valid_secret
}

pub fn open_browser(
    home: &Path,
    link_token: &str,
    current_browser: Option<(&str, &str)>,
    clock: impl FnOnce() -> u64,
) -> Result<(String, String, u64), AccessError> {
    if !has_secret(link_token, LINK_PREFIX) {
        return Err(AccessError::Unauthorized);
    }
    locked_access(home, |store| {
        let now_ms = clock();
        let link = find_link(store, link_token, now_ms)?;
        let changed = seen(link, now_ms);
        let link_id = link.id.clone();
        let expires = link.expires_at_ms;
        if let Some((cookie, session)) = current_browser.filter(|(cookie, _)| has_secret(cookie, COOKIE_PREFIX)) {
            let presented = digest(cookie);
            if let Some(browser) = store.browsers.iter().find(|browser| {
                browser.id == session && browser.link_id == link_id
                    && matches_digest(&browser.digest, &presented)
            }) {
                return Ok(((cookie.to_owned(), browser.id.clone(), expires), changed));
            }
        }
        store.browsers.retain(|browser| {
            store
                .links
                .iter()
                .any(|link| link.id == browser.link_id && link.active(now_ms))
        });
        if store
            .browsers
            .iter()
            .filter(|browser| browser.link_id == link_id)
            .count()
            >= 128
        {
            return Err(AccessError::Rejected("このリンクで開けるゲストの数に達しました"));
        }
        let cookie = token(COOKIE_PREFIX).map_err(AccessError::Rejected)?;
        let id = uuid::Uuid::new_v4().to_string();
        store.browsers.push(Browser {
            id: id.clone(),
            link_id,
            digest: digest(&cookie),
        });
        Ok(((cookie, id, expires), true))
    })
}

fn browser_link<'a>(
    store: &'a mut Store,
    cookie: &str,
    session_id: &str,
    now_ms: u64,
) -> Result<&'a mut GuestLink, AccessError> {
    let presented = digest(cookie);
    let browser = store
        .browsers
        .iter()
        .find(|browser| browser.id == session_id && matches_digest(&browser.digest, &presented))
        .ok_or(AccessError::Unauthorized)?;
    store
        .links
        .iter_mut()
        .find(|link| link.id == browser.link_id && link.active(now_ms))
        .ok_or(AccessError::Unauthorized)
}

pub fn browser_view(
    home: &Path,
    cookie: &str,
    session_id: &str,
    clock: impl FnOnce() -> u64,
) -> Result<(GuestLink, Vec<PendingGuestReply>), AccessError> {
    if !has_secret(cookie, COOKIE_PREFIX) {
        return Err(AccessError::Unauthorized);
    }
    locked_access(home, |store| {
        let now_ms = clock();
        let link = browser_link(store, cookie, session_id, now_ms)?;
        let changed = seen(link, now_ms);
        let link = link.clone();
        let replies = store
            .replies
            .iter()
            .filter(|reply| reply.session_id == session_id)
            .cloned()
            .collect();
        Ok(((link, replies), changed))
    })
}

pub fn revoke(home: &Path, id: &str, now_ms: u64) -> Result<(), &'static str> {
    locked(home, |store| {
        let link = store
            .links
            .iter_mut()
            .find(|link| link.id == id)
            .ok_or(INVALID)?;
        if link.revoked_at_ms.is_some() {
            return Ok(((), false));
        }
        link.revoked_at_ms = Some(now_ms);
        Ok(((), true))
    })
}

pub fn set_allow_replies(
    home: &Path,
    id: &str,
    allow: bool,
    now_ms: u64,
) -> Result<(), &'static str> {
    locked(home, |store| {
        let link = store
            .links
            .iter_mut()
            .find(|link| link.id == id && link.active(now_ms))
            .ok_or(INVALID)?;
        link.allow_replies = allow;
        Ok(((), true))
    })
}

pub fn submit_reply(
    home: &Path,
    cookie: &str,
    session_id: &str,
    author: &str,
    text: &str,
    clock: impl FnOnce() -> u64,
) -> Result<PendingGuestReply, AccessError> {
    if !has_secret(cookie, COOKIE_PREFIX) {
        return Err(AccessError::Unauthorized);
    }
    locked_access(home, |store| {
        let now_ms = clock();
        let link = browser_link(store, cookie, session_id, now_ms)?;
        if !link.allow_replies {
            return Err(AccessError::Rejected("このリンクでは返信できません"));
        }
        let (link_id, thread_id) = (link.id.clone(), link.thread_id.clone());
        let author = author.trim();
        let text = text.trim();
        if author.chars().count() > MAX_AUTHOR_CHARS {
            return Err(AccessError::Rejected("名前が長すぎます"));
        }
        if text.is_empty() || text.chars().count() > MAX_REPLY_CHARS {
            return Err(AccessError::Rejected("返信は1〜4000文字で入力してください"));
        }
        let pending = store
            .replies
            .iter()
            .filter(|reply| reply.link_id == link_id && reply.status == GuestReplyStatus::Pending)
            .count();
        if pending >= MAX_PENDING_PER_LINK {
            return Err(AccessError::Rejected("確認前の返信が上限に達しました"));
        }
        if store.replies.len() >= MAX_REPLIES {
            let oldest_decided = store
                .replies
                .iter()
                .position(|reply| reply.status != GuestReplyStatus::Pending);
            store
                .replies
                .remove(oldest_decided.ok_or(AccessError::Rejected("確認前の返信が上限に達しました"))?);
        }
        let reply = PendingGuestReply {
            id: uuid::Uuid::new_v4().to_string(),
            link_id,
            thread_id,
            author: author.to_owned(),
            text: text.to_owned(),
            created_at_ms: now_ms,
            status: GuestReplyStatus::Pending,
            session_id: session_id.to_owned(),
        };
        store.replies.push(reply.clone());
        Ok((reply, true))
    })
}

pub fn list_pending_replies(
    home: &Path,
    thread_id: &str,
) -> Result<Vec<PendingGuestReply>, &'static str> {
    if !home.join(".hisyocode").join(FILE).is_file() {
        return Ok(Vec::new());
    }
    locked(home, |store| {
        Ok((
            store
                .replies
                .iter()
                .filter(|reply| {
                    reply.thread_id == thread_id && reply.status == GuestReplyStatus::Pending
                })
                .cloned()
                .collect(),
            false,
        ))
    })
}

pub fn decide_reply(
    home: &Path,
    thread_id: &str,
    id: &str,
    approve: bool,
    before_decision: impl FnOnce(&PendingGuestReply) -> Result<(), &'static str>,
) -> Result<(), &'static str> {
    locked(home, |store| {
        let reply = store
            .replies
            .iter_mut()
            .find(|reply| {
                reply.thread_id == thread_id
                    && reply.id == id
                    && reply.status == GuestReplyStatus::Pending
            })
            .ok_or("この返信はすでに確認されています")?;
        before_decision(reply)?;
        reply.status = if approve {
            GuestReplyStatus::Approved
        } else {
            GuestReplyStatus::Rejected
        };
        Ok(((), true))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guest_expiry_clock_runs_under_the_store_lock() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (link, token) = issue(home, "codex/thread", None, Lifetime::Hour, true, 100).unwrap();
        let (cookie, session, _) = open_browser(home, &token, None, || 101).unwrap();
        let lease = OpenOptions::new()
            .read(true)
            .write(true)
            .open(home.join(".hisyocode/guest-links.lease"))
            .unwrap();
        let expired = || {
            assert!(matches!(lease.try_lock(), Err(fs::TryLockError::WouldBlock)));
            link.expires_at_ms
        };
        assert!(authenticate(home, &token, expired).is_err());
        assert!(open_browser(home, &token, None, expired).is_err());
        assert!(browser_view(home, &cookie, &session, expired).is_err());
        assert!(submit_reply(home, &cookie, &session, "", "Expired", expired).is_err());
    }

    #[test]
    fn guest_storage_failure_is_distinct_from_revocation() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (link, token) = issue(home, "codex/thread", None, Lifetime::Hour, true, 100).unwrap();
        let (cookie, session, _) = open_browser(home, &token, None, || 101).unwrap();
        let store = home.join(".hisyocode").join(FILE);
        let backup = store.with_extension("backup");
        // The clock runs after loading the store. Force the subsequent atomic save to fail.
        let error = submit_reply(home, &cookie, &session, "", "Not saved", || {
            fs::rename(&store, &backup).unwrap();
            fs::create_dir(&store).unwrap();
            102
        });
        assert_eq!(error, Err(AccessError::StorageError));
        assert_eq!(authenticate(home, &token, || 103), Err(AccessError::StorageError));
        assert_eq!(browser_view(home, &cookie, &session, || 103), Err(AccessError::StorageError));
        fs::remove_dir(&store).unwrap();
        fs::rename(&backup, &store).unwrap();
        assert!(browser_view(home, &cookie, &session, || 104).unwrap().1.is_empty());
        revoke(home, &link.id, 105).unwrap();
        assert_eq!(browser_view(home, &cookie, &session, || 106), Err(AccessError::Unauthorized));
    }

    #[test]
    fn guest_approval_retry_reuses_durable_queue_receipt() {
        use crate::{queue::QueueStore, threads::ThreadKey};

        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let key = ThreadKey("codex/thread".into());
        let (_, token) = issue(home, &key.0, None, Lifetime::Hour, true, 100).unwrap();
        let (cookie, session, _) = open_browser(home, &token, None, || 101).unwrap();
        let reply = submit_reply(home, &cookie, &session, "", "Hello", || 102).unwrap();
        let guest_store = home.join(".hisyocode").join(FILE);
        let backup = guest_store.with_extension("bak");
        let result = decide_reply(home, &key.0, &reply.id, true, |pending| {
            QueueStore::update(home, |queue| {
                queue.enqueue_guest_reply(&pending.id, key.clone(), &pending.text, 103)
            })?;
            // The queue is on disk, but the guest status cannot be written.
            fs::rename(&guest_store, &backup).unwrap();
            fs::create_dir(&guest_store).unwrap();
            Ok(())
        });
        assert_eq!(result, Err(STORE_ERROR));
        fs::remove_dir(&guest_store).unwrap();
        fs::rename(&backup, &guest_store).unwrap();
        assert_eq!(list_pending_replies(home, &key.0).unwrap(), vec![reply.clone()]);

        QueueStore::update(home, |queue| {
            let item = queue.list(&key)[0].clone();
            queue.remove(&item.id)
        }).unwrap();
        decide_reply(home, &key.0, &reply.id, true, |pending| {
            let (queue, ()) = QueueStore::update(home, |queue| {
                queue.enqueue_guest_reply(&pending.id, key.clone(), &pending.text, 104)
            })?;
            assert!(queue.list(&key).is_empty());
            Ok(())
        })
        .unwrap();
        assert!(list_pending_replies(home, &key.0).unwrap().is_empty());
        assert_eq!(
            browser_view(home, &cookie, &session, || 104).unwrap().1[0].status,
            GuestReplyStatus::Approved
        );
    }

    #[test]
    fn guest_link_secrets_expire_and_revoke() {
        let home = tempfile::tempdir().unwrap();
        let (link, token) = issue(
            home.path(),
            "codex/thread",
            Some("Title".into()),
            Lifetime::Hour,
            false,
            100,
        )
        .unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.decode(token.strip_prefix(LINK_PREFIX).unwrap()).unwrap().len(),
            32
        );
        assert!(!link.allow_replies);
        let first = authenticate(home.path(), &token, || 110).unwrap();
        assert_eq!(first.id, link.id);
        assert_eq!(first.last_seen_ms, Some(110));
        assert!(authenticate(home.path(), &token, || link.expires_at_ms).is_err());
        let (cookie, session, _) = open_browser(home.path(), &token, None, || 120).unwrap();
        assert_eq!(
            URL_SAFE_NO_PAD.decode(cookie.strip_prefix(COOKIE_PREFIX).unwrap()).unwrap().len(),
            32
        );
        assert_eq!(authenticate(home.path(), &cookie, || 121), Err(AccessError::Unauthorized));
        assert!(browser_view(home.path(), &token, &session, || 121).is_err());
        let saved = fs::read_to_string(home.path().join(".hisyocode").join(FILE)).unwrap();
        assert!(!saved.contains(&token) && !saved.contains(&cookie));
        assert!(saved.contains(&digest(&token)) && saved.contains(&digest(&cookie)));
        revoke(home.path(), &link.id, 130).unwrap();
        revoke(home.path(), &link.id, 140).unwrap();
        assert_eq!(list(home.path()).unwrap()[0].revoked_at_ms, Some(130));
        assert!(authenticate(home.path(), &token, || 130).is_err());
        assert!(browser_view(home.path(), &cookie, &session, || 130).is_err());
        assert!(open_browser(home.path(), &token, None, || 130).is_err());
    }

    #[test]
    fn guest_opening_another_link_keeps_the_original_browser_session() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (first, first_token) = issue(home, "codex/first", None, Lifetime::Day, false, 100).unwrap();
        let (second, second_token) = issue(home, "codex/second", None, Lifetime::Day, false, 100).unwrap();
        let (cookie, session, _) = open_browser(home, &first_token, None, || 101).unwrap();
        let previous = Some((cookie.as_str(), session.as_str()));

        let (next_cookie, next_session, _) = open_browser(home, &second_token, previous, || 102).unwrap();
        assert_ne!(next_cookie, cookie);
        assert_ne!(next_session, session);
        assert_eq!(browser_view(home, &next_cookie, &next_session, || 103).unwrap().0.id, second.id);
        assert_eq!(browser_view(home, &cookie, &session, || 103).unwrap().0.id, first.id);
        let (reused_cookie, reused_session, _) = open_browser(home, &first_token, previous, || 104).unwrap();
        assert_eq!((reused_cookie, reused_session), (cookie, session));
    }

    #[test]
    fn guest_reply_validation_decisions_and_browser_privacy() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let (link, token) = issue(home, "codex/thread", None, Lifetime::Day, false, 100).unwrap();
        let (cookie, session, _) = open_browser(home, &token, None, || 101).unwrap();
        let (other_cookie, other_session, _) = open_browser(home, &token, None, || 101).unwrap();
        assert!(submit_reply(home, &cookie, &session, "", "Hello", || 102).is_err());
        set_allow_replies(home, &link.id, true, 103).unwrap();
        assert!(submit_reply(home, &cookie, &session, "", " \n ", || 104).is_err());
        assert!(submit_reply(
            home,
            &cookie,
            &session,
            "",
            &"あ".repeat(MAX_REPLY_CHARS + 1),
            || 104
        )
        .is_err());
        assert!(submit_reply(
            home,
            &cookie,
            &session,
            &"a".repeat(MAX_AUTHOR_CHARS + 1),
            "x",
            || 104
        )
        .is_err());
        let first = submit_reply(home, &cookie, &session, " Taylor ", " Hello ", || 105).unwrap();
        let second = submit_reply(home, &cookie, &session, "", "Second", || 106).unwrap();
        assert_eq!((&*first.author, &*first.text), ("Taylor", "Hello"));
        assert_eq!(
            list_pending_replies(home, "codex/thread").unwrap(),
            vec![first.clone(), second.clone()]
        );
        assert!(list_pending_replies(home, "codex/other")
            .unwrap()
            .is_empty());
        assert!(browser_view(home, &other_cookie, &other_session, || 106)
            .unwrap()
            .1
            .is_empty());
        assert!(browser_view(home, &other_cookie, &session, || 106).is_err());
        assert!(decide_reply(home, "codex/other", &first.id, true, |_| Ok(())).is_err());
        decide_reply(home, "codex/thread", &first.id, true, |_| Ok(())).unwrap();
        assert!(decide_reply(home, "codex/thread", &first.id, true, |_| Ok(())).is_err());
        decide_reply(home, "codex/thread", &second.id, false, |_| Ok(())).unwrap();
        assert!(list_pending_replies(home, "codex/thread")
            .unwrap()
            .is_empty());
        let (_, replies) = browser_view(home, &cookie, &session, || 107).unwrap();
        assert_eq!(
            replies.iter().map(|reply| reply.status).collect::<Vec<_>>(),
            [GuestReplyStatus::Approved, GuestReplyStatus::Rejected]
        );
        set_allow_replies(home, &link.id, false, 108).unwrap();
        assert!(submit_reply(home, &cookie, &session, "", "Disabled", || 108).is_err());
        assert!(submit_reply(home, &cookie, &session, "", "Expired", || link.expires_at_ms).is_err());
    }
}
