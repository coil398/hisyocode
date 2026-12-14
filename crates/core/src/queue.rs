//! スレッドのフォローアップ待ち行列。作業中に打たれた文を、送るまで保持する。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::threads::ThreadKey;

const CORRUPT: &str = "corrupt queue file";
const IO: &str = "queue file";
const MAX_CHARS: usize = 20_000;
const MAX_ITEMS: usize = 50;

/// 送る前の一文。`id` は `q` と連番。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    pub id: String,
    pub thread: ThreadKey,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<PathBuf>,
    pub created_at: u64,
    pub front: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled: Option<ScheduledPrompt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledPrompt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<crate::agent::ProviderId>,
    pub model: Option<String>,
    pub permission: crate::session::PermissionMode,
}

/// 一つのスレッドの待ち行列。`held` の間は送らない。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ThreadQueue {
    pub items: Vec<QueueItem>,
    pub held: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AutoResume {
    pub completed_at_ms: u64,
    pub reset_at_ms: u64,
    pub cancelled: bool,
    #[serde(default)]
    pub estimated: bool,
}

impl AutoResume {
    pub fn resume_at_ms(&self) -> u64 {
        self.reset_at_ms.saturating_add(60_000)
    }
}

/// `base/.hisyocode/queue.json` の中身。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueStore {
    pub version: u32,
    pub next_id: u64,
    pub threads: BTreeMap<ThreadKey, ThreadQueue>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub auto_resume: BTreeMap<ThreadKey, AutoResume>,
    // Retain the receipt until the guest store has recorded the approval.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    guest_replies: BTreeSet<String>,
}

impl Default for QueueStore {
    fn default() -> Self {
        Self {
            version: 1,
            next_id: 0,
            threads: BTreeMap::new(),
            auto_resume: BTreeMap::new(),
            guest_replies: BTreeSet::new(),
        }
    }
}

/// 呼び出し側が最後のターンから決める。Running と WaitingApproval は Busy。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadState {
    Busy,
    Idle,
}

impl QueueStore {
    pub fn enqueue_guest_reply(
        &mut self, reply_id: &str, thread: ThreadKey, text: &str, now: u64,
    ) -> Result<(), &'static str> {
        if !self.has_guest_reply(reply_id) {
            self.enqueue(thread, text, now)?;
            self.guest_replies.insert(reply_id.to_owned());
        }
        Ok(())
    }

    pub fn has_guest_reply(&self, reply_id: &str) -> bool {
        self.guest_replies.contains(reply_id)
    }

    pub fn finish_guest_reply(&mut self, reply_id: &str) {
        self.guest_replies.remove(reply_id);
    }

    /// 空、空白のみ、長すぎ、50 件超過は拒否する。スラッシュで始まる文もそのまま置く。
    pub fn enqueue(&mut self, thread: ThreadKey, text: &str, now: u64) -> Result<QueueItem, &'static str> {
        self.enqueue_prompt(thread, text, Vec::new(), now)
    }

    pub fn enqueue_prompt(
        &mut self, thread: ThreadKey, text: &str, images: Vec<PathBuf>, now: u64,
    ) -> Result<QueueItem, &'static str> {
        self.enqueue_item(thread, text, images, now, None)
    }

    /// `front` を立て、先頭に並ぶ `front` の項目の後ろへ移す。作業中でも送った順に送る。
    pub fn send_next(&mut self, id: &str) -> Result<(), &'static str> {
        let (key, idx) = self.locate(id).ok_or("unknown item")?;
        let queue = self.threads.get_mut(&key).ok_or("unknown item")?;
        let mut item = queue.items.remove(idx);
        item.front = true;
        let index = queue.items.iter().take_while(|queued| queued.front).count();
        queue.items.insert(index, item);
        Ok(())
    }

    pub fn enqueue_scheduled(
        &mut self, thread: ThreadKey, text: &str, now: u64, options: ScheduledPrompt,
    ) -> Result<QueueItem, &'static str> {
        self.enqueue_item(thread, text, Vec::new(), now, Some(options))
    }

    fn enqueue_item(
        &mut self, thread: ThreadKey, text: &str, images: Vec<PathBuf>, now: u64,
        scheduled: Option<ScheduledPrompt>,
    ) -> Result<QueueItem, &'static str> {
        let text = normalize_text(text, !images.is_empty())?;
        if self.threads.get(&thread).is_some_and(|queue| queue.items.len() >= MAX_ITEMS) {
            return Err("キューは50件まで");
        }
        let id = format!("q{}", self.next_id);
        self.next_id = self.next_id.saturating_add(1);
        let item = QueueItem {
            id,
            thread: thread.clone(),
            text,
            images,
            created_at: now,
            front: false,
            scheduled,
        };
        self.threads.entry(thread).or_default().items.push(item.clone());
        Ok(item)
    }

    pub fn insert_item(&mut self, mut item: QueueItem) -> Result<(), &'static str> {
        item.text = normalize_text(&item.text, !item.images.is_empty())?;
        if let Some((existing_key, idx)) = self.locate(&item.id) {
            let existing = &self.threads[&existing_key].items[idx];
            if existing.thread == item.thread
                && existing.text == item.text
                && existing.images == item.images
                && existing.created_at == item.created_at
                && existing.scheduled == item.scheduled
            {
                return Ok(());
            }
            item.id = format!("q{}", self.next_id);
            self.next_id = self.next_id.saturating_add(1);
        } else if let Some(n) = item.id.strip_prefix('q').and_then(|s| s.parse::<u64>().ok()) {
            self.next_id = self.next_id.max(n.saturating_add(1));
        }
        if self.threads.get(&item.thread).is_some_and(|queue| queue.items.len() >= MAX_ITEMS) {
            return Err("キューは50件まで");
        }
        self.threads.entry(item.thread.clone()).or_default().items.push(item);
        Ok(())
    }

    pub fn edit(&mut self, id: &str, text: &str) -> Result<(), &'static str> {
        self.edit_item(id, text, None)
    }

    pub fn edit_prompt(&mut self, id: &str, text: &str, images: Vec<PathBuf>) -> Result<(), &'static str> {
        self.edit_item(id, text, Some(images))
    }

    fn edit_item(&mut self, id: &str, text: &str, images: Option<Vec<PathBuf>>) -> Result<(), &'static str> {
        let (key, idx) = self.locate(id).ok_or("unknown item")?;
        let Some(item) = self.threads.get_mut(&key).and_then(|queue| queue.items.get_mut(idx)) else {
            return Err("unknown item");
        };
        item.text = normalize_text(text, !images.as_ref().unwrap_or(&item.images).is_empty())?;
        if let Some(images) = images {
            item.images = images;
        }
        Ok(())
    }

    pub fn remove(&mut self, id: &str) -> Result<QueueItem, &'static str> {
        let (key, idx) = self.locate(id).ok_or("unknown item")?;
        let Some(queue) = self.threads.get_mut(&key) else {
            return Err("unknown item");
        };
        if idx >= queue.items.len() {
            return Err("unknown item");
        }
        let item = queue.items.remove(idx);
        self.prune(&key);
        Ok(item)
    }

    pub fn move_up(&mut self, id: &str) -> Result<(), &'static str> {
        self.move_by(id, -1)
    }

    pub fn move_down(&mut self, id: &str) -> Result<(), &'static str> {
        self.move_by(id, 1)
    }

    /// 先頭へ移し `front` を立てる。他の項目の `front` はそのまま。
    pub fn send_now(&mut self, id: &str) -> Result<(), &'static str> {
        let (key, idx) = self.locate(id).ok_or("unknown item")?;
        let Some(queue) = self.threads.get_mut(&key) else {
            return Err("unknown item");
        };
        if idx >= queue.items.len() {
            return Err("unknown item");
        }
        let mut item = queue.items.remove(idx);
        item.front = true;
        queue.items.insert(0, item);
        Ok(())
    }

    pub fn defer_send_now(&mut self, id: &str) {
        if let Some((key, index)) = self.locate(id) {
            if let Some(queue) = self.threads.get_mut(&key) {
                queue.items[index].front = false;
            }
        }
    }

    pub fn hold(&mut self, thread: &ThreadKey) {
        if let Some(queue) = self.threads.get_mut(thread) {
            queue.held = true;
        }
    }

    pub fn resume(&mut self, thread: &ThreadKey) {
        if let Some(queue) = self.threads.get_mut(thread) {
            queue.held = false;
        }
        self.prune(thread);
    }

    /// 中身のある列だけ held にする。
    pub fn hold_all(&mut self) {
        for queue in self.threads.values_mut() {
            if !queue.items.is_empty() {
                queue.held = true;
            }
        }
    }

    pub fn list(&self, thread: &ThreadKey) -> Vec<QueueItem> {
        match self.threads.get(thread) {
            Some(queue) => queue.items.clone(),
            None => Vec::new(),
        }
    }

    /// held は送らない。Idle は先頭。Busy は先頭が front かつ `/` 以外のときだけ。
    pub fn next_to_send(&self, thread: &ThreadKey, state: ThreadState) -> Option<QueueItem> {
        let queue = self.threads.get(thread)?;
        if queue.held {
            return None;
        }
        let first = queue.items.first()?;
        match state {
            ThreadState::Idle => Some(first.clone()),
            ThreadState::Busy => {
                if first.front && !first.text.starts_with('/') {
                    Some(first.clone())
                } else {
                    None
                }
            }
        }
    }

    pub fn take_next(&mut self, thread: &ThreadKey, state: ThreadState) -> Option<QueueItem> {
        let next = self.next_to_send(thread, state)?;
        self.remove(&next.id).ok()
    }

    /// 送信失敗の戻し。先頭へ置き、`front` を外し、そのスレッドを held にする。
    pub fn requeue_front(&mut self, mut item: QueueItem) {
        item.front = false;
        let key = item.thread.clone();
        if let Some(queue) = self.threads.get_mut(&key) {
            queue.items.retain(|existing| existing.id != item.id);
        }
        let queue = self.threads.entry(key).or_default();
        queue.held = true;
        queue.items.insert(0, item);
    }

    pub fn finish_delivery(&mut self, item: QueueItem, sent: bool) {
        let Some((key, index)) = self.locate(&item.id) else {
            return;
        };
        let latest = &self.threads[&key].items[index];
        if sent {
            if latest.text == item.text && latest.images == item.images {
                let _ = self.remove(&item.id);
            }
        } else {
            self.requeue_front(latest.clone());
        }
    }

    pub fn on_user_send(&mut self, thread: &ThreadKey) {
        self.resume(thread);
    }

    /// ファイルが無いときは空。壊れているときは上書きしない。
    pub fn load(base: &Path) -> Result<Self, &'static str> {
        let path = queue_path(base);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(CORRUPT),
        };
        let mut store: Self = serde_json::from_str(&raw).map_err(|_| CORRUPT)?;
        if store.version != 1 {
            return Err(CORRUPT);
        }
        store.threads.retain(|_, queue| keep(queue));
        Ok(store)
    }

    /// Apply a change to the latest on-disk queue while excluding other updates.
    pub fn update<T>(
        base: &Path,
        apply: impl FnOnce(&mut Self) -> Result<T, &'static str>,
    ) -> Result<(Self, T), &'static str> {
        let dir = base.join(".hisyocode");
        ensure_dir(&dir)?;
        let lease = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("queue.lease"))
            .map_err(|_| IO)?;
        lease.lock().map_err(|_| IO)?;
        let mut queue = Self::load(base).map_err(|_| IO)?;
        let result = apply(&mut queue)?;
        queue.save(base)?;
        Ok((queue, result))
    }

    pub fn save(&self, base: &Path) -> Result<(), &'static str> {
        let path = queue_path(base);
        let Some(dir) = path.parent() else {
            return Err(IO);
        };
        ensure_dir(dir)?;
        let mut body = serde_json::to_vec_pretty(&self.persisted()).map_err(|_| IO)?;
        body.push(b'\n');
        save_atomic(dir, &path, &body)
    }

    fn persisted(&self) -> Self {
        let mut threads = self.threads.clone();
        threads.retain(|_, queue| keep(queue));
        Self {
            version: 1,
            next_id: self.next_id,
            threads,
            auto_resume: self.auto_resume.clone(),
            guest_replies: self.guest_replies.clone(),
        }
    }

    fn locate(&self, id: &str) -> Option<(ThreadKey, usize)> {
        for (key, queue) in &self.threads {
            if let Some(idx) = queue.items.iter().position(|item| item.id == id) {
                return Some((key.clone(), idx));
            }
        }
        None
    }

    fn move_by(&mut self, id: &str, delta: isize) -> Result<(), &'static str> {
        let (key, idx) = self.locate(id).ok_or("unknown item")?;
        let Some(next) = idx.checked_add_signed(delta) else {
            return Ok(());
        };
        let Some(queue) = self.threads.get_mut(&key) else {
            return Err("unknown item");
        };
        if next >= queue.items.len() {
            return Ok(());
        }
        queue.items.swap(idx, next);
        Ok(())
    }

    fn prune(&mut self, key: &ThreadKey) {
        let drop_it = self.threads.get(key).is_some_and(|queue| !keep(queue));
        if drop_it {
            self.threads.remove(key);
        }
    }
}

/// 空で held でない列は残さない。
fn keep(queue: &ThreadQueue) -> bool {
    !queue.items.is_empty() || queue.held
}

fn normalize_text(text: &str, has_images: bool) -> Result<String, &'static str> {
    let trimmed = text.trim();
    if trimmed.is_empty() && !has_images {
        return Err("内容を入力してください");
    }
    if trimmed.chars().count() > MAX_CHARS {
        return Err("長すぎる（2万字まで）");
    }
    Ok(trimmed.to_string())
}

pub fn queue_path(base: &Path) -> PathBuf {
    base.join(".hisyocode").join("queue.json")
}

fn ensure_dir(dir: &Path) -> Result<(), &'static str> {
    if dir.exists() && !dir.is_dir() {
        return Err(IO);
    }
    fs::create_dir_all(dir).map_err(|_| IO)?;
    if !dir.is_dir() {
        return Err(IO);
    }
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

fn save_atomic(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), &'static str> {
    let tmp = dir.join(tmp_name());
    let result = (|| {
        let mut file = open_private(&tmp)?;
        file.write_all(bytes).map_err(|_| IO)?;
        file.sync_all().map_err(|_| IO)?;
        drop(file);
        fs::rename(&tmp, dest).map_err(|_| IO)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn tmp_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(".queue.json.{}.{n}.tmp", std::process::id())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let path = std::env::temp_dir().join(format!("hisyocode-queue-{n}-{nanos}-{}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn key(name: &str) -> ThreadKey {
        ThreadKey(name.into())
    }

    fn ids(store: &QueueStore, thread: &ThreadKey) -> Vec<String> {
        store.list(thread).into_iter().map(|item| item.id).collect()
    }

    #[test]
    fn queue_updates_retain_rpc_item_and_deduplicate_guest_reply() {
        let home = tempfile::tempdir().unwrap();
        let home = home.path();
        let key = ThreadKey("codex/thread".into());
        let (in_update, entered) = std::sync::mpsc::channel();
        let (release, finish) = std::sync::mpsc::channel();
        std::thread::scope(|scope| {
            let rpc_key = &key;
            let rpc = scope.spawn(move || {
                QueueStore::update(home, |queue| {
                    queue.enqueue(rpc_key.clone(), "RPC item", 10)?;
                    in_update.send(()).unwrap();
                    finish.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
                    Ok(())
                }).unwrap();
            });
            entered.recv_timeout(std::time::Duration::from_secs(5)).unwrap();
            let lease = fs::OpenOptions::new().read(true).write(true)
                .open(home.join(".hisyocode/queue.lease")).unwrap();
            assert!(matches!(lease.try_lock(), Err(fs::TryLockError::WouldBlock)));
            let guest = scope.spawn(|| {
                QueueStore::update(home, |queue| {
                    queue.enqueue_guest_reply("reply", key.clone(), "Guest reply", 11)
                }).unwrap().0
            });
            release.send(()).unwrap();
            rpc.join().unwrap();
            let queue = guest.join().unwrap();
            let (retry, ()) = QueueStore::update(home, |queue| {
                queue.enqueue_guest_reply("reply", key.clone(), "Guest reply", 12)
            }).unwrap();
            assert_eq!(retry, queue);
            assert_eq!(QueueStore::load(home).unwrap(), queue);
            let items = queue.list(&key);
            assert_eq!(items.iter().map(|item| item.text.as_str()).collect::<Vec<_>>(), ["RPC item", "Guest reply"]);
            assert_ne!(items[0].id, items[1].id);
        });
    }

    #[test]
    fn queue_round_trips_an_image_only_prompt() {
        let key = ThreadKey("image-thread".into());
        let mut store = QueueStore::default();
        let images = vec![PathBuf::from("shot.png")];
        let item = store.enqueue_prompt(key.clone(), "", images.clone(), 1).unwrap();
        store.edit(&item.id, "").unwrap();
        let mut restored: QueueStore = serde_json::from_str(&serde_json::to_string(&store).unwrap()).unwrap();
        let prompt = restored.take_next(&key, ThreadState::Idle).unwrap();
        assert!(prompt.text.is_empty());
        assert_eq!(prompt.images, images);
    }

    #[test]
    fn enqueue_rejects_empty_whitespace_long_and_full() {
        let mut store = QueueStore::default();
        let thread = key("codex/a");
        assert_eq!(store.next_id, 0);

        assert_eq!(store.enqueue(thread.clone(), "", 1).unwrap_err(), "内容を入力してください");
        assert_eq!(store.enqueue(thread.clone(), " \n\t ", 1).unwrap_err(), "内容を入力してください");
        assert_eq!(store.next_id, 0);
        assert!(store.list(&thread).is_empty());

        let wide = "あ".repeat(20_001);
        assert_eq!(store.enqueue(thread.clone(), &wide, 1).unwrap_err(), "長すぎる（2万字まで）");
        assert_eq!(store.next_id, 0);

        let exact = "あ".repeat(20_000);
        let item = store.enqueue(thread.clone(), &format!("\n{exact}\t"), 2).unwrap();
        assert_eq!(item.text.chars().count(), 20_000);
        assert_eq!(item.text, exact);
        assert_eq!(item.created_at, 2);
        assert!(!item.front);
        store.remove(&item.id).unwrap();
        assert_eq!(store.next_id, 1);

        let slash = store.enqueue(thread.clone(), "  /compact  ", 3).unwrap();
        assert_eq!(slash.text, "/compact");
        assert_eq!(slash.id, "q1");
        store.remove(&slash.id).unwrap();

        for n in 0..50 {
            store.enqueue(thread.clone(), &format!("m{n}"), n as u64).unwrap();
        }
        let before = store.next_id;
        assert_eq!(store.list(&thread).len(), 50);
        assert_eq!(store.enqueue(thread.clone(), "overflow", 9).unwrap_err(), "キューは50件まで");
        assert_eq!(store.list(&thread).len(), 50);
        assert_eq!(store.next_id, before);

        let other = key("claude/b");
        let extra = store.enqueue(other.clone(), "ok", 10).unwrap();
        assert_eq!(extra.id, format!("q{before}"));
        assert_eq!(store.list(&other).len(), 1);
        assert_eq!(store.list(&thread).len(), 50);
    }

    #[test]
    fn order_stays_inside_each_thread() {
        let mut store = QueueStore::default();
        let a = key("codex/a");
        let b = key("claude/b");
        let a0 = store.enqueue(a.clone(), "a0", 1).unwrap();
        let b0 = store.enqueue(b.clone(), "b0", 2).unwrap();
        let a1 = store.enqueue(a.clone(), "a1", 3).unwrap();
        assert_eq!(ids(&store, &a), vec![a0.id.clone(), a1.id.clone()]);
        assert_eq!(ids(&store, &b), vec![b0.id.clone()]);
        assert_eq!(store.list(&a)[0].text, "a0");
        assert_eq!(store.list(&a)[1].text, "a1");
        assert!(store.list(&key("none")).is_empty());
    }

    #[test]
    fn edit_keeps_position_and_id() {
        let mut store = QueueStore::default();
        let thread = key("codex/a");
        let first = store.enqueue(thread.clone(), "one", 1).unwrap();
        let second = store.enqueue(thread.clone(), "two", 2).unwrap();
        let third = store.enqueue(thread.clone(), "three", 3).unwrap();

        assert_eq!(store.edit(&second.id, "  ").unwrap_err(), "内容を入力してください");
        assert_eq!(store.edit(&second.id, &"x".repeat(20_001)).unwrap_err(), "長すぎる（2万字まで）");
        assert_eq!(store.list(&thread)[1].text, "two");
        assert_eq!(store.edit("q9", "nope").unwrap_err(), "unknown item");

        store.edit(&second.id, "  edited  ").unwrap();
        let items = store.list(&thread);
        assert_eq!(items[1].id, second.id);
        assert_eq!(items[1].text, "edited");
        assert_eq!(items[1].created_at, 2);
        assert!(!items[1].front);
        assert_eq!(items[0].id, first.id);
        assert_eq!(items[2].id, third.id);
        assert_eq!(store.next_id, 3);
    }

    #[test]
    fn remove_returns_the_item() {
        let mut store = QueueStore::default();
        let thread = key("codex/a");
        let first = store.enqueue(thread.clone(), "one", 1).unwrap();
        let second = store.enqueue(thread.clone(), "two", 2).unwrap();
        assert_eq!(store.remove("missing").unwrap_err(), "unknown item");
        let gone = store.remove(&first.id).unwrap();
        assert_eq!(gone, first);
        assert_eq!(ids(&store, &thread), vec![second.id]);
        assert_eq!(store.next_id, 2);
    }

    #[test]
    fn move_up_and_down_stop_at_the_ends() {
        let mut store = QueueStore::default();
        let thread = key("codex/a");
        let a = store.enqueue(thread.clone(), "a", 1).unwrap();
        let b = store.enqueue(thread.clone(), "b", 2).unwrap();
        let c = store.enqueue(thread.clone(), "c", 3).unwrap();

        store.move_up(&a.id).unwrap();
        store.move_down(&c.id).unwrap();
        assert_eq!(ids(&store, &thread), vec![a.id.clone(), b.id.clone(), c.id.clone()]);

        store.move_up(&b.id).unwrap();
        assert_eq!(ids(&store, &thread), vec![b.id.clone(), a.id.clone(), c.id.clone()]);
        store.move_down(&a.id).unwrap();
        assert_eq!(ids(&store, &thread), vec![b.id.clone(), c.id.clone(), a.id.clone()]);
        assert_eq!(store.move_up("nope").unwrap_err(), "unknown item");
        assert_eq!(store.move_down("nope").unwrap_err(), "unknown item");
        assert!(store.list(&thread).iter().all(|item| !item.front));
    }

    #[test]
    fn send_now_moves_to_front_and_sets_the_flag() {
        let mut store = QueueStore::default();
        let thread = key("codex/a");
        let a = store.enqueue(thread.clone(), "a", 1).unwrap();
        let b = store.enqueue(thread.clone(), "b", 2).unwrap();
        let c = store.enqueue(thread.clone(), "/compact", 3).unwrap();

        assert_eq!(store.send_now("missing").unwrap_err(), "unknown item");
        store.send_now(&c.id).unwrap();
        let items = store.list(&thread);
        assert_eq!(ids(&store, &thread), vec![c.id.clone(), a.id.clone(), b.id.clone()]);
        assert!(items[0].front);
        assert_eq!(items[0].text, "/compact");
        assert!(!items[1].front);
        assert!(!items[2].front);

        store.send_now(&b.id).unwrap();
        let items = store.list(&thread);
        assert_eq!(ids(&store, &thread), vec![b.id.clone(), c.id.clone(), a.id]);
        assert!(items[0].front);
        assert!(items[1].front);
        assert!(!items[2].front);
    }

    #[test]
    fn send_next_keeps_send_order_ahead_of_waiting_items() {
        let mut store = QueueStore::default();
        let thread = key("claude/a");
        let waiting = store.enqueue(thread.clone(), "あとで", 1).unwrap();
        let first = store.enqueue(thread.clone(), "一つ目", 2).unwrap();
        store.send_next(&first.id).unwrap();
        let second = store.enqueue(thread.clone(), "二つ目", 3).unwrap();
        store.send_next(&second.id).unwrap();

        assert_eq!(store.send_next("missing").unwrap_err(), "unknown item");
        assert_eq!(ids(&store, &thread), vec![first.id.clone(), second.id, waiting.id]);
        assert!(store.list(&thread)[..2].iter().all(|item| item.front));
        assert_eq!(store.next_to_send(&thread, ThreadState::Busy).unwrap().id, first.id);
    }

    #[test]
    fn hold_resume_and_hold_all_keep_order() {
        let mut store = QueueStore::default();
        let a = key("codex/a");
        let b = key("claude/b");
        let a0 = store.enqueue(a.clone(), "a0", 1).unwrap();
        let a1 = store.enqueue(a.clone(), "a1", 2).unwrap();
        let b0 = store.enqueue(b.clone(), "b0", 3).unwrap();

        store.hold(&a);
        assert!(store.threads[&a].held);
        assert!(!store.threads[&b].held);
        assert_eq!(ids(&store, &a), vec![a0.id.clone(), a1.id.clone()]);
        assert_eq!(store.next_to_send(&a, ThreadState::Idle), None);
        assert_eq!(store.next_to_send(&b, ThreadState::Idle).unwrap().id, b0.id);

        store.resume(&a);
        assert!(!store.threads[&a].held);
        assert_eq!(store.next_to_send(&a, ThreadState::Idle).unwrap().id, a0.id);

        store.hold(&key("missing"));
        assert!(store.threads.get(&key("missing")).is_none());

        store.hold_all();
        assert!(store.threads[&a].held);
        assert!(store.threads[&b].held);
        assert_eq!(ids(&store, &a), vec![a0.id, a1.id]);
        assert_eq!(ids(&store, &b), vec![b0.id]);
        assert_eq!(store.next_to_send(&a, ThreadState::Idle), None);
        assert_eq!(store.next_to_send(&b, ThreadState::Busy), None);

        store.on_user_send(&a);
        assert!(!store.threads[&a].held);
        assert!(store.threads[&b].held);
        assert!(store.next_to_send(&a, ThreadState::Idle).is_some());
        assert_eq!(store.next_to_send(&b, ThreadState::Idle), None);
    }

    #[test]
    fn next_to_send_follows_held_idle_busy_front_and_slash() {
        let mut store = QueueStore::default();
        let thread = key("codex/a");
        let plain = store.enqueue(thread.clone(), "hello", 1).unwrap();
        let slash = store.enqueue(thread.clone(), "/compact", 2).unwrap();

        assert_eq!(store.next_to_send(&thread, ThreadState::Busy), None);
        assert_eq!(store.next_to_send(&thread, ThreadState::Idle).unwrap().id, plain.id);

        store.send_now(&plain.id).unwrap();
        assert_eq!(store.next_to_send(&thread, ThreadState::Busy).unwrap().id, plain.id);
        assert_eq!(store.next_to_send(&thread, ThreadState::Idle).unwrap().id, plain.id);

        store.send_now(&slash.id).unwrap();
        let head = store.list(&thread);
        assert_eq!(head[0].id, slash.id);
        assert!(head[0].front);
        assert!(head[1].front);
        assert_eq!(store.next_to_send(&thread, ThreadState::Busy), None);
        assert_eq!(store.next_to_send(&thread, ThreadState::Idle).unwrap().text, "/compact");

        store.hold(&thread);
        assert_eq!(store.next_to_send(&thread, ThreadState::Idle), None);
        store.resume(&thread);
        assert_eq!(store.next_to_send(&thread, ThreadState::Idle).unwrap().id, slash.id);
        assert_eq!(store.next_to_send(&key("none"), ThreadState::Idle), None);
    }

    #[test]
    fn take_next_removes_and_requeue_front_holds() {
        let mut store = QueueStore::default();
        let thread = key("codex/a");
        let first = store.enqueue(thread.clone(), "one", 1).unwrap();
        let second = store.enqueue(thread.clone(), "two", 2).unwrap();
        store.send_now(&first.id).unwrap();

        assert!(store.take_next(&thread, ThreadState::Busy).is_some());
        assert_eq!(ids(&store, &thread), vec![second.id.clone()]);

        let taken = store.take_next(&thread, ThreadState::Idle).unwrap();
        assert_eq!(taken.id, second.id);
        assert!(store.list(&thread).is_empty());
        assert!(store.take_next(&thread, ThreadState::Idle).is_none());

        store.requeue_front(taken.clone());
        let items = store.list(&thread);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, second.id);
        assert!(!items[0].front);
        assert!(store.threads[&thread].held);
        assert_eq!(store.next_to_send(&thread, ThreadState::Idle), None);
        assert_eq!(store.next_id, 2);

        store.requeue_front(first.clone());
        let items = store.list(&thread);
        assert_eq!(ids(&store, &thread), vec![first.id.clone(), second.id.clone()]);
        assert!(!items[0].front);
        assert_eq!(store.next_id, 2);

        store.resume(&thread);
        let again = store.take_next(&thread, ThreadState::Idle).unwrap();
        assert_eq!(again.id, first.id);
        store.requeue_front(again);
        assert_eq!(ids(&store, &thread), vec![first.id, second.id]);
        assert!(store.threads[&thread].held);
    }

    #[test]
    fn finish_delivery_keeps_edits_saved_during_send() {
        for sent in [true, false] {
            for edit_text in [true, false] {
                let home = Tmp::new();
                let thread = key("codex/a");
                let (_, in_flight) = QueueStore::update(home.path(), |queue| {
                    queue.enqueue(thread.clone(), "original", 1)
                }).unwrap();
                let (edited, other) = QueueStore::update(home.path(), |queue| {
                    if edit_text {
                        queue.edit(&in_flight.id, "edited")?;
                    } else {
                        queue.edit_prompt(&in_flight.id, "original", vec![PathBuf::from("shot.png")])?;
                    }
                    let other = queue.enqueue(thread.clone(), "other", 2)?;
                    queue.move_down(&in_flight.id)?;
                    Ok(other)
                }).unwrap();
                let expected = edited.threads[&thread].items[1].clone();
                QueueStore::update(home.path(), |queue| {
                    queue.finish_delivery(in_flight, sent);
                    Ok(())
                }).unwrap();

                let latest = QueueStore::load(home.path()).unwrap();
                assert_eq!(latest.threads[&thread].held, !sent);
                if sent {
                    assert_eq!(latest.list(&thread), vec![other, expected]);
                } else {
                    assert_eq!(latest.list(&thread), vec![expected, other]);
                }
            }
        }
    }

    #[test]
    fn finish_delivery_removes_sent_or_holds_failed_unedited_item() {
        for sent in [true, false] {
            let mut queue = QueueStore::default();
            let thread = key("codex/a");
            let item = queue.enqueue(thread.clone(), "original", 1).unwrap();
            queue.send_now(&item.id).unwrap();
            let in_flight = queue.next_to_send(&thread, ThreadState::Busy).unwrap();
            let other = queue.enqueue(thread.clone(), "other", 2).unwrap();
            queue.move_down(&item.id).unwrap();

            queue.finish_delivery(in_flight, sent);

            assert_eq!(queue.threads[&thread].held, !sent);
            if sent {
                assert_eq!(queue.list(&thread), vec![other]);
            } else {
                assert_eq!(queue.list(&thread), vec![item, other]);
            }
        }
    }

    #[test]
    fn auto_resume_round_trip_and_legacy_json() {
        let tmp = Tmp::new();
        fs::create_dir_all(tmp.path().join(".hisyocode")).unwrap();
        fs::write(queue_path(tmp.path()), r#"{"version":1,"next_id":0,"threads":{}}"#).unwrap();
        let mut store = QueueStore::load(tmp.path()).unwrap();
        assert!(store.auto_resume.is_empty());

        fs::write(queue_path(tmp.path()), r#"{"version":1,"next_id":0,"threads":{},"auto_resume":{"claude/legacy":{"completed_at_ms":1,"reset_at_ms":2,"cancelled":false}}}"#).unwrap();
        store = QueueStore::load(tmp.path()).unwrap();
        assert!(!store.auto_resume[&key("claude/legacy")].estimated);

        for (name, cancelled, estimated) in [("claude/active", false, false), ("claude/cancelled", true, true)] {
            store.auto_resume.insert(key(name), AutoResume {
                completed_at_ms: 11, reset_at_ms: 22, cancelled, estimated,
            });
        }
        store.save(tmp.path()).unwrap();
        assert_eq!(QueueStore::load(tmp.path()).unwrap(), store);
    }

    #[test]
    fn save_round_trip_drops_empty_and_keeps_corrupt_files() {
        let tmp = Tmp::new();
        let base = tmp.path();
        assert!(!queue_path(base).exists());
        let loaded = QueueStore::load(base).unwrap();
        assert_eq!(loaded, QueueStore::default());
        assert!(!queue_path(base).exists());

        let mut store = QueueStore::default();
        let kept = key("codex/kept");
        let gone = key("claude/gone");
        let held_empty = key("cursor/held");
        let first = store.enqueue(kept.clone(), "  hello  ", 4).unwrap();
        let second = store.enqueue(kept.clone(), "/compact", 5).unwrap();
        store.send_now(&second.id).unwrap();
        store.enqueue(gone.clone(), "temp", 6).unwrap();
        store.remove(&store.list(&gone)[0].id).unwrap();
        store.enqueue(held_empty.clone(), "soon", 7).unwrap();
        store.hold(&held_empty);
        store.remove(&store.list(&held_empty)[0].id).unwrap();
        assert!(store.threads[&held_empty].items.is_empty());
        assert!(store.threads[&held_empty].held);
        let next_id = store.next_id;

        store.save(base).unwrap();
        let loaded = QueueStore::load(base).unwrap();
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.next_id, next_id);
        assert!(loaded.threads.get(&gone).is_none());
        assert!(loaded.threads[&held_empty].items.is_empty());
        assert!(loaded.threads[&held_empty].held);
        let items = loaded.list(&kept);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].id, second.id);
        assert_eq!(items[0].text, "/compact");
        assert!(items[0].front);
        assert_eq!(items[0].created_at, 5);
        assert_eq!(items[0].thread, kept);
        assert_eq!(items[1].id, first.id);
        assert_eq!(items[1].text, "hello");
        assert!(!items[1].front);

        let hand = r#"{"version":1,"next_id":5,"threads":{"codex/empty":{"items":[],"held":false},"codex/kept":{"items":[{"id":"q1","thread":"codex/kept","text":"hi","created_at":1,"front":false}],"held":false}}}"#;
        let hand_base = Tmp::new();
        fs::create_dir_all(hand_base.path().join(".hisyocode")).unwrap();
        fs::write(queue_path(hand_base.path()), hand).unwrap();
        let hand_loaded = QueueStore::load(hand_base.path()).unwrap();
        assert!(hand_loaded.threads.get(&key("codex/empty")).is_none());
        assert_eq!(hand_loaded.list(&key("codex/kept"))[0].text, "hi");
        assert_eq!(hand_loaded.next_id, 5);
        assert_eq!(fs::read_to_string(queue_path(hand_base.path())).unwrap(), hand);
        hand_loaded.save(hand_base.path()).unwrap();
        let raw = fs::read_to_string(queue_path(hand_base.path())).unwrap();
        assert!(!raw.contains("codex/empty"));
        assert!(raw.contains("codex/kept"));

        let names: Vec<_> = fs::read_dir(base.join(".hisyocode"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("queue.json")]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(queue_path(base)).unwrap().permissions().mode() & 0o777;
            let dir_mode = fs::metadata(base.join(".hisyocode")).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }

        let mut resumed = loaded;
        let added = resumed.enqueue(kept.clone(), "after", 8).unwrap();
        assert_eq!(added.id, format!("q{next_id}"));
        assert_ne!(added.id, first.id);
        assert_ne!(added.id, second.id);

        for body in [
            b"{".as_slice(),
            b"",
            b"{\"version\":2,\"next_id\":0,\"threads\":{}}",
            b"{\"version\":0,\"next_id\":0,\"threads\":{}}",
            &[0xff, 0xfe][..],
        ] {
            let dir = Tmp::new();
            fs::create_dir_all(dir.path().join(".hisyocode")).unwrap();
            fs::write(queue_path(dir.path()), body).unwrap();
            assert_eq!(QueueStore::load(dir.path()).unwrap_err(), "corrupt queue file");
            assert_eq!(fs::read(queue_path(dir.path())).unwrap(), body);
        }

        let blocked = Tmp::new();
        fs::create_dir_all(queue_path(blocked.path())).unwrap();
        assert_eq!(QueueStore::load(blocked.path()).unwrap_err(), "corrupt queue file");
        assert!(queue_path(blocked.path()).is_dir());

        let file_dir = Tmp::new();
        fs::write(file_dir.path().join(".hisyocode"), b"x").unwrap();
        assert_eq!(store.save(file_dir.path()).unwrap_err(), "queue file");
        assert_eq!(fs::read(file_dir.path().join(".hisyocode")).unwrap(), b"x");
    }

    #[test]
    fn insert_item_preserves_id_advances_next_id_and_handles_external_collision() {
        let thread = ThreadKey("codex/t1".into());
        let other = ThreadKey("codex/t2".into());

        let mut store = QueueStore::default();
        let item = QueueItem {
            id: "q4".into(),
            thread: thread.clone(),
            text: "  hello  ".into(),
            images: Vec::new(),
            created_at: 10,
            front: false,
            scheduled: None,
        };
        store.insert_item(item.clone()).unwrap();
        assert_eq!(store.next_id, 5);
        assert_eq!(store.list(&thread).len(), 1);
        assert_eq!(store.list(&thread)[0].id, "q4");
        assert_eq!(store.list(&thread)[0].text, "hello");

        // Re-inserting an identical item is idempotent.
        store.insert_item(item).unwrap();
        assert_eq!(store.list(&thread).len(), 1);
        assert_eq!(store.next_id, 5);

        // Colliding ID with different content gets a fresh ID without dropping either item.
        let external = QueueItem {
            id: "q4".into(),
            thread: other.clone(),
            text: "external".into(),
            images: Vec::new(),
            created_at: 20,
            front: false,
            scheduled: None,
        };
        store.insert_item(external).unwrap();
        assert_eq!(store.next_id, 6);
        assert_eq!(store.list(&thread)[0].id, "q4");
        assert_eq!(store.list(&other).len(), 1);
        assert_eq!(store.list(&other)[0].id, "q5");
        assert_eq!(store.list(&other)[0].text, "external");

        // Enforces MAX_ITEMS per thread.
        let mut full = QueueStore::default();
        for i in 0..MAX_ITEMS {
            full.enqueue(thread.clone(), &format!("item-{i}"), i as u64).unwrap();
        }
        let overflow = QueueItem {
            id: "q999".into(),
            thread: thread.clone(),
            text: "overflow".into(),
            images: Vec::new(),
            created_at: 999,
            front: false,
            scheduled: None,
        };
        assert_eq!(full.insert_item(overflow).unwrap_err(), "キューは50件まで");
    }
}
