//! Prove the remote identity and authenticate requests without sending the link token.
use std::collections::{hash_map::Entry, HashMap};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use hisyocode_core::text::links::Link;
use ring::{digest, hmac, rand::{SecureRandom, SystemRandom}};
use serde::{Deserialize, Serialize};

pub const PATH: &str = "/link/identity";
pub(crate) const AUTH_SCHEME: &str = "LinkHmac ";
const WINDOW_SECS: u64 = 120;

#[derive(Serialize, Deserialize)]
pub struct Challenge {
    nonce: String,
    selector: String,
}

#[derive(Serialize, Deserialize)]
pub struct Proof {
    tag: String,
}

fn key(digest_hex: &[u8]) -> hmac::Key {
    hmac::Key::new(hmac::HMAC_SHA256, digest_hex)
}

fn token_key(token: &str) -> hmac::Key {
    key(sha256_hex(token.as_bytes()).as_bytes())
}

fn sha256_hex(bytes: &[u8]) -> String {
    digest::digest(&digest::SHA256, bytes).as_ref().iter()
        .map(|byte| format!("{byte:02x}")).collect()
}

fn nonce() -> Result<String, String> {
    let mut bytes = [0; 32];
    SystemRandom::new().fill(&mut bytes).map_err(|_| "乱数を取得できません")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

fn input(purpose: &str, nonce: &str) -> String {
    format!("hisyocode/link-identity/v1/{purpose}/{nonce}")
}

impl Challenge {
    pub fn new(token: &str) -> Result<Self, String> {
        let nonce = nonce()?;
        let selector = hmac::sign(&token_key(token), input("selector", &nonce).as_bytes());
        Ok(Self { nonce, selector: URL_SAFE_NO_PAD.encode(selector.as_ref()) })
    }

    pub fn prove(&self, links: &[Link]) -> Option<Proof> {
        if self.nonce.len() != 43 || self.selector.len() != 43
            || URL_SAFE_NO_PAD.decode(&self.nonce).ok()?.len() != 32 {
            return None;
        }
        let selector = URL_SAFE_NO_PAD.decode(&self.selector).ok()?;
        let message = input("selector", &self.nonce);
        let key = links.iter().map(|link| key(link.digest.as_bytes()))
            .find(|key| hmac::verify(key, message.as_bytes(), &selector).is_ok())?;
        let tag = hmac::sign(&key, input("proof", &self.nonce).as_bytes());
        Some(Proof { tag: URL_SAFE_NO_PAD.encode(tag.as_ref()) })
    }

    pub fn verifies(&self, token: &str, proof: &Proof) -> bool {
        URL_SAFE_NO_PAD.decode(&proof.tag).is_ok_and(|tag| {
            hmac::verify(&token_key(token), input("proof", &self.nonce).as_bytes(), &tag).is_ok()
        })
    }
}

fn request_input(method: &str, target: &str, timestamp: &str, nonce: &str, body: &[u8]) -> String {
    format!("hisyocode/link-request/v1\n{method}\n{target}\n{timestamp}\n{nonce}\n{}", sha256_hex(body))
}

pub fn authorization(token: &str, method: &str, target: &str, body: &[u8]) -> Result<String, String> {
    authorization_at(token, method, target, body, SystemTime::now())
}

pub(crate) fn authorization_at(
    token: &str, method: &str, target: &str, body: &[u8], now: SystemTime,
) -> Result<String, String> {
    let timestamp = now.duration_since(UNIX_EPOCH).map_err(|_| "PC の時刻を確認")?.as_secs().to_string();
    let nonce = nonce()?;
    let key = token_key(token);
    let selector = hmac::sign(&key, input("selector", &nonce).as_bytes());
    let message = request_input(method, target, &timestamp, &nonce, body);
    let tag = hmac::sign(&key, message.as_bytes());
    Ok(format!("{AUTH_SCHEME}{timestamp}.{nonce}.{}.{}",
        URL_SAFE_NO_PAD.encode(selector.as_ref()), URL_SAFE_NO_PAD.encode(tag.as_ref())))
}

pub(crate) fn upgrade_authorization(
    request: &tungstenite::handshake::client::Request, token: &str, signed: bool,
) -> Result<tungstenite::http::HeaderValue, String> {
    let value = if signed {
        let target = request.uri().path_and_query().ok_or("接続先を確認")?;
        authorization(token, request.method().as_str(), target.as_str(), b"")?
    } else {
        format!("Bearer {token}")
    };
    let mut header = tungstenite::http::HeaderValue::from_str(&value).map_err(|_| "接続情報を確認")?;
    header.set_sensitive(true);
    Ok(header)
}

#[derive(Default)]
pub(crate) struct UsedNonces(Mutex<HashMap<[u8; 32], u64>>);

impl UsedNonces {
    pub(crate) fn authenticate(
        &self, signature: &str, request: &crate::http::HttpRequest, now: SystemTime,
        links: &[Link],
    ) -> Option<String> {
        let now = now.duration_since(UNIX_EPOCH).ok()?.as_secs();
        let (timestamp, rest) = signature.split_once('.')?;
        let (nonce, rest) = rest.split_once('.')?;
        let (selector, tag) = rest.split_once('.')?;
        let seconds: u64 = timestamp.parse().ok()?;
        if now.abs_diff(seconds) > WINDOW_SECS || nonce.len() != 43 || selector.len() != 43 || tag.len() != 43 {
            return None;
        }
        let nonce_bytes: [u8; 32] = URL_SAFE_NO_PAD.decode(nonce).ok()?.try_into().ok()?;
        let selector = URL_SAFE_NO_PAD.decode(selector).ok()?;
        let tag = URL_SAFE_NO_PAD.decode(tag).ok()?;
        let selection = input("selector", nonce);
        let (link, key) = links.iter().find_map(|link| {
            let key = key(link.digest.as_bytes());
            hmac::verify(&key, selection.as_bytes(), &selector).ok()?;
            Some((link, key))
        })?;
        let target = match &request.query {
            Some(query) => format!("{}?{query}", request.path),
            None => request.path.clone(),
        };
        let message = request_input(&request.method, &target, timestamp, nonce, &request.body);
        hmac::verify(&key, message.as_bytes(), &tag).ok()?;

        let mut used = self.0.lock().unwrap_or_else(|error| error.into_inner());
        used.retain(|_, expires| *expires >= now);
        if let Entry::Vacant(entry) = used.entry(nonce_bytes) {
            entry.insert(seconds.saturating_add(WINDOW_SECS));
            Some(link.id.clone())
        } else {
            None
        }
    }
}
