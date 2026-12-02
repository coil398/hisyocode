use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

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

#[derive(Default)]
pub(crate) struct Sender {
    session: Option<PushSession>,
    web: crate::web_push::Sender,
}

struct PushSession {
    config: Config,
    client: reqwest::blocking::Client,
    bearer: String,
    issued_at: u64,
}

impl Sender {
    pub fn send(&mut self, home: &Path, notices: Vec<Notice>, stop: &AtomicBool) {
        if notices.is_empty() {
            return;
        }
        let Ok(devices) = crate::phone_auth::list(home) else {
            return;
        };
        self.web.send(home, &devices, &notices, stop);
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
        let host = if session.config.sandbox {
            "api.sandbox.push.apple.com"
        } else {
            "api.push.apple.com"
        };
        for device in devices {
            let Some(token) = &device.push_token else {
                continue;
            };
            for notice in notices.iter().filter(|notice| notice.status != "unread") {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                let title = match notice.status {
                    "waitingApproval" => "承認待ち",
                    "failed" => "失敗",
                    _ => "完了",
                };
                let url = format!("https://{host}/3/device/{token}");
                let details: String = notice.title.chars().take(120).collect();
                let body = json!({
                    "aps": { "alert": { "title": title, "body": details }, "sound": "default" },
                    "deviceId": device.id,
                    "threadKey": notice.key,
                });
                let result = session
                    .client
                    .post(url)
                    .bearer_auth(&session.bearer)
                    .header("apns-topic", &session.config.bundle_id)
                    .header("apns-push-type", "alert")
                    .header("apns-expiration", "0")
                    .header("content-type", "application/json")
                    .body(body.to_string())
                    .send();
                match result {
                    Ok(response) => {
                        let status = response.status();
                        hisyocode_core::dlog::kv(
                            "phone.apns",
                            &[("status", &status.as_u16().to_string())],
                        );
                        if status.as_u16() == 410 {
                            let _ =
                                crate::phone_auth::clear_push_if_current(home, &device.id, token);
                            break;
                        }
                    }
                    Err(_) => hisyocode_core::dlog::err("phone.apns", "HTTP/2 request failed"),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
