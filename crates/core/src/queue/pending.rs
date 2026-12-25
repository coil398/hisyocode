//! オフライン中のスレッド操作を後送する。`<base>/.hisyocode/pending.json`。

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::session::Timestamp;
use crate::threads::{MetaStore, ThreadKey, Undo};

const IO: &str = "pending file";
const CORRUPT: &str = "corrupt pending file";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PendingItem {
    pub id: String,
    pub at_ms: Timestamp,
    pub op: PendingOp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum PendingOp {
    Pin { key: ThreadKey },
    Unpin { key: ThreadKey },
    Settle { key: ThreadKey },
    Unsettle { key: ThreadKey },
    Snooze { key: ThreadKey, until: Timestamp },
    Wake { key: ThreadKey },
    Archive { key: ThreadKey },
    Unarchive { key: ThreadKey },
    Delete { key: ThreadKey },
    Rename { key: ThreadKey, title: String },
    SetPins { keys: Vec<ThreadKey> },
    MovePin { key: ThreadKey, target: ThreadKey, after: bool },
    SetOrders { keys: Vec<ThreadKey> },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQueue {
    pub version: u32,
    #[serde(default)]
    pub items: Vec<PendingItem>,
}

impl Default for PendingQueue {
    fn default() -> Self {
        Self { version: 1, items: Vec::new() }
    }
}

impl PendingQueue {
    pub fn load(base: &Path) -> Result<Self, &'static str> {
        let path = pending_path(base);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                return Ok(Self {
                    version: 1,
                    items: Vec::new(),
                });
            }
            Err(_) => return Err(CORRUPT),
        };
        if raw.trim().is_empty() {
            return Ok(Self {
                version: 1,
                items: Vec::new(),
            });
        }
        let queue: Self = serde_json::from_str(&raw).map_err(|_| CORRUPT)?;
        if queue.version != 1 {
            return Err(CORRUPT);
        }
        Ok(queue)
    }

    pub fn save(&self, base: &Path) -> Result<(), &'static str> {
        let dir = base.join(".hisyocode");
        ensure_dir(&dir)?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|_| IO)?;
        save_atomic(&dir, &pending_path(base), &bytes)
    }

    pub fn enqueue(&mut self, op: PendingOp, at_ms: Timestamp) -> String {
        let id = next_id(&self.items);
        self.items.push(PendingItem {
            id: id.clone(),
            at_ms,
            op,
        });
        id
    }

    /// 先頭から適用する。失敗した項目で止まり、適用済みは取り除く。
    pub fn flush(&mut self, store: &mut MetaStore, now: Timestamp) -> Result<Vec<Undo>, String> {
        let mut undos = Vec::new();
        while !self.items.is_empty() {
            let item = self.items[0].clone();
            if matches!(item.op, PendingOp::Snooze { until, .. } if until <= now) {
                self.items.remove(0);
                continue;
            }
            match apply(store, &item.op, now) {
                Ok(undo) => {
                    undos.push(undo);
                    self.items.remove(0);
                }
                Err(error) => return Err(error),
            }
        }
        Ok(undos)
    }
}

pub fn pending_path(base: &Path) -> PathBuf {
    base.join(".hisyocode").join("pending.json")
}

fn apply(store: &mut MetaStore, op: &PendingOp, now: Timestamp) -> Result<Undo, String> {
    let undo = match op {
        PendingOp::Pin { key } => store.pin(key.clone(), now),
        PendingOp::Unpin { key } => store.unpin(key.clone(), now),
        PendingOp::Settle { key } => store.settle(key.clone(), now),
        PendingOp::Unsettle { key } => store.unsettle(key.clone(), now),
        PendingOp::Snooze { key, until } => {
            if *until <= now {
                return Err("invalid request".into());
            }
            store.snooze(key.clone(), *until, now)
        }
        PendingOp::Wake { key } => store.wake(key.clone(), now),
        PendingOp::Archive { key } => store.archive(key.clone(), now),
        PendingOp::Unarchive { key } => store.unarchive(key.clone(), now),
        PendingOp::Delete { key } => store.delete(key.clone(), now),
        PendingOp::Rename { key, title } => store.set_title(key.clone(), title, now),
        PendingOp::SetPins { keys } => {
            let undos = store.set_pins(keys, now);
            return Ok(undos.into_iter().next().unwrap_or(Undo {
                key: keys.first().cloned().unwrap_or_else(|| ThreadKey(String::new())),
                previous: None,
            }));
        }
        PendingOp::MovePin { key, target, after } => {
            let change = crate::threads::ThreadPin::Relative { target: target.clone(), after: *after };
            return Ok(store.change_pin(key.clone(), change, now).into_iter().next().unwrap_or_else(|| Undo {
                key: key.clone(), previous: store.threads.get(key).cloned(),
            }));
        }
        PendingOp::SetOrders { keys } => {
            let undos = store.set_orders(keys, now);
            return Ok(undos.into_iter().next().unwrap_or(Undo {
                key: keys.first().cloned().unwrap_or_else(|| ThreadKey(String::new())),
                previous: None,
            }));
        }
    };
    Ok(undo)
}

fn next_id(items: &[PendingItem]) -> String {
    let next = items
        .iter()
        .filter_map(|item| item.id.strip_prefix('p').and_then(|rest| rest.parse::<u64>().ok()))
        .max()
        .unwrap_or(0)
        .saturating_add(1);
    format!("p{next}")
}

fn ensure_dir(dir: &Path) -> Result<(), &'static str> {
    if dir.exists() && !dir.is_dir() {
        return Err(IO);
    }
    fs::create_dir_all(dir).map_err(|_| IO)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).map_err(|_| IO)?;
    }
    Ok(())
}

fn open_private(path: &Path) -> Result<File, &'static str> {
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path).map_err(|_| IO)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).map_err(|_| IO)?;
    }
    Ok(file)
}

#[cfg(unix)]
fn publish(tmp: &Path, dest: &Path) -> Result<(), &'static str> {
    fs::rename(tmp, dest).map_err(|_| IO)
}

#[cfg(not(unix))]
fn publish(tmp: &Path, dest: &Path) -> Result<(), &'static str> {
    fs::rename(tmp, dest).map_err(|_| IO)
}

fn save_atomic(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), &'static str> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let tmp = dir.join(format!(".pending.{}.{n}.tmp", std::process::id()));
    let result = (|| {
        let mut file = open_private(&tmp)?;
        file.write_all(bytes).map_err(|_| IO)?;
        file.sync_all().map_err(|_| IO)?;
        drop(file);
        publish(&tmp, dest)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Tmp(PathBuf);

    impl Tmp {
        fn new(name: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "hisyocode-pending-{name}-{n}-{nanos}-{}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn enqueue_flush_and_round_trip() {
        let tmp = Tmp::new("flush");
        let key = ThreadKey("codex/s".into());
        let mut queue = PendingQueue::load(tmp.0.as_path()).unwrap();
        queue.enqueue(PendingOp::Pin { key: key.clone() }, 10);
        queue.enqueue(PendingOp::Settle { key: key.clone() }, 11);
        queue.save(tmp.0.as_path()).unwrap();
        let mut loaded = PendingQueue::load(tmp.0.as_path()).unwrap();
        assert_eq!(loaded.items.len(), 2);
        let mut store = MetaStore::default();
        loaded.flush(&mut store, 20).unwrap();
        assert!(loaded.items.is_empty());
        assert!(matches!(
            store.threads[&key].placement,
            crate::threads::Placement::Settled { at: 20 }
        ));
        loaded.save(tmp.0.as_path()).unwrap();
        assert!(PendingQueue::load(tmp.0.as_path()).unwrap().items.is_empty());
    }

    #[test]
    fn flush_skips_expired_snooze_and_applies_following_operations() {
        let key = ThreadKey("codex/s".into());
        let mut queue = PendingQueue {
            version: 1,
            items: Vec::new(),
        };
        queue.enqueue(PendingOp::Pin { key: key.clone() }, 1);
        queue.enqueue(
            PendingOp::Snooze {
                key: key.clone(),
                until: 5,
            },
            2,
        );
        let mut store = MetaStore::default();
        let next = ThreadKey("codex/next".into());
        queue.enqueue(PendingOp::Pin { key: next.clone() }, 3);
        let undos = queue.flush(&mut store, 5).unwrap();
        assert_eq!(undos.len(), 2);
        assert!(queue.items.is_empty());
        assert!(store.threads[&next].pin.is_some());
        assert!(store.threads[&key].pin.is_some());
    }
}
