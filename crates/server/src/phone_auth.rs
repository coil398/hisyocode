use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

static DEVICES: Mutex<()> = Mutex::new(());
static REVISION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub fn revision() -> u64 {
    REVISION.load(std::sync::atomic::Ordering::Acquire)
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Device {
    pub id: String,
    pub name: String,
    digest: String,
    #[serde(default)]
    pub kind: Option<DeviceKind>,
    #[serde(default)]
    pub last_seen: Option<u64>,
    #[serde(default)]
    pub(crate) push_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) web_push: Option<crate::web_push::Subscription>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DeviceKind {
    Web,
    App,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Paired {
    pub device_id: String,
    pub computer_name: String,
    pub token: String,
}

fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode/phone-devices.json")
}

fn load(home: &Path) -> Result<Vec<Device>, String> {
    match std::fs::read(path(home)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "端末一覧を読めません".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err("端末一覧を読めません".into()),
    }
}

fn update<T>(home: &Path, edit: impl FnOnce(&mut Vec<Device>) -> T) -> Result<T, String> {
    let _guard = DEVICES.lock().unwrap_or_else(|error| error.into_inner());
    let mut devices = load(home)?;
    let out = edit(&mut devices);
    save(home, &devices)?;
    Ok(out)
}

fn save(home: &Path, devices: &[Device]) -> Result<(), String> {
    let dir = home.join(".hisyocode");
    let bytes = serde_json::to_vec(devices).map_err(|_| "端末一覧を保存できません")?;
    hisyocode_core::events::ensure_dir(&dir).map_err(|_| "端末一覧を保存できません")?;
    hisyocode_core::events::save_atomic(&dir, &path(home), &bytes)
        .map_err(|_| "端末一覧を保存できません")?;
    REVISION.fetch_add(1, std::sync::atomic::Ordering::Release);
    Ok(())
}

pub fn list(home: &Path) -> Result<Vec<Device>, String> {
    let _guard = DEVICES.lock().unwrap_or_else(|error| error.into_inner());
    load(home)
}

fn digest(token: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(token.as_bytes()))
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs()
}

pub(crate) fn issue(home: &Path, name: String, computer_name: String, kind: DeviceKind) -> Result<Paired, String> {
    let mut bytes = [0; 32];
    crate::pairing::read_entropy(&mut bytes);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    let device_id = uuid::Uuid::new_v4().to_string();
    update(home, |devices| {
        devices.push(Device {
            id: device_id.clone(),
            name,
            digest: digest(&token),
            kind: Some(kind),
            last_seen: Some(now_secs()),
            push_token: None,
            web_push: None,
        });
    })?;
    Ok(Paired {
        device_id,
        computer_name,
        token,
    })
}

pub(crate) fn authenticate(home: &Path, token: &str, kind: DeviceKind) -> Option<String> {
    if token.len() != 43 {
        return None;
    }
    let digest = digest(token);
    let _guard = DEVICES.lock().unwrap_or_else(|error| error.into_inner());
    let mut devices = load(home).ok()?;
    let device = devices.iter_mut().find(|device| device.digest == digest)?;
    let id = device.id.clone();
    let now = now_secs();
    // Requests arrive continuously while a thread is open.
    if device.kind != Some(kind) || device.last_seen.is_none_or(|seen| now.saturating_sub(seen) >= 60) {
        device.kind = Some(kind);
        device.last_seen = Some(now);
        if let Err(error) = save(home, &devices) {
            hisyocode_core::dlog::err("phone.last_seen", &error);
        }
    }
    Some(id)
}

pub(crate) fn register_push(home: &Path, id: &str, token: Option<String>) -> Result<(), String> {
    update(home, |devices| {
        let Some(device) = devices.iter_mut().find(|device| device.id == id) else {
            return Err("unauthorized".into());
        };
        device.push_token = token;
        Ok(())
    })?
}

pub fn revoke(home: &Path, id: &str) -> Result<(), String> {
    update(home, |devices| devices.retain(|device| device.id != id))
}

pub(crate) fn register_web_push(
    home: &Path,
    id: &str,
    subscription: Option<crate::web_push::Subscription>,
) -> Result<(), String> {
    update(home, |devices| {
        let device = devices.iter_mut().find(|device| device.id == id).ok_or("unauthorized")?;
        device.web_push = subscription;
        Ok(())
    })?
}

pub(crate) fn clear_web_push_if_current(
    home: &Path,
    id: &str,
    subscription: &crate::web_push::Subscription,
) -> Result<(), String> {
    update(home, |devices| {
        if let Some(device) = devices
            .iter_mut()
            .find(|device| device.id == id && device.web_push.as_ref() == Some(subscription))
        {
            device.web_push = None;
        }
    })
}

pub(crate) fn clear_push_if_current(home: &Path, id: &str, token: &str) -> Result<(), String> {
    update(home, |devices| {
        if let Some(device) = devices
            .iter_mut()
            .find(|device| device.id == id && device.push_token.as_deref() == Some(token))
        {
            device.push_token = None;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn existing_device_keeps_its_token_and_records_metadata_on_next_use() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(path(home.path()).parent().unwrap()).unwrap();
        let token = "a".repeat(43);
        let legacy = serde_json::json!([{ "id": "phone", "name": "iPhone", "digest": digest(&token) }]);
        std::fs::write(path(home.path()), legacy.to_string()).unwrap();
        let devices = list(home.path()).unwrap();
        assert!(devices[0].kind.is_none() && devices[0].last_seen.is_none());
        assert_eq!(authenticate(home.path(), &token, DeviceKind::Web).as_deref(), Some("phone"));
        let devices = list(home.path()).unwrap();
        assert!(devices[0].kind == Some(DeviceKind::Web) && devices[0].last_seen.is_some());
    }
}
