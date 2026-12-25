use std::fs::OpenOptions;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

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
    pub(crate) web_push: Option<crate::phone::web_push::Subscription>,
    #[serde(default)]
    pub notifications: NotificationFilters,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub(crate) live_activities: std::collections::BTreeMap<String, LiveActivity>,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum NoticeKind {
    Completed,
    Failed,
    WaitingApproval,
}

impl NoticeKind {
    pub const ALL: [Self; 3] = [Self::Completed, Self::Failed, Self::WaitingApproval];

    pub(crate) fn from_status(status: &str) -> Option<Self> {
        match status {
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "waitingApproval" => Some(Self::WaitingApproval),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Completed => "完了の通知",
            Self::Failed => "失敗の通知",
            Self::WaitingApproval => "承認待ちの通知",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct NotificationFilters {
    completed: bool,
    failed: bool,
    waiting_approval: bool,
}

impl Default for NotificationFilters {
    fn default() -> Self {
        Self { completed: true, failed: true, waiting_approval: true }
    }
}

impl NotificationFilters {
    pub fn enabled(self, kind: NoticeKind) -> bool {
        match kind {
            NoticeKind::Completed => self.completed,
            NoticeKind::Failed => self.failed,
            NoticeKind::WaitingApproval => self.waiting_approval,
        }
    }
}

impl Device {
    pub fn notifications_registered(&self) -> bool {
        self.web_push.is_some() || self.push_token.is_some()
    }

    pub(crate) fn allows_notice(&self, status: &str) -> bool {
        NoticeKind::from_status(status).is_some_and(|kind| self.notifications.enabled(kind))
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct LiveActivity {
    pub token: String,
    #[serde(default)]
    pub ending: bool,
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
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|_| "端末一覧を読めませんでした".into()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(_) => Err("端末一覧を読めませんでした".into()),
    }
}

fn update<T>(home: &Path, edit: impl FnOnce(&mut Vec<Device>) -> T) -> Result<T, String> {
    let dir = home.join(".hisyocode");
    let lease_error = "端末一覧の更新を確保できませんでした";
    hisyocode_core::events::ensure_dir(&dir).map_err(|_| lease_error)?;
    let lease = OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(dir.join("phone-devices.lease")).map_err(|_| lease_error)?;
    lease.lock().map_err(|_| lease_error)?;
    let mut devices = load(home)?;
    let out = edit(&mut devices);
    let bytes = serde_json::to_vec(&devices).map_err(|_| "端末一覧を保存できませんでした")?;
    hisyocode_core::events::save_atomic(&dir, &path(home), &bytes)
        .map_err(|_| "端末一覧を保存できませんでした")?;
    REVISION.fetch_add(1, std::sync::atomic::Ordering::Release);
    Ok(out)
}

pub fn list(home: &Path) -> Result<Vec<Device>, String> {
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
            notifications: NotificationFilters::default(),
            live_activities: Default::default(),
        });
    })?;
    Ok(Paired {
        device_id,
        computer_name,
        token,
    })
}

/// Give a paired device a new token. The previous token stops working.
pub(crate) fn reissue(home: &Path, id: &str, computer_name: String) -> Result<Paired, String> {
    let mut bytes = [0; 32];
    crate::pairing::read_entropy(&mut bytes);
    let token = URL_SAFE_NO_PAD.encode(bytes);
    update(home, |devices| {
        let device = devices.iter_mut().find(|device| device.id == id).ok_or("unauthorized")?;
        device.digest = digest(&token);
        device.last_seen = Some(now_secs());
        Ok::<_, String>(())
    })??;
    Ok(Paired { device_id: id.to_owned(), computer_name, token })
}

pub(crate) fn authenticate(home: &Path, token: &str, kind: DeviceKind) -> Option<String> {
    if token.len() != 43 {
        return None;
    }
    let digest = digest(token);
    let device = load(home).ok()?.into_iter().find(|device| device.digest == digest)?;
    let now = now_secs();
    // Requests arrive continuously while a thread is open.
    if device.kind != Some(kind) || device.last_seen.is_none_or(|seen| now.saturating_sub(seen) >= 60) {
        match update(home, |devices| {
            let current = devices.iter_mut().find(|current| current.digest == digest)?;
            current.kind = Some(kind);
            current.last_seen = Some(now_secs());
            Some(())
        }) {
            Ok(found) => found?,
            Err(error) => hisyocode_core::dlog::err("phone.last_seen", &error),
        }
    }
    Some(device.id)
}

pub(crate) fn get(home: &Path, id: &str) -> Result<Device, String> {
    list(home)?.into_iter().find(|device| device.id == id).ok_or_else(|| "unauthorized".into())
}

pub fn set_notification(home: &Path, id: &str, kind: NoticeKind, enabled: bool) -> Result<NotificationFilters, String> {
    update(home, |devices| {
        let device = devices.iter_mut().find(|device| device.id == id).ok_or("unauthorized")?;
        let filters = &mut device.notifications;
        match kind {
            NoticeKind::Completed => filters.completed = enabled,
            NoticeKind::Failed => filters.failed = enabled,
            NoticeKind::WaitingApproval => filters.waiting_approval = enabled,
        }
        Ok(*filters)
    })?
}

pub(crate) fn register_activity(home: &Path, id: &str, key: String, token: Option<String>) -> Result<(), String> {
    update(home, |devices| {
        let device = devices.iter_mut().find(|device| device.id == id).ok_or("unauthorized")?;
        match token {
            Some(token) => { device.live_activities.insert(key, LiveActivity { token, ending: false }); }
            None => {
                if let Some(activity) = device.live_activities.get_mut(&key) {
                    activity.ending = true;
                }
            }
        }
        Ok(())
    })?
}

pub(crate) fn clear_activity_if_current(home: &Path, id: &str, key: &str, activity: &LiveActivity) -> Result<(), String> {
    update(home, |devices| {
        if let Some(device) = devices.iter_mut().find(|device| device.id == id) {
            if device.live_activities.get(key) == Some(activity) {
                device.live_activities.remove(key);
            }
        }
    })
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
    subscription: Option<crate::phone::web_push::Subscription>,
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
    subscription: &crate::phone::web_push::Subscription,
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
    fn notification_updates_share_a_lease_across_processes() {
        use std::io::BufRead;
        use std::process::{Command, Stdio};

        let home = tempfile::tempdir().unwrap();
        let device = issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
        let (mut child, _stdout) = update(home.path(), |devices| {
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", concat!(module_path!(), "::notification_update_child").trim_start_matches(concat!(env!("CARGO_CRATE_NAME"), "::")), "--ignored", "--nocapture"])
                .env("HISYOCODE_TEST_DEVICES_HOME", home.path())
                .env("HISYOCODE_TEST_DEVICE_ID", &device.device_id)
                .stdout(Stdio::piped())
                .spawn().unwrap();
            let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
            assert!((&mut stdout).lines().any(|line| line.unwrap().contains("device lease held")));
            devices[0].notifications.completed = false;
            (child, stdout)
        }).unwrap();
        assert!(child.wait().unwrap().success());
        let saved = get(home.path(), &device.device_id).unwrap();
        assert!(!saved.notifications.enabled(NoticeKind::Completed));
        assert!(!saved.notifications.enabled(NoticeKind::Failed));
        assert!(saved.notifications.enabled(NoticeKind::WaitingApproval));
    }

    #[test]
    #[ignore = "subprocess of notification_updates_share_a_lease_across_processes"]
    fn notification_update_child() {
        use std::io::Write;

        let home = PathBuf::from(std::env::var_os("HISYOCODE_TEST_DEVICES_HOME").unwrap());
        let id = std::env::var("HISYOCODE_TEST_DEVICE_ID").unwrap();
        let lease = OpenOptions::new().read(true).write(true)
            .open(home.join(".hisyocode/phone-devices.lease")).unwrap();
        assert!(matches!(lease.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        println!("device lease held");
        std::io::stdout().flush().unwrap();
        set_notification(&home, &id, NoticeKind::Failed, false).unwrap();
    }

    #[test]
    fn notification_filters_persist_independently_for_both_device_kinds() {
        let home = tempfile::tempdir().unwrap();
        let web = issue(home.path(), "Safari".into(), "PC".into(), DeviceKind::Web).unwrap();
        let app = issue(home.path(), "iPhone".into(), "PC".into(), DeviceKind::App).unwrap();
        let kinds = ["completed", "failed", "waitingApproval"];
        for (kind, disabled) in NoticeKind::ALL.into_iter().zip(kinds) {
            for (device, other) in [(&web, &app), (&app, &web)] {
                set_notification(home.path(), &device.device_id, kind, false).unwrap();
                let saved = get(home.path(), &device.device_id).unwrap();
                let other = get(home.path(), &other.device_id).unwrap();
                for status in kinds {
                    assert_eq!(saved.allows_notice(status), status != disabled);
                    assert!(other.allows_notice(status));
                }
                assert!(!saved.allows_notice("unread"));
                set_notification(home.path(), &device.device_id, kind, true).unwrap();
                assert!(get(home.path(), &device.device_id).unwrap().allows_notice(disabled));
            }
        }
    }

    #[test]
    fn existing_device_keeps_its_token_and_records_metadata_on_next_use() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(path(home.path()).parent().unwrap()).unwrap();
        let token = "a".repeat(43);
        let legacy = serde_json::json!([{ "id": "phone", "name": "iPhone", "digest": digest(&token) }]);
        std::fs::write(path(home.path()), legacy.to_string()).unwrap();
        let devices = list(home.path()).unwrap();
        assert!(devices[0].kind.is_none() && devices[0].last_seen.is_none());
        assert!(NoticeKind::ALL.into_iter().all(|kind| devices[0].notifications.enabled(kind)));
        assert_eq!(authenticate(home.path(), &token, DeviceKind::Web).as_deref(), Some("phone"));
        let devices = list(home.path()).unwrap();
        assert!(devices[0].kind == Some(DeviceKind::Web) && devices[0].last_seen.is_some());
    }
}
