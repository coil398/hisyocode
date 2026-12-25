//! スレッドのフォローアップ待ち行列。作業中に打たれた文を、送るまで保持する。

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::threads::ThreadKey;

pub mod drafts;
pub mod pending;
pub mod resume_work;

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
mod tests;
