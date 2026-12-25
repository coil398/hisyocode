use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use ring::{rand::SystemRandom, signature};
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Config {
    pub key_path: PathBuf,
    pub key_id: String,
    pub team_id: String,
    pub bundle_id: String,
    pub sandbox: bool,
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode/phone-apns.json")
}

pub fn configured(home: &Path) -> bool {
    path(home).is_file()
}

fn load(home: &Path) -> Option<Config> {
    serde_json::from_slice(&std::fs::read(path(home)).ok()?).ok()
}

pub fn import(home: &Path, source: &Path) -> Result<(), String> {
    let bytes = std::fs::read(source).map_err(|_| "APNs 設定を読めません")?;
    let config: Config = serde_json::from_slice(&bytes).map_err(|_| "APNs 設定の形式が違います")?;
    if !config.key_path.is_absolute()
        || config.bundle_id.is_empty()
        || !config
            .bundle_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b".-".contains(&byte))
        || [&config.key_id, &config.team_id]
            .iter()
            .any(|id| id.len() != 10 || !id.bytes().all(|byte| byte.is_ascii_alphanumeric()))
    {
        return Err("APNs 設定を確認".into());
    }
    signing_key(&config)?;
    let dir = home.join(".hisyocode");
    hisyocode_core::events::ensure_dir(&dir).map_err(|_| "APNs 設定を保存できません")?;
    let data = serde_json::to_vec(&config).map_err(|_| "APNs 設定を保存できません")?;
    hisyocode_core::events::save_atomic(&dir, &path(home), &data)
        .map_err(|_| "APNs 設定を保存できません".into())
}

pub fn disable(home: &Path) -> Result<(), String> {
    match std::fs::remove_file(path(home)) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => Err("APNs 設定を解除できません".into()),
    }
}

fn signing_key(config: &Config) -> Result<signature::EcdsaKeyPair, &'static str> {
    let pem = std::fs::read_to_string(&config.key_path).map_err(|_| "APNs キーを読めません")?;
    let body: String = pem
        .lines()
        .filter(|line| !line.starts_with("-----"))
        .map(str::trim)
        .collect();
    let der = base64::engine::general_purpose::STANDARD
        .decode(body)
        .map_err(|_| "APNs キーの形式が違います")?;
    signature::EcdsaKeyPair::from_pkcs8(
        &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
        &der,
        &SystemRandom::new(),
    )
    .map_err(|_| "APNs キーの形式が違います")
}

fn sign(config: &Config, now: u64) -> Result<String, &'static str> {
    let key = signing_key(config)?;
    let header = json!({ "alg": "ES256", "kid": config.key_id });
    let claims = json!({ "iss": config.team_id, "iat": now });
    let message = format!(
        "{}.{}",
        URL_SAFE_NO_PAD.encode(header.to_string()),
        URL_SAFE_NO_PAD.encode(claims.to_string())
    );
    let signature = key
        .sign(&SystemRandom::new(), message.as_bytes())
        .map_err(|_| "APNs 署名に失敗")?;
    Ok(format!(
        "{message}.{}",
        URL_SAFE_NO_PAD.encode(signature.as_ref())
    ))
}

pub(crate) struct Notice {
    pub key: String,
    pub thread_id: Option<String>,
    pub title: String,
    pub status: &'static str,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Progress {
    pub phase: &'static str,
    pub started_at_ms: Option<u64>,
    pub approval_count: usize,
    pub commands: usize,
    pub files: usize,
}

impl Progress {
    pub fn active(&self) -> bool {
        matches!(self.phase, "starting" | "running" | "waitingApproval")
    }
}

pub(crate) type ActivityStates = HashMap<String, Progress>;

fn activity_payload(progress: &Progress, ending: bool, now: u64) -> serde_json::Value {
    json!({ "aps": {
        "timestamp": now,
        "event": if ending { "end" } else { "update" },
        "content-state": progress,
    } })
}

#[derive(Default)]
pub(crate) struct Sender {
    session: Option<PushSession>,
    web: crate::phone::web_push::Sender,
    activity_delivery: HashMap<(String, String), (String, ActivityDelivery)>,
}

enum ActivityDelivery {
    Sent { progress: Progress, ending: bool },
    Rejected,
    Retry { at: Instant, delay: Duration },
}

#[derive(Debug, PartialEq, Eq)]
enum ActivityResult {
    Delivered,
    InvalidToken,
    Retry,
}

fn activity_result(status: Option<u16>, reason: Option<&str>) -> ActivityResult {
    match (status, reason) {
        (Some(200), _) => ActivityResult::Delivered,
        (Some(410), _)
        | (_, Some("BadDeviceToken" | "Unregistered" | "DeviceTokenNotForTopic" | "ExpiredToken")) => {
            ActivityResult::InvalidToken
        }
        _ => ActivityResult::Retry,
    }
}

impl ActivityDelivery {
    fn should_send(&self, progress: &Progress, ending: bool, now: Instant) -> bool {
        match self {
            Self::Sent { progress: sent, ending: sent_end } => progress != sent || ending != *sent_end,
            Self::Rejected => false,
            Self::Retry { at, .. } => now >= *at,
        }
    }

    fn retry_delay(previous: Option<&Self>) -> Duration {
        match previous {
            Some(Self::Retry { delay, .. }) => (*delay * 2).min(Duration::from_secs(300)),
            _ => Duration::from_secs(5),
        }
    }
}

struct PushSession {
    config: Config,
    client: reqwest::blocking::Client,
    bearer: String,
    issued_at: u64,
}

impl Sender {
    pub fn send(&mut self, home: &Path, notices: Vec<Notice>, states: &ActivityStates, stop: &AtomicBool) {
        if notices.is_empty() && states.is_empty() {
            return;
        }
        let Ok(devices) = crate::phone::phone_auth::list(home) else {
            return;
        };
        if !notices.is_empty() {
            self.web.send(home, &devices, &notices, stop);
        }
        self.activity_delivery.retain(|(id, key), (token, _)| devices.iter().any(|device| {
            device.id == *id && device.live_activities.get(key).is_some_and(|activity| activity.token == *token)
        }));
        let has_alerts = !notices.is_empty() && devices.iter().any(|device| device.push_token.is_some());
        if !has_alerts && states.is_empty() {
            return;
        }
        let Some(config) = load(home) else {
            self.session = None;
            return;
        };
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        if self.session.as_ref().is_none_or(|session| {
            session.config != config || now < session.issued_at || now - session.issued_at >= 3000
        }) {
            let bearer = match sign(&config, now) {
                Ok(bearer) => bearer,
                Err(error) => {
                    hisyocode_core::dlog::err("phone.apns.sign", error);
                    return;
                }
            };
            let client = match reqwest::blocking::Client::builder()
                .https_only(true)
                .http2_prior_knowledge()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(5))
                .build()
            {
                Ok(client) => client,
                Err(_) => {
                    hisyocode_core::dlog::err("phone.apns", "HTTP/2 client unavailable");
                    return;
                }
            };
            self.session = Some(PushSession {
                config,
                client,
                bearer,
                issued_at: now,
            });
        }
        let Some(session) = self.session.as_ref() else {
            return;
        };
        for device in devices {
            if let Some(token) = &device.push_token {
                for notice in &notices {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    if !crate::phone::phone_auth::get(home, &device.id).is_ok_and(|current| {
                        current.push_token.as_ref() == Some(token) && current.allows_notice(notice.status)
                    }) {
                        continue;
                    }
                    let title = match notice.status {
                        "waitingApproval" => "承認を待っています",
                        "failed" => "失敗しました",
                        _ => "完了しました",
                    };
                    let details: String = notice.title.chars().take(120).collect();
                    let body = json!({
                        "aps": { "alert": { "title": title, "body": details }, "sound": "default" },
                        "deviceId": device.id,
                        "threadKey": notice.key,
                    });
                    if session.send(&device.id, token, "alert", &session.config.bundle_id, "10", body).0 == Some(410) {
                        if let Err(error) = crate::phone::phone_auth::clear_push_if_current(home, &device.id, token) {
                            hisyocode_core::dlog::err("phone.apns.clear", &error);
                        }
                        break;
                    }
                }
            }

            for (key, activity) in &device.live_activities {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let Some(progress) = states.get(key) else { continue };
                let ending = activity.ending || !progress.active();
                let sent_key = (device.id.clone(), key.clone());
                let previous = self.activity_delivery.get(&sent_key).map(|(_, delivery)| delivery);
                if previous.is_none_or(|delivery| delivery.should_send(progress, ending, Instant::now())) {
                    if !crate::phone::phone_auth::get(home, &device.id).is_ok_and(|current| {
                        current.live_activities.get(key) == Some(activity)
                    }) {
                        continue;
                    }
                    let body = activity_payload(progress, ending, now);
                    let topic = format!("{}.push-type.liveactivity", session.config.bundle_id);
                    let (status, reason) = session.send(&device.id, &activity.token, "liveactivity", &topic,
                        if ending { "10" } else { "5" }, body);
                    let delivery = match activity_result(status, reason.as_deref()) {
                        ActivityResult::Delivered => ActivityDelivery::Sent { progress: progress.clone(), ending },
                        ActivityResult::InvalidToken => ActivityDelivery::Rejected,
                        ActivityResult::Retry => {
                            let delay = ActivityDelivery::retry_delay(previous);
                            hisyocode_core::dlog::kv("phone.apns.activity_retry", &[
                                ("device", &device.id), ("retry_in_s", &delay.as_secs().to_string()),
                            ]);
                            ActivityDelivery::Retry { at: Instant::now() + delay, delay }
                        }
                    };
                    self.activity_delivery.insert(sent_key.clone(), (activity.token.clone(), delivery));
                }
                if self.activity_delivery.get(&sent_key).is_some_and(|(_, delivery)| {
                    matches!(delivery, ActivityDelivery::Rejected | ActivityDelivery::Sent { ending: true, .. })
                }) {
                    match crate::phone::phone_auth::clear_activity_if_current(home, &device.id, key, activity) {
                        Ok(()) => {}
                        Err(error) => hisyocode_core::dlog::err("phone.apns.activity_clear", &error),
                    }
                }
            }
        }
    }
}

impl PushSession {
    fn send(&self, device: &str, token: &str, push_type: &str, topic: &str, priority: &str, body: serde_json::Value) -> (Option<u16>, Option<String>) {
        let host = if self.config.sandbox { "api.sandbox.push.apple.com" } else { "api.push.apple.com" };
        let started = std::time::Instant::now();
        let result = self.client.post(format!("https://{host}/3/device/{token}"))
            .bearer_auth(&self.bearer)
            .header("apns-topic", topic)
            .header("apns-push-type", push_type)
            .header("apns-priority", priority)
            .header("apns-expiration", "0")
            .header("content-type", "application/json")
            .body(body.to_string())
            .send();
        match result {
            Ok(response) => {
                let status = response.status().as_u16();
                #[derive(Deserialize)]
                struct Rejection { reason: String }
                let reason = if status == 200 { None } else {
                    serde_json::from_reader::<_, Rejection>(response).ok().map(|response| response.reason)
                };
                hisyocode_core::dlog::kv("phone.apns", &[
                    ("device", device), ("type", push_type), ("status", &status.to_string()),
                    ("reason", reason.as_deref().unwrap_or("")),
                    ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                ]);
                (Some(status), reason)
            }
            Err(_) => {
                hisyocode_core::dlog::err("phone.apns", "HTTP/2 request failed");
                (None, None)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn activity_rejections_retire_invalid_tokens_and_retry_transient_errors() {
        for reason in ["BadDeviceToken", "Unregistered", "DeviceTokenNotForTopic", "ExpiredToken"] {
            assert_eq!(activity_result(Some(400), Some(reason)), ActivityResult::InvalidToken);
        }
        assert_eq!(activity_result(Some(400), Some("TopicDisallowed")), ActivityResult::Retry);
        assert_eq!(activity_result(Some(403), Some("Forbidden")), ActivityResult::Retry);
        assert_eq!(activity_result(Some(410), None), ActivityResult::InvalidToken);
        assert_eq!(activity_result(Some(200), None), ActivityResult::Delivered);
        for status in [None, Some(429), Some(500), Some(503)] {
            assert_eq!(activity_result(status, None), ActivityResult::Retry);
        }
        assert_eq!(activity_result(Some(403), Some("ExpiredProviderToken")), ActivityResult::Retry);
    }

    #[test]
    fn activity_backoff_survives_progress_changes_and_an_end_request() {
        let now = Instant::now();
        let progress = Progress { phase: "running", ..Progress::default() };
        let delay = ActivityDelivery::retry_delay(None);
        let first = ActivityDelivery::Retry { at: now + delay, delay };
        assert!(!first.should_send(&progress, false, now + Duration::from_secs(2)));
        assert!(!first.should_send(&Progress::default(), true, now + Duration::from_secs(4)));
        let retried = now + Duration::from_secs(5);
        assert!(first.should_send(&progress, false, retried));
        let delay = ActivityDelivery::retry_delay(Some(&first));
        let second = ActivityDelivery::Retry { at: retried + delay, delay };
        assert!(!second.should_send(&progress, false, retried + Duration::from_secs(9)));
        assert!(second.should_send(&progress, false, retried + Duration::from_secs(10)));
        assert!(!ActivityDelivery::Rejected.should_send(&progress, true, retried));
    }

    #[test]
    fn live_activity_update_and_end_include_current_progress_without_an_alert() {
        let progress = Progress {
            phase: "waitingApproval", started_at_ms: Some(1500), approval_count: 2, commands: 3, files: 4,
        };
        for (ending, event) in [(false, "update"), (true, "end")] {
            assert_eq!(activity_payload(&progress, ending, 7), json!({ "aps": {
                "timestamp": 7,
                "event": event,
                "content-state": {
                    "phase": "waitingApproval", "startedAtMs": 1500, "approvalCount": 2,
                    "commands": 3, "files": 4,
                }
            }}));
        }
        let progress = Progress { phase: "completed", ..progress };
        assert!(!progress.active());
        assert_eq!(activity_payload(&progress, true, 8)["aps"]["content-state"]["phase"], "completed");
    }

    #[test]
    fn apns_bearer_contains_a_valid_es256_signature() {
        use ring::signature::KeyPair;

        let home = tempfile::tempdir().unwrap();
        let der = signature::EcdsaKeyPair::generate_pkcs8(
            &signature::ECDSA_P256_SHA256_FIXED_SIGNING,
            &SystemRandom::new(),
        )
        .unwrap();
        let key_path = home.path().join("example.p8");
        let encoded = base64::engine::general_purpose::STANDARD.encode(der.as_ref());
        let pem_type = "PRIVATE KEY";
        std::fs::write(
            &key_path,
            format!("-----BEGIN {pem_type}-----\n{encoded}\n-----END {pem_type}-----\n"),
        )
        .unwrap();
        let config = Config {
            key_path,
            key_id: "KEY1234567".into(),
            team_id: "TEAM123456".into(),
            bundle_id: "example.phone".into(),
            sandbox: true,
        };
        let token = sign(&config, 1234).unwrap();
        let (message, signed) = token.rsplit_once('.').unwrap();
        let (header, claims) = message.split_once('.').unwrap();
        let decode = |value| -> serde_json::Value {
            serde_json::from_slice(&URL_SAFE_NO_PAD.decode(value).unwrap()).unwrap()
        };
        assert_eq!(decode(header), json!({"alg":"ES256","kid":"KEY1234567"}));
        assert_eq!(decode(claims), json!({"iss":"TEAM123456","iat":1234}));
        let public_key = signing_key(&config).unwrap();
        let key = signature::UnparsedPublicKey::new(
            &signature::ECDSA_P256_SHA256_FIXED,
            public_key.public_key().as_ref(),
        );
        key.verify(message.as_bytes(), &URL_SAFE_NO_PAD.decode(signed).unwrap())
            .unwrap();
    }
}
