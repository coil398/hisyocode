//! Browser subscriptions share the phone device ledger and notice source.
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use web_push_native::{
    jwt_simple::algorithms::{ECDSAP256PublicKeyLike, ES256KeyPair},
    p256::PublicKey,
    WebPushBuilder,
};

use crate::{phone::phone_auth, phone::phone_push::Notice};

const KEY_ERROR: &str = "通知の鍵を開けません";
const SUBSCRIPTION_ERROR: &str = "通知の登録に失敗";
const TTL: Duration = Duration::from_secs(3600);
static VAPID_KEY: Mutex<()> = Mutex::new(());

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
pub(crate) struct Subscription {
    endpoint: String,
    keys: Keys,
}

#[derive(Clone, PartialEq, Eq, Deserialize, Serialize)]
struct Keys {
    p256dh: String,
    auth: String,
}

impl Subscription {
    fn builder(&self) -> Result<WebPushBuilder, &'static str> {
        let error = SUBSCRIPTION_ERROR;
        let url = url::Url::parse(&self.endpoint).map_err(|_| error)?;
        let host = url.host_str().ok_or(error)?;
        // Never relay a request to an arbitrary URL supplied by a paired browser.
        let provider = host == "fcm.googleapis.com"
            || host == "updates.push.services.mozilla.com"
            || host.ends_with(".push.apple.com")
            || host.ends_with(".notify.windows.com");
        if !provider
            || url.scheme() != "https"
            || url.port().is_some()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
            || url.path() == "/"
            || self.endpoint.len() > 4096
        {
            return Err(error);
        }
        let endpoint = url.as_str().parse().map_err(|_| error)?;
        let point = URL_SAFE_NO_PAD
            .decode(&self.keys.p256dh)
            .map_err(|_| error)?;
        if point.len() != 65 {
            return Err(error);
        }
        let point = PublicKey::from_sec1_bytes(&point).map_err(|_| error)?;
        let auth = URL_SAFE_NO_PAD.decode(&self.keys.auth).map_err(|_| error)?;
        let auth: [u8; 16] = auth.try_into().map_err(|_| error)?;
        Ok(WebPushBuilder::new(endpoint, point, auth.into()).with_valid_duration(TTL))
    }
}

fn load_key(home: &Path) -> Result<ES256KeyPair, &'static str> {
    let _guard = VAPID_KEY.lock().unwrap_or_else(|error| error.into_inner());
    let dir = home.join(".hisyocode");
    let path = dir.join("web-push-vapid.key");
    match std::fs::read(&path) {
        Ok(bytes) => ES256KeyPair::from_bytes(&bytes).map_err(|_| KEY_ERROR),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            let key = ES256KeyPair::generate();
            hisyocode_core::events::ensure_dir(&dir).map_err(|_| KEY_ERROR)?;
            hisyocode_core::events::save_atomic(&dir, &path, &key.to_bytes())
                .map_err(|_| KEY_ERROR)?;
            Ok(key)
        }
        Err(_) => Err(KEY_ERROR),
    }
}

pub(crate) fn status(home: &Path, id: &str) -> Result<Value, String> {
    let device = phone_auth::list(home)?
        .into_iter()
        .find(|device| device.id == id)
        .ok_or("unauthorized")?;
    let key = load_key(home)?;
    let public = key.public_key().public_key().to_bytes_uncompressed();
    Ok(
        json!({ "publicKey": URL_SAFE_NO_PAD.encode(public), "registered": device.web_push.is_some() }),
    )
}

pub(crate) fn register(home: &Path, id: &str, body: &Value) -> Result<Value, String> {
    let subscription: Option<Subscription> =
        serde_json::from_value(body.get("subscription").cloned().ok_or("invalid request")?)
            .map_err(|_| SUBSCRIPTION_ERROR)?;
    if let Some(subscription) = &subscription {
        subscription.builder()?;
    }
    phone_auth::register_web_push(home, id, subscription)?;
    Ok(json!({ "ok": true }))
}

fn payload(notice: &Notice) -> Vec<u8> {
    let title = match notice.status {
        "waitingApproval" => "承認を待っています",
        "failed" => "失敗しました",
        "completed" => "完了しました",
        _ => "未読",
    };
    json!({
        "title": title,
        "body": notice.title.chars().take(120).collect::<String>(),
        "threadKey": notice.key,
        "threadId": notice.thread_id,
    })
    .to_string()
    .into_bytes()
}

#[derive(Default)]
pub(crate) struct Sender {
    client: Option<reqwest::blocking::Client>,
}

impl Sender {
    pub(crate) fn send(
        &mut self,
        home: &Path,
        devices: &[phone_auth::Device],
        notices: &[Notice],
        stop: &AtomicBool,
    ) {
        if !devices.iter().any(|device| device.web_push.is_some()) {
            return;
        }
        let key = match load_key(home) {
            Ok(key) => key,
            Err(error) => {
                hisyocode_core::dlog::err("phone.web_push.key", error);
                return;
            }
        };
        if self.client.is_none() {
            self.client = reqwest::blocking::Client::builder()
                .https_only(true)
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()
                .ok();
        }
        let Some(client) = &self.client else {
            hisyocode_core::dlog::err("phone.web_push", "HTTPS client unavailable");
            return;
        };
        for device in devices {
            let Some(subscription) = &device.web_push else {
                continue;
            };
            let Ok(builder) = subscription.builder() else {
                hisyocode_core::dlog::err("phone.web_push", "invalid subscription");
                continue;
            };
            let builder = builder.with_vapid(&key, "https://github.com/coil398/hisyocode");
            for notice in notices {
                let filter = web_notice_filter(notice.status);
                if !phone_auth::get(home, &device.id).is_ok_and(|current| {
                    current.web_push.as_ref() == Some(subscription) && current.allows_notice(filter)
                }) {
                    continue;
                }
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let Ok(request) = builder.build(payload(notice)) else {
                    hisyocode_core::dlog::err("phone.web_push", "could not build request");
                    continue;
                };
                let start = Instant::now();
                let (parts, body) = request.into_parts();
                let response = client
                    .post(parts.uri.to_string())
                    .headers(parts.headers)
                    .body(body)
                    .send();
                match response {
                    Ok(response) => {
                        let status = response.status().as_u16();
                        hisyocode_core::dlog::kv(
                            "phone.web_push",
                            &[
                                ("device", &device.id),
                                ("status", &status.to_string()),
                                ("elapsed_ms", &start.elapsed().as_millis().to_string()),
                            ],
                        );
                        if matches!(status, 404 | 410) {
                            if let Err(error) = phone_auth::clear_web_push_if_current(
                                home,
                                &device.id,
                                subscription,
                            ) {
                                hisyocode_core::dlog::err("phone.web_push.clear", &error);
                            }
                            break;
                        }
                    }
                    Err(_) => hisyocode_core::dlog::err("phone.web_push", "HTTPS request failed"),
                }
            }
        }
    }
}

fn web_notice_filter(status: &str) -> &str {
    if status == "unread" { "completed" } else { status }
}

#[cfg(test)]
pub(crate) fn test_subscription() -> Value {
    let secret = web_push_native::p256::SecretKey::from_slice(&[42; 32]).unwrap();
    json!({
        "endpoint": "https://web.push.apple.com/QAtest",
        "keys": {
            "p256dh": URL_SAFE_NO_PAD.encode(secret.public_key().to_sec1_bytes()),
            "auth": URL_SAFE_NO_PAD.encode([43; 16]),
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unread_uses_the_completion_filter_for_web_push() {
        use phone_auth::{DeviceKind, NoticeKind};

        let home = tempfile::tempdir().unwrap();
        let device = phone_auth::issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
        for enabled in [true, false] {
            phone_auth::set_notification(home.path(), &device.device_id, NoticeKind::Completed, enabled).unwrap();
            let saved = phone_auth::get(home.path(), &device.device_id).unwrap();
            assert_eq!(saved.allows_notice(web_notice_filter("unread")), enabled);
            assert!(saved.allows_notice(web_notice_filter("failed")));
        }
    }

    #[test]
    fn builds_signed_and_encrypted_notification_for_the_target_thread() {
        let home = tempfile::tempdir().unwrap();
        let key = load_key(home.path()).unwrap();
        let saved_key = load_key(home.path()).unwrap();
        assert_eq!(key.to_bytes(), saved_key.to_bytes());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = home.path().join(".hisyocode/web-push-vapid.key");
            assert_eq!(
                std::fs::metadata(file).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let subscription: Subscription = serde_json::from_value(test_subscription()).unwrap();
        let notice = Notice {
            key: "codex/session".into(),
            thread_id: Some("live-thread".into()),
            title: "テスト".into(),
            status: "waitingApproval",
        };
        let request = subscription
            .builder()
            .unwrap()
            .with_vapid(&key, "https://github.com/coil398/hisyocode")
            .build(payload(&notice))
            .unwrap();
        assert_eq!(request.uri().to_string(), subscription.endpoint);
        assert_eq!(request.headers()["ttl"], TTL.as_secs().to_string());
        assert_eq!(request.headers()["content-encoding"], "aes128gcm");
        let (jwt, public) = request.headers()["authorization"]
            .to_str()
            .unwrap()
            .strip_prefix("vapid t=")
            .unwrap()
            .split_once(", k=")
            .unwrap();
        let (signed, sig) = jwt.rsplit_once('.').unwrap();
        let public = URL_SAFE_NO_PAD.decode(public).unwrap();
        assert_eq!(
            public,
            key.public_key().public_key().to_bytes_uncompressed()
        );
        let signature = URL_SAFE_NO_PAD.decode(sig).unwrap();
        ring::signature::UnparsedPublicKey::new(&ring::signature::ECDSA_P256_SHA256_FIXED, public)
            .verify(signed.as_bytes(), &signature)
            .unwrap();
        let claims: Value = serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(signed.split_once('.').unwrap().1)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(claims["aud"], "https://web.push.apple.com");
        let secret = web_push_native::p256::SecretKey::from_slice(&[42; 32]).unwrap();
        let body =
            web_push_native::decrypt(request.into_body(), &secret, &[43; 16].into()).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({"title":"承認を待っています","body":"テスト","threadKey":"codex/session","threadId":"live-thread"})
        );
    }
}
