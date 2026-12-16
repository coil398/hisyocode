//! サイドバーの区分とピン・settle・snooze・archive。操作は core の MetaStore。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use hisyocode_core::pending::{PendingOp, PendingQueue};
use hisyocode_core::session::Session;
use hisyocode_core::threads::{
    self, AutoArchivePolicy, AutoPlacementCandidate, AutoSettle, AutoSettlePolicy, MetaStore, Sections, ThreadKey, ThreadMeta, Undo,
};

const DAY_MS: u64 = 86_400_000;
pub(super) const TOAST_MS: u64 = 4_000;
const FINISH_ARCHIVE_TOAST_MS: u64 = 10_000;
pub(crate) const ARCHIVE_SECTION: &str = "archive";
pub(crate) const DONE_SECTION: &str = "done";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub message: String,
    pub expires_at: u64,
    pub revision: u64,
    pub(crate) undoable: bool,
    pub(crate) open_thread: Option<ThreadKey>,
    hovered: bool,
    paused_at: Option<u64>,
}

impl Toast {
    fn set_paused(&mut self, now: u64, paused: bool) {
        if paused {
            if self.paused_at.is_none() && now < self.expires_at {
                self.paused_at = Some(now);
            }
        } else if let Some(paused_at) = self.paused_at.take() {
            self.expires_at = self.expires_at.saturating_add(now.saturating_sub(paused_at));
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropTarget {
    Section(String),
    Index { section: String, index: usize },
}

impl DropTarget {
    fn section(&self) -> &str {
        match self {
            DropTarget::Section(name) => name,
            DropTarget::Index { section, .. } => section,
        }
    }

    fn index(&self) -> Option<usize> {
        match self {
            DropTarget::Index { index, .. } => Some(*index),
            DropTarget::Section(_) => None,
        }
    }
}

#[derive(Debug)]
enum MetadataUpdate {
    Changes { edits: Vec<(Undo, Option<ThreadMeta>)>, undo: bool },
    Snapshot(MetaStore),
    AutoPlacement { candidates: Vec<AutoPlacementCandidate>, archive: bool, closed_pr: bool, finished_reply: bool },
    PinChange { key: ThreadKey, change: threads::ThreadPin },
    ConfirmArchive { key: ThreadKey, reply: hisyocode_server::phone_sidebar::EditReply },
}

#[derive(Debug)]
struct AutoPlacementResult {
    keys: Vec<ThreadKey>,
    archived: Vec<ThreadKey>,
    finished_reply: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DiskStamp {
    modified: std::time::SystemTime,
    len: u64,
}

impl DiskStamp {
    fn read(base: &Path) -> Option<Self> {
        let metadata = std::fs::metadata(threads::threads_path(base)).ok()?;
        Some(Self { modified: metadata.modified().ok()?, len: metadata.len() })
    }
}

#[derive(Debug)]
enum SidebarRequest {
    Save(MetadataUpdate, Vec<PendingOp>, u64),
    CheckDisk(Option<DiskStamp>),
}

#[derive(Debug)]
struct DiskResult {
    checked: bool,
    stamp: Option<DiskStamp>,
    disk: Option<MetaStore>,
}

#[derive(Debug)]
pub(crate) struct SidebarWriter {
    sender: Option<mpsc::Sender<SidebarRequest>>,
    results: Mutex<mpsc::Receiver<DiskResult>>,
    /// Updates the worker has finished; compared with `Sidebar::sent`.
    done: Arc<AtomicU64>,
    auto_results: std::sync::Mutex<mpsc::Receiver<AutoPlacementResult>>,
    worker: Option<std::thread::JoinHandle<()>>,
}

impl PartialEq for SidebarWriter {
    fn eq(&self, other: &Self) -> bool {
        std::ptr::eq(self, other)
    }
}

impl Drop for SidebarWriter {
    fn drop(&mut self) {
        self.sender.take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Sidebar {
    pub store: MetaStore,
    pub last_undos: Vec<(Undo, Option<ThreadMeta>)>,
    auto_pending: std::collections::BTreeSet<ThreadKey>,
    pub toast: Option<Toast>,
    toast_revision: u64,
    pub now_ms: u64,
    persist: bool,
    store_unreadable: bool,
    base: Option<PathBuf>,
    pub pending: PendingQueue,
    writer: Option<Arc<SidebarWriter>>,
    sent: u64,
    disk_stamp: Option<DiskStamp>,
    disk_check_pending: bool,
    pub auto_settle_enabled: bool,
    pub auto_archive: AutoArchivePolicy,
    pub collapsed: bool,
    pub sort: hisyocode_core::sidebar_layout::ThreadSort,
}

fn archive_off() -> AutoArchivePolicy {
    AutoArchivePolicy { enabled: false, idle_hours: hisyocode_core::extra::archive_after_hours() }
}

fn archive_persisted(base: &Path, key: &ThreadKey) -> Result<(), String> {
    let store = MetaStore::load(base).map_err(|_| "アーカイブを保存できませんでした".to_owned())?;
    if threads::is_archived(store.threads.get(key)) {
        Ok(())
    } else {
        Err("アーカイブを保存できませんでした".into())
    }
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            store: MetaStore::default(),
            last_undos: Vec::new(),
            auto_pending: Default::default(),
            toast: None,
            toast_revision: 0,
            now_ms: 0,
            persist: false,
            store_unreadable: false,
            base: None,
            pending: PendingQueue::default(),
            writer: None,
            sent: 0,
            disk_stamp: None,
            disk_check_pending: false,
            auto_settle_enabled: true,
            auto_archive: archive_off(),
            collapsed: false,
            sort: Default::default(),
        }
    }
}

impl Sidebar {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn load_from_home() -> Self {
        Self::load_from(hisyocode_core::sys::home_dir())
    }

    pub fn load_from(base: PathBuf) -> Self {
        // Sample before reading so a concurrent replacement is picked up by the next poll.
        let disk_stamp = DiskStamp::read(&base);
        let loaded = MetaStore::load(&base);
        let store_unreadable = loaded.is_err();
        let mut store = loaded.unwrap_or_default();
        let now_ms = now_ms();
        let mut pending = PendingQueue::load(&base).unwrap_or_default();
        if !store_unreadable && !pending.items.is_empty() {
            let snapshot = pending.clone();
            match MetaStore::replay_pending(&base, &mut pending, now_ms) {
                Ok(saved) => {
                    store = saved;
                    let _ = pending.save(&base);
                }
                Err(error) => {
                    hisyocode_core::dlog::err("sidebar.pending.save", error);
                    pending = snapshot;
                }
            }
        }
        Self {
            store,
            last_undos: Vec::new(),
            auto_pending: Default::default(),
            toast: store_unreadable.then(|| Toast {
                message: "スレッド情報を読めません".into(),
                expires_at: now_ms.saturating_add(TOAST_MS),
                revision: 0,
                undoable: false,
                open_thread: None,
                hovered: false,
                paused_at: None,
            }),
            toast_revision: 0,
            now_ms,
            store_unreadable,
            persist: true,
            base: Some(base),
            pending,
            writer: None,
            sent: 0,
            disk_stamp,
            disk_check_pending: false,
            auto_settle_enabled: true,
            auto_archive: archive_off(),
            collapsed: false,
            sort: Default::default(),
        }
    }

    pub(crate) fn start_background_saves(&mut self) {
        let (sender, requests) = mpsc::channel();
        let (results, received) = mpsc::channel();
        let base = self.base();
        let mut pending = std::mem::take(&mut self.pending);
        let writable = !self.store_unreadable;
        let done = Arc::new(AtomicU64::new(self.sent));
        let finished = done.clone();
        let (auto_reply, auto_results) = mpsc::channel();
        self.disk_check_pending = false;
        let worker = std::thread::spawn(move || {
            while let Ok(request) = requests.recv() {
                match request {
                    SidebarRequest::Save(update, ops, now) => {
                    let _span = hisyocode_core::dlog::slow("sidebar.metadata.save");
                    let saved = match update {
                        MetadataUpdate::AutoPlacement { candidates, archive, closed_pr, finished_reply } => {
                            let applied = MetaStore::save_auto_placement(&base, &candidates, archive, closed_pr, now)
                                .unwrap_or_else(|error| {
                                    hisyocode_core::dlog::err("sidebar.auto_placement", error);
                                    Vec::new()
                                });
                            if !applied.is_empty() {
                                let stamp = DiskStamp::read(&base);
                                let disk = MetaStore::load(&base).ok();
                                let _ = results.send(DiskResult { checked: false, stamp, disk });
                            }
                            let archived = if archive { applied } else { Vec::new() };
                            let _ = auto_reply.send(AutoPlacementResult {
                                keys: candidates.into_iter().map(|candidate| candidate.key).collect(), archived, finished_reply,
                            });
                            finished.fetch_add(1, Ordering::Release);
                            continue;
                        }
                        MetadataUpdate::ConfirmArchive { key, reply } => {
                            reply.complete(archive_persisted(&base, &key));
                            finished.fetch_add(1, Ordering::Release);
                            continue;
                        }
                        MetadataUpdate::Snapshot(snapshot) => writable && snapshot.save_merged_without_pins(&base).is_ok(),
                        MetadataUpdate::Changes { edits, undo } => writable && MetaStore::save_edits(&base, &edits, undo).is_ok(),
                        MetadataUpdate::PinChange { key, change } => writable && MetaStore::update_pin(&base, key, change, now).is_ok(),
                    };
                    if saved {
                        let stamp = DiskStamp::read(&base);
                        let disk = MetaStore::load(&base).ok();
                        let _ = results.send(DiskResult { checked: false, stamp, disk });
                    }
                    Self::save_pending(&base, saved, &mut pending, ops, now);
                    finished.fetch_add(1, Ordering::Release);
                    }
                    SidebarRequest::CheckDisk(seen) => {
                        let _span = hisyocode_core::dlog::slow("sidebar.metadata.check");
                        let disk_stamp = DiskStamp::read(&base);
                        let disk = if disk_stamp.is_some() && disk_stamp != seen {
                            match MetaStore::load(&base) {
                                Ok(disk) => Some(disk),
                                Err(error) => {
                                    hisyocode_core::dlog::err("sidebar.metadata.check", error);
                                    None
                                }
                            }
                        } else {
                            None
                        };
                        let _ = results.send(DiskResult { checked: true, stamp: disk_stamp, disk });
                    }
                }
            }
        });
        self.writer = Some(Arc::new(SidebarWriter {
            sender: Some(sender),
            results: Mutex::new(received),
            done,
            auto_results: auto_results.into(),
            worker: Some(worker),
        }));
    }

    fn base(&self) -> PathBuf {
        self.base
            .clone()
            .unwrap_or_else(hisyocode_core::sys::home_dir)
    }

    pub fn sections(&self, sessions: &[Session]) -> Sections {
        threads::sections_sorted(sessions, &self.store, self.now_ms, self.sort)
    }

    pub(super) fn due_for_settle(&self, sessions: &[Session], blocked: impl Fn(&Session) -> bool) -> Vec<ThreadKey> {
        threads::due_for_settle_with(
            sessions,
            &self.store,
            AutoSettlePolicy {
                enabled: self.auto_settle_enabled,
                idle_days: 7,
            },
            self.now_ms,
            blocked,
        )
    }

    pub(super) fn apply_auto_placement(
        &mut self, candidates: &[AutoPlacementCandidate], archive: bool, closed_pr: bool, finished_reply: bool,
    ) -> Vec<ThreadKey> {
        if candidates.is_empty() {
            return Vec::new();
        }
        if !self.persist {
            return self.store.apply_auto_placement(candidates, archive, closed_pr, self.now_ms);
        }
        if self.store_unreadable {
            return Vec::new();
        }
        if let Some(sender) = self.writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
            let candidates: Vec<_> = candidates.iter()
                .filter(|candidate| !self.auto_pending.contains(&candidate.key)).cloned().collect();
            if !candidates.is_empty() {
                let keys: Vec<_> = candidates.iter().map(|candidate| candidate.key.clone()).collect();
                let update = MetadataUpdate::AutoPlacement { candidates, archive, closed_pr, finished_reply };
                if sender.send(SidebarRequest::Save(update, Vec::new(), self.now_ms)).is_ok() {
                    self.auto_pending.extend(keys);
                    self.sent += 1;
                } else {
                    hisyocode_core::dlog::err("sidebar.auto_placement", "writer disconnected");
                }
            }
            return Vec::new();
        }
        match MetaStore::save_auto_placement(&self.base(), candidates, archive, closed_pr, self.now_ms) {
            Ok(applied) => {
                self.absorb_disk();
                applied
            }
            Err(error) => {
                hisyocode_core::dlog::err("sidebar.auto_placement", error);
                Vec::new()
            }
        }
    }

    pub(super) fn poll_auto_placement(&mut self) -> Option<(Vec<ThreadKey>, Vec<ThreadKey>)> {
        let writer = self.writer.as_ref().filter(|writer|
            !self.auto_pending.is_empty() && writer.done.load(Ordering::Acquire) == self.sent
        )?;
        let mut archived = Vec::new();
        let mut finished = Vec::new();
        for result in writer.auto_results.lock().unwrap().try_iter() {
            for key in result.keys {
                self.auto_pending.remove(&key);
            }
            if result.finished_reply {
                finished.extend(result.archived);
            } else {
                archived.extend(result.archived);
            }
        }
        self.absorb_disk();
        Some((archived, finished))
    }

    pub fn pin(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        self.change_pin(key, threads::ThreadPin::Pin, PendingOp::Pin { key: key.clone() }, "ピン留め");
        Ok(())
    }

    pub fn link_item(&mut self, key: ThreadKey, link: hisyocode_core::prlink::PrLink) {
        let undo = self.store.link(key, link, self.now_ms.max(1));
        self.persist_undos(vec![undo], Vec::new());
    }

    pub fn unlink_item(&mut self, key: ThreadKey, url: &str) {
        let undo = self.store.unlink(key, url, self.now_ms.max(1));
        self.persist_undos(vec![undo], Vec::new());
    }

    pub fn unpin(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        let undo = self.store.unpin(key.clone(), self.now_ms);
        self.commit(undo, PendingOp::Unpin { key: key.clone() }, "ピン解除");
        Ok(())
    }


    pub fn set_never_settle(&mut self, sessions: &[Session], key: &ThreadKey, never: bool) -> Result<(), String> {
        self.require(sessions, key)?;
        let value = if never { AutoSettle::Never } else { AutoSettle::Follow };
        let undo = self.store.set_auto_settle(key.clone(), value, self.now_ms);
        let message = if never { "自動完了しない" } else { "自動完了に戻す" };
        self.commit_all(vec![undo], Vec::new(), message);
        Ok(())
    }

    pub fn move_pin(&mut self, sessions: &[Session], key: &ThreadKey, delta: i32) -> Result<(), String> {
        self.require(sessions, key)?;
        let list = self.sections(sessions).pinned;
        let Some(index) = list.iter().position(|item| item == key) else {
            return Err("ピン留めされていません".into());
        };
        if let Some(target) = index.checked_add_signed(delta as isize).and_then(|next| list.get(next)) {
            self.move_pin_relative(key, target, delta > 0);
        }
        Ok(())
    }

    pub(crate) fn move_pin_relative(&mut self, key: &ThreadKey, target: &ThreadKey, after: bool) {
        let change = threads::ThreadPin::Relative { target: target.clone(), after };
        let op = PendingOp::MovePin { key: key.clone(), target: target.clone(), after };
        self.change_pin(key, change, op, "並べ替え");
    }

    fn change_pin(&mut self, key: &ThreadKey, change: threads::ThreadPin, op: PendingOp, message: &str) {
        let undos = self.store.change_pin(key.clone(), change.clone(), self.now_ms);
        if self.persist {
            if matches!(&change, threads::ThreadPin::Relative { .. }) {
                // Only the disk transaction knows which existing pins moved.
                // Keep optimistic ranks from overriding newer non-pin metadata.
                for undo in &undos {
                    if let Some(previous) = &undo.previous {
                        if let Some(meta) = self.store.threads.get_mut(&undo.key) {
                            meta.changed_at = previous.changed_at;
                        }
                    }
                }
            }
            let ops = vec![op];
            if let Some(sender) = self.writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
                let update = MetadataUpdate::PinChange { key: key.clone(), change };
                if sender.send(SidebarRequest::Save(update, ops, self.now_ms)).is_ok() {
                    self.sent += 1;
                } else {
                    hisyocode_core::dlog::err("sidebar.metadata.save", "writer disconnected");
                }
            } else {
                let base = self.base();
                let saved = !self.store_unreadable && MetaStore::update_pin(&base, key.clone(), change, self.now_ms).is_ok();
                Self::save_pending(&base, saved, &mut self.pending, ops, self.now_ms);
                self.absorb_disk();
            }
        }
        if !undos.is_empty() {
            self.last_undos = undos.into_iter().map(|undo| {
            let after = self.store.threads.get(&undo.key).cloned();
            (undo, after)
        }).collect();
            self.show_toast(message, true);
        }
    }

    pub fn snooze_for(&mut self, sessions: &[Session], key: &ThreadKey, hours: u32) -> Result<(), String> {
        self.require(sessions, key)?;
        if hours == 0 {
            return Err("時間を確認".into());
        }
        let until = self.now_ms.saturating_add(u64::from(hours).saturating_mul(3_600_000));
        if until <= self.now_ms {
            return Err("スヌーズの時間を確認".into());
        }
        let undo = self.store.snooze(key.clone(), until, self.now_ms);
        self.commit(undo, PendingOp::Snooze { key: key.clone(), until }, "スヌーズ");
        Ok(())
    }


    pub fn settle(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        let undo = self.store.settle(key.clone(), self.now_ms);
        self.commit(undo, PendingOp::Settle { key: key.clone() }, "完了");
        Ok(())
    }

    pub fn unsettle(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        let undo = self.store.unsettle(key.clone(), self.now_ms);
        self.commit(undo, PendingOp::Unsettle { key: key.clone() }, "完了を戻す");
        Ok(())
    }

    pub fn snooze_until(&mut self, sessions: &[Session], key: &ThreadKey, until: u64) -> Result<(), String> {
        self.require(sessions, key)?;
        if until <= self.now_ms {
            return Err("リセット時刻がありません".into());
        }
        let undo = self.store.snooze(key.clone(), until, self.now_ms);
        self.commit(undo, PendingOp::Snooze { key: key.clone(), until }, "リセットまでスヌーズ");
        Ok(())
    }

    pub fn snooze(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        let until = self.now_ms.saturating_add(DAY_MS);
        if until <= self.now_ms {
            return Err("スヌーズの時間を確認".into());
        }
        let undo = self.store.snooze(key.clone(), until, self.now_ms);
        self.commit(undo, PendingOp::Snooze { key: key.clone(), until }, "スヌーズ");
        Ok(())
    }

    pub fn wake(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        let undo = self.store.wake(key.clone(), self.now_ms);
        self.commit(undo, PendingOp::Wake { key: key.clone() }, "スヌーズ解除");
        Ok(())
    }

    pub fn archive(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        let undo = self.store.archive(key.clone(), self.now_ms);
        self.commit(undo, PendingOp::Archive { key: key.clone() }, "アーカイブ");
        Ok(())
    }

    /// 複数をまとめてアーカイブする。取り消しは 1 回で全部戻る。
    pub fn archive_many(&mut self, sessions: &[Session], keys: &[ThreadKey]) -> Result<(), String> {
        if keys.is_empty() {
            return Err("未選択".into());
        }
        for key in keys {
            self.require(sessions, key)?;
        }
        let undos = keys.iter().map(|key| self.store.archive(key.clone(), self.now_ms)).collect();
        let ops = keys.iter().map(|key| PendingOp::Archive { key: key.clone() }).collect();
        self.commit_all(undos, ops, &format!("{} 件をアーカイブしました", keys.len()));
        Ok(())
    }

    /// 複数をまとめてスヌーズする。
    pub fn snooze_many(&mut self, sessions: &[Session], keys: &[ThreadKey]) -> Result<(), String> {
        if keys.is_empty() {
            return Err("未選択".into());
        }
        for key in keys {
            self.require(sessions, key)?;
        }
        let until = self.now_ms.saturating_add(DAY_MS);
        let undos = keys.iter().map(|key| self.store.snooze(key.clone(), until, self.now_ms)).collect();
        let ops = keys.iter().map(|key| PendingOp::Snooze { key: key.clone(), until }).collect();
        self.commit_all(undos, ops, &format!("{} 件をスヌーズしました", keys.len()));
        Ok(())
    }

    pub fn change_labels(
        &mut self, sessions: &[Session], keys: &[ThreadKey], add: &[String], remove: &[String],
    ) -> Result<(), String> {
        if keys.is_empty() {
            return Err("未選択".into());
        }
        for key in keys {
            self.require(sessions, key)?;
        }
        let undos = keys.iter()
            .map(|key| self.store.change_labels(key.clone(), add, remove, self.now_ms))
            .collect();
        self.commit_all(undos, Vec::new(), if add.is_empty() { "ラベルを外しました" } else { "ラベルを付けました" });
        Ok(())
    }

    pub fn unarchive(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        let undo = self.store.unarchive(key.clone(), self.now_ms);
        self.commit(undo, PendingOp::Unarchive { key: key.clone() }, "アーカイブ解除");
        Ok(())
    }


    pub fn delete(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        self.delete_many(std::slice::from_ref(key));
        Ok(())
    }

    pub(super) fn delete_many(&mut self, keys: &[ThreadKey]) {
        let mut undos = Vec::new();
        let mut ops = Vec::new();
        for key in keys {
            if threads::is_deleted(self.store.threads.get(key)) {
                continue;
            }
            undos.push(self.store.delete(key.clone(), self.now_ms));
            ops.push(PendingOp::Delete { key: key.clone() });
        }
        let message = if keys.len() > 1 { format!("{} 件を一覧から削除しました", keys.len()) } else { "一覧から削除しました".into() };
        self.commit_all(undos, ops, &message);
    }

    pub fn settle_range(&mut self, sessions: &[Session], keys: &[ThreadKey]) -> Result<(), String> {
        if keys.is_empty() {
            return Err("未選択".into());
        }
        for key in keys {
            self.require(sessions, key)?;
        }
        let undos = self.store.settle_many(keys, self.now_ms);
        let ops = keys
            .iter()
            .map(|key| PendingOp::Settle { key: key.clone() })
            .collect();
        self.commit_all(undos, ops, "完了");
        Ok(())
    }

    pub fn drop_keys(
        &mut self,
        sessions: &[Session],
        keys: &[ThreadKey],
        target: DropTarget,
    ) -> Result<(), String> {
        if keys.is_empty() {
            return Err("未選択".into());
        }
        for key in keys {
            self.require(sessions, key)?;
        }
        let section = target.section();
        let until = self.now_ms.saturating_add(DAY_MS);
        let (undos, ops) = match section {
            "pinned" => {
                let mut list = self.sections(sessions).pinned;
                list.retain(|key| !keys.contains(key));
                let index = target.index().unwrap_or(list.len()).min(list.len());
                for (offset, key) in keys.iter().enumerate() {
                    list.insert(index + offset, key.clone());
                }
                let ops = vec![PendingOp::SetPins { keys: list.clone() }];
                (self.store.set_pins(&list, self.now_ms), ops)
            }
            "active" | "working" => {
                let mut list = self.sections(sessions).active;
                list.retain(|key| !keys.contains(key));
                let index = target.index().unwrap_or(list.len()).min(list.len());
                for (offset, key) in keys.iter().enumerate() {
                    list.insert(index + offset, key.clone());
                }
                let ops = vec![PendingOp::SetOrders { keys: list.clone() }];
                (self.store.set_orders(&list, self.now_ms), ops)
            }
            "settled" | DONE_SECTION => (
                self.store.settle_many(keys, self.now_ms),
                keys.iter()
                    .map(|key| PendingOp::Settle { key: key.clone() })
                    .collect(),
            ),
            "snoozed" => {
                if until <= self.now_ms {
                    return Err("スヌーズの時間を確認".into());
                }
                (
                    keys.iter()
                        .map(|key| self.store.snooze(key.clone(), until, self.now_ms))
                        .collect(),
                    keys.iter()
                        .map(|key| PendingOp::Snooze {
                            key: key.clone(),
                            until,
                        })
                        .collect(),
                )
            }
            ARCHIVE_SECTION | "archived" => (
                keys.iter()
                    .map(|key| self.store.archive(key.clone(), self.now_ms))
                    .collect(),
                keys.iter()
                    .map(|key| PendingOp::Archive { key: key.clone() })
                    .collect(),
            ),
            _ => return Err("移動先が見つかりません".into()),
        };
        let message = match section {
            "pinned" => "ピン留め",
            "settled" | DONE_SECTION => "完了",
            "snoozed" => "スヌーズ",
            ARCHIVE_SECTION | "archived" => Self::section_label(ARCHIVE_SECTION),
            _ => "並べ替え",
        };
        self.commit_all(undos, ops, message);
        Ok(())
    }

    pub fn visible_toast(&self) -> Option<&Toast> {
        self.toast
            .as_ref()
            .filter(|toast| toast.paused_at.is_some() || self.now_ms < toast.expires_at)
    }

    pub(crate) fn show_toast(&mut self, message: &str, undoable: bool) {
        self.toast_revision = self.toast_revision.wrapping_add(1);
        self.toast = Some(Toast {
            message: message.to_owned(),
            expires_at: self.now_ms.saturating_add(TOAST_MS),
            revision: self.toast_revision,
            undoable,
            open_thread: None,
            hovered: false,
            paused_at: None,
        });
    }

    pub(super) fn show_finish_archive_toast(&mut self, message: String, key: ThreadKey, hidden: bool) {
        self.sync_clock();
        self.toast_revision = self.toast_revision.wrapping_add(1);
        self.toast = Some(Toast {
            message,
            expires_at: self.now_ms.saturating_add(FINISH_ARCHIVE_TOAST_MS),
            revision: self.toast_revision,
            undoable: false,
            open_thread: Some(key),
            hovered: false,
            paused_at: hidden.then_some(self.now_ms),
        });
    }

    pub(super) fn sync_finish_toast_visibility(&mut self, hidden: bool) {
        if self.toast.as_ref().is_none_or(|toast| toast.open_thread.is_none()) {
            return;
        }
        self.sync_clock();
        let Some(toast) = self.toast.as_mut().filter(|toast| toast.open_thread.is_some()) else { return };
        if hidden {
            toast.hovered = false;
        }
        toast.set_paused(self.now_ms, hidden || toast.hovered);
    }

    pub fn set_toast_hovered(&mut self, revision: u64, hovered: bool) {
        self.sync_clock();
        let Some(toast) = self.toast.as_mut().filter(|toast| toast.revision == revision) else { return };
        toast.hovered = hovered;
        toast.set_paused(self.now_ms, hovered);
    }

    pub fn dismiss_toast(&mut self) {
        self.toast = None;
    }

    pub fn sync_clock(&mut self) {
        if self.persist {
            self.now_ms = now_ms();
        }
    }

    pub fn undo(&mut self) -> Result<(), String> {
        if self.last_undos.is_empty() {
            return Err("取り消す操作がありません".into());
        }
        let undos = std::mem::take(&mut self.last_undos);
        let edits = undos.into_iter().rev().map(|(undo, after)| {
            self.store.apply_edit(&undo.key, after.as_ref(), undo.previous.as_ref(), true);
            (Undo { key: undo.key, previous: after }, undo.previous)
        }).collect();
        self.toast = None;
        if self.persist {
            self.save_metadata(Some((edits, true)), Vec::new());
        }
        Ok(())
    }

    pub fn section_label(name: &str) -> &'static str {
        match name {
            "pinned" => "ピン",
            "working" => "実行中",
            "active" => "要対応",
            "snoozed" => "スヌーズ",
            "settled" => "返答あり",
            DONE_SECTION => "完了",
            ARCHIVE_SECTION => "アーカイブ",
            _ => "",
        }
    }

    fn require(&self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        if sessions.iter().any(|session| ThreadKey::of(session) == *key) {
            Ok(())
        } else {
            Err("スレッドが見つかりません".into())
        }
    }

    fn commit(&mut self, undo: Undo, op: PendingOp, message: &str) {
        self.commit_all(vec![undo], vec![op], message);
    }

    fn commit_all(&mut self, undos: Vec<Undo>, ops: Vec<PendingOp>, message: &str) {
        let changed = undos.iter().any(|undo| {
            self.store.threads.get(&undo.key) != undo.previous.as_ref()
        });
        if !changed {
            return;
        }
        self.persist_or_enqueue(Some(&undos), ops);
        self.last_undos = undos.into_iter().map(|undo| {
            let after = self.store.threads.get(&undo.key).cloned();
            (undo, after)
        }).collect();
        self.show_toast(message, true);
    }

    pub(super) fn persist_undos(&mut self, undos: Vec<Undo>, ops: Vec<PendingOp>) {
        let changed = undos.iter().any(|undo| {
            self.store.threads.get(&undo.key) != undo.previous.as_ref()
        });
        if !changed {
            return;
        }
        self.persist_or_enqueue(Some(&undos), ops);
    }

    pub(super) fn persist_title_change(&mut self, undo: Undo) {
        self.persist_undos(vec![undo], Vec::new());
    }

    pub(crate) fn persist_now(&mut self) {
        self.persist_or_enqueue(None, Vec::new());
    }

    pub(crate) fn take_writer(&mut self) -> Option<Arc<SidebarWriter>> {
        self.writer.take()
    }

    pub(crate) fn confirm_archive_saved(
        &mut self,
        key: ThreadKey,
        reply: hisyocode_server::phone_sidebar::EditReply,
    ) {
        let sent = self.writer.as_ref().and_then(|writer| writer.sender.as_ref()).is_some_and(|sender| {
            sender.send(SidebarRequest::Save(MetadataUpdate::ConfirmArchive { key: key.clone(), reply: reply.clone() }, Vec::new(), self.now_ms)).is_ok()
        });
        if sent {
            self.sent += 1;
            return;
        }
        reply.complete(archive_persisted(&self.base(), &key));
    }

    fn persist_or_enqueue(&mut self, changed: Option<&[Undo]>, ops: Vec<PendingOp>) {
        if !self.persist {
            return;
        }
        let changes = changed.map(|undos| {
            let edits = undos.iter().map(|undo| (undo.clone(), self.store.threads.get(&undo.key).cloned())).collect();
            (edits, false)
        });
        self.save_metadata(changes, ops);
    }

    fn save_metadata(&mut self, changes: Option<(Vec<(Undo, Option<ThreadMeta>)>, bool)>, ops: Vec<PendingOp>) {
        if let Some(sender) = self.writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
            let update = match changes {
                Some((edits, undo)) => MetadataUpdate::Changes { edits, undo },
                None => MetadataUpdate::Snapshot(self.store.clone()),
            };
            if sender.send(SidebarRequest::Save(update, ops, self.now_ms)).is_err() {
                hisyocode_core::dlog::err("sidebar.metadata.save", "writer disconnected");
            } else {
                self.sent += 1;
            }
        } else {
            let base = self.base();
            let saved = !self.store_unreadable && match changes {
                Some((edits, undo)) => MetaStore::save_edits(&base, &edits, undo).is_ok(),
                None => self.store.save_merged_without_pins(&base).is_ok(),
            };
            Self::save_pending(&base, saved, &mut self.pending, ops, self.now_ms);
        }
    }

    /// Picks up what another running hisyocode wrote, so neither app rolls the
    /// other back. Waits until our own queued writes are on disk.
    pub(crate) fn absorb_disk(&mut self) -> bool {
        if !self.persist || self.store_unreadable {
            return false;
        }
        let Some(writer) = self.writer.as_ref() else {
            let base = self.base();
            let stamp = DiskStamp::read(&base);
            if stamp.is_none() || stamp == self.disk_stamp {
                return false;
            }
            self.disk_stamp = stamp;
            return MetaStore::load(&base).is_ok_and(|disk| self.store.absorb_disk(disk));
        };
        if writer.done.load(Ordering::Acquire) != self.sent {
            return false;
        }
        let mut disk = None;
        let results = writer.results.lock().unwrap();
        while let Ok(result) = results.try_recv() {
            self.disk_stamp = result.stamp;
            if result.checked {
                self.disk_check_pending = false;
            }
            if result.disk.is_some() {
                disk = result.disk;
            }
        }
        drop(results);
        if !self.disk_check_pending {
            self.disk_check_pending = writer.sender.as_ref()
                .is_some_and(|sender| sender.send(SidebarRequest::CheckDisk(self.disk_stamp)).is_ok());
        }
        disk.is_some_and(|disk| self.store.absorb_disk(disk))
    }

    fn save_pending(base: &Path, saved: bool, pending: &mut PendingQueue, ops: Vec<PendingOp>, now: u64) {
        if saved {
            if !pending.items.is_empty() {
                pending.items.clear();
                let _ = pending.save(base);
            }
        } else if !ops.is_empty() {
            for op in ops {
                pending.enqueue(op, now);
            }
            let _ = pending.save(base);
        }
    }
}

pub(crate) fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::session::{
        AgentKind, ModelSelection, Session, SessionId, TokenUsage, Turn, TurnStatus,
    };

    #[test]
    fn writer_applies_archives_before_reporting_finish_archive_notices() {
        let home = tempfile::tempdir().unwrap();
        let finished = session("finished", "finished", TurnStatus::Completed);
        let inactive = session("inactive", "inactive", TurnStatus::Completed);
        let finished_key = ThreadKey::of(&finished);
        let inactive_key = ThreadKey::of(&inactive);
        let mut sidebar = Sidebar::load_from(home.path().to_owned());
        sidebar.pending.enqueue(PendingOp::Pin { key: ThreadKey("codex/unsaved-pin".into()) }, 1);
        let expected_pending = sidebar.pending.clone();
        expected_pending.save(home.path()).unwrap();
        sidebar.start_background_saves();

        for (session, key, finished_reply) in [
            (&finished, &finished_key, true),
            (&inactive, &inactive_key, false),
        ] {
            let candidate = AutoPlacementCandidate::new(key.clone(), session, &sidebar.store);
            assert!(sidebar.apply_auto_placement(&[candidate], true, false, finished_reply).is_empty());
            assert!(!threads::is_archived(sidebar.store.threads.get(key)));
        }
        let until = std::time::Instant::now() + std::time::Duration::from_secs(3);
        let (archived, noticed) = loop {
            if let Some(result) = sidebar.poll_auto_placement() {
                break result;
            }
            assert!(std::time::Instant::now() < until, "archive writer did not finish");
            std::thread::sleep(std::time::Duration::from_millis(1));
        };
        assert_eq!(archived, [inactive_key.clone()]);
        assert_eq!(noticed, [finished_key.clone()]);
        assert_eq!(PendingQueue::load(home.path()).unwrap(), expected_pending);
        for key in [&finished_key, &inactive_key] {
            assert!(threads::is_archived(sidebar.store.threads.get(key)));
            assert!(threads::is_archived(MetaStore::load(home.path()).unwrap().threads.get(key)));
        }
    }

    #[test]
    fn finish_archive_toast_keeps_its_display_time_while_hidden() {
        let mut sidebar = Sidebar { now_ms: 100, ..Default::default() };
        let key = ThreadKey("codex/finished".into());
        sidebar.show_finish_archive_toast("archived".into(), key, true);
        sidebar.now_ms = 20_000;
        assert!(sidebar.visible_toast().is_some());
        sidebar.sync_finish_toast_visibility(false);
        sidebar.now_ms += 9_999;
        assert!(sidebar.visible_toast().is_some());
        sidebar.now_ms += 1;
        assert!(sidebar.visible_toast().is_none());
    }

    #[test]
    fn absorb_disk_picks_up_a_length_change_at_the_same_mtime() {
        let home = tempfile::tempdir().unwrap();
        let base = home.path();
        let path = threads::threads_path(base);
        let mut disk = MetaStore::default();
        disk.save(base).unwrap();
        let mut sidebar = Sidebar::load_from(base.to_owned());
        let original = sidebar.disk_stamp.unwrap();
        assert!(!sidebar.absorb_disk());

        let key = ThreadKey("codex/external-edit".into());
        disk.set_title(key.clone(), "別のウィンドウで編集", sidebar.now_ms);
        disk.save(base).unwrap();
        std::fs::File::options().write(true).open(&path).unwrap()
            .set_modified(original.modified).unwrap();

        assert_eq!(DiskStamp::read(base).unwrap().modified, original.modified);
        assert!(sidebar.absorb_disk());
        assert_eq!(sidebar.store.threads[&key].title.as_deref(), Some("別のウィンドウで編集"));
        assert!(!sidebar.absorb_disk());
    }

    #[test]
    fn archive_remains_after_undoing_a_title_edit() {
        let home = tempfile::tempdir().unwrap();
        let key = ThreadKey("codex/h-undo".into());
        let mut sidebar = Sidebar::load_from(home.path().to_owned());
        let before = sidebar.store.set_title(key.clone(), "元の名前", sidebar.now_ms);
        sidebar.persist_undos(vec![before], Vec::new());
        let rename = sidebar.store.set_title(key.clone(), "新しい名前", sidebar.now_ms);
        sidebar.commit_all(vec![rename], Vec::new(), "名前を変更");
        let candidate = AutoPlacementCandidate::new(key.clone(), &session("h-undo", "元の名前", TurnStatus::Completed), &sidebar.store);
        assert_eq!(sidebar.apply_auto_placement(&[candidate], true, false, false), [key.clone()]);
        sidebar.undo().unwrap();
        let saved = MetaStore::load(home.path()).unwrap();
        assert!(threads::is_archived(saved.threads.get(&key)));
        assert_eq!(saved.threads[&key].title.as_deref(), Some("元の名前"));
    }

    #[test]
    fn host_pin_uses_latest_saved_rank_and_can_be_undone() {
        for background in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let sessions = [
                session("phone-pin", "phone", TurnStatus::Completed),
                session("host-pin", "host", TurnStatus::Completed),
            ];
            let phone = ThreadKey::of(&sessions[0]);
            let host = ThreadKey::of(&sessions[1]);
            let mut sidebar = Sidebar::load_from(home.path().to_owned());
            if background {
                sidebar.start_background_saves();
            }
            MetaStore::update_pin(home.path(), phone.clone(), threads::ThreadPin::Pin, 1).unwrap();
            assert!(sidebar.store.threads.is_empty());
            sidebar.pin(&sessions, &host).unwrap();
            drop(sidebar.take_writer());

            let saved = MetaStore::load(home.path()).unwrap();
            assert_eq!(saved.threads[&phone].pin, Some(0));
            assert_eq!(saved.threads[&host].pin, Some(1));

            sidebar.undo().unwrap();
            let saved = MetaStore::load(home.path()).unwrap();
            assert_eq!(saved.threads[&phone].pin, Some(0));
            assert!(saved.threads.get(&host).is_none_or(|meta| meta.pin.is_none()));
        }
    }

    #[test]
    fn pin_move_from_stale_sidebar_keeps_phone_unpin_and_title() {
        use threads::ThreadPin;

        let home = tempfile::tempdir().unwrap();
        let sessions = [session("a", "A", TurnStatus::Completed), session("b", "B", TurnStatus::Completed)];
        let [a, b] = sessions.each_ref().map(ThreadKey::of);
        let mut disk = MetaStore::default();
        disk.set_pins(&[a, b.clone()], 1);
        disk.set_title(b.clone(), "古いタイトル", 1);
        disk.save(home.path()).unwrap();
        let mut sidebar = Sidebar::load_from(home.path().to_owned());
        sidebar.now_ms = 3;
        let mut disk = MetaStore::load(home.path()).unwrap();
        disk.set_title(b.clone(), "スマホで変更したタイトル", 2);
        disk.save(home.path()).unwrap();
        MetaStore::update_pin(home.path(), b.clone(), ThreadPin::Unpin, 2).unwrap();

        sidebar.move_pin(&sessions, &b, -1).unwrap();
        sidebar.persist_now();
        let saved = MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads[&b].pin, None);
        assert_eq!(saved.threads[&b].title.as_deref(), Some("スマホで変更したタイトル"));
    }

    fn session(id: &str, title: &str, status: TurnStatus) -> Session {
        let mut session = Session {
            id: SessionId(id.to_string()),
            agent: AgentKind::Codex,
            title: Some(title.to_string()),
            title_from_provider: false,
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: None,
                effort: None,
                service_tier: None,
                provider: None,
            },
            turns: Vec::new(),
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input: 0,
                cached_input: 0,
                cache_write: 0,
                output: 0,
                reasoning: 0,
            },
            context: None,
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: Some(10),
        };
        session.turns.push(Turn {
            index: 0,
            status,
            started_at: None,
            completed_at: None,
            items: Vec::new(),
            usage: None,
            user_message_sends: Default::default(),
            tool_updates: Default::default(),
            event_ids: Default::default(),
            reported_usage: Vec::new(),
            item_times: Default::default(),
            checkpoint: None,
        });
        session
    }

    #[test]
    fn pin_settle_snooze_archive_and_undo() {
        let sessions = vec![
            session("s", "one", TurnStatus::Completed),
            session("run", "two", TurnStatus::Running),
        ];
        let mut sidebar = Sidebar::empty();
        sidebar.now_ms = 1_000;
        let key = ThreadKey::of(&sessions[0]);
        sidebar.pin(&sessions, &key).unwrap();
        assert_eq!(sidebar.sections(&sessions).pinned, vec![key.clone()]);
        sidebar.settle(&sessions, &key).unwrap();
        assert_eq!(sidebar.sections(&sessions).settled, vec![key.clone()]);
        sidebar.undo().unwrap();
        assert_eq!(sidebar.sections(&sessions).pinned, vec![key.clone()]);
        sidebar.snooze(&sessions, &key).unwrap();
        assert_eq!(sidebar.sections(&sessions).snoozed, vec![key.clone()]);
        sidebar.wake(&sessions, &key).unwrap();
        assert_eq!(sidebar.sections(&sessions).pinned, vec![key.clone()]);
        sidebar.archive(&sessions, &key).unwrap();
        assert!(sidebar.sections(&sessions).pinned.is_empty());
        assert!(sidebar.sections(&sessions).active.is_empty() || !sidebar.sections(&sessions).pinned.contains(&key));
        sidebar.unarchive(&sessions, &key).unwrap();
        let sections = sidebar.sections(&sessions);
        assert!(sections.pinned.contains(&key) || sections.active.contains(&key));
        assert_eq!(sidebar.sections(&sessions).working[0], ThreadKey::of(&sessions[1]));
    }

    #[test]
    fn unknown_thread_is_rejected() {
        let mut sidebar = Sidebar::empty();
        let err = sidebar.pin(&[], &ThreadKey("codex/missing".into())).unwrap_err();
        assert_eq!(err, "スレッドが見つかりません");
    }

    #[test]
    fn toast_is_visible_for_five_seconds_then_expires() {
        let sessions = vec![session("s", "one", TurnStatus::Completed)];
        let mut sidebar = Sidebar::empty();
        sidebar.now_ms = 1_000;
        let key = ThreadKey::of(&sessions[0]);
        sidebar.pin(&sessions, &key).unwrap();
        let toast = sidebar.visible_toast().expect("toast");
        assert_eq!(toast.message, "ピン留め");
        assert_eq!(toast.expires_at, 1_000 + TOAST_MS);
        sidebar.now_ms = 1_000 + TOAST_MS - 1;
        assert!(sidebar.visible_toast().is_some());
        sidebar.now_ms = 1_000 + TOAST_MS;
        assert!(sidebar.visible_toast().is_none());
    }

    #[test]
    fn drop_and_range_settle_can_be_undone() {
        let sessions = vec![
            session("a", "one", TurnStatus::Completed),
            session("b", "two", TurnStatus::Completed),
            session("c", "three", TurnStatus::Completed),
        ];
        let mut sidebar = Sidebar::empty();
        sidebar.now_ms = 1_000;
        let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
        sidebar
            .drop_keys(
                &sessions,
                &keys[0..2],
                DropTarget::Section("pinned".into()),
            )
            .unwrap();
        assert_eq!(sidebar.sections(&sessions).pinned, keys[0..2]);
        sidebar
            .drop_keys(
                &sessions,
                &[keys[1].clone()],
                DropTarget::Index {
                    section: "pinned".into(),
                    index: 0,
                },
            )
            .unwrap();
        assert_eq!(
            sidebar.sections(&sessions).pinned,
            vec![keys[1].clone(), keys[0].clone()]
        );
        sidebar.settle_range(&sessions, &keys[0..2]).unwrap();
        assert_eq!(sidebar.sections(&sessions).settled.len(), 2);
        sidebar.undo().unwrap();
        assert_eq!(
            sidebar.sections(&sessions).pinned,
            vec![keys[1].clone(), keys[0].clone()]
        );
        assert!(sidebar.visible_toast().is_none());
    }

    #[test]
    fn drop_rejects_unknown_thread_and_target() {
        let sessions = vec![session("s", "one", TurnStatus::Completed)];
        let mut sidebar = Sidebar::empty();
        let err = sidebar
            .drop_keys(
                &sessions,
                &[ThreadKey("codex/missing".into())],
                DropTarget::Section("pinned".into()),
            )
            .unwrap_err();
        assert_eq!(err, "スレッドが見つかりません");
        let key = ThreadKey::of(&sessions[0]);
        let err = sidebar
            .drop_keys(&sessions, &[key], DropTarget::Section("nope".into()))
            .unwrap_err();
        assert_eq!(err, "移動先が見つかりません");
    }

    #[test]
    fn archive_pin_undo_preserves_an_unpin_saved_after_the_move() {
        for background in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let sessions = [
                session("first", "first", TurnStatus::Completed),
                session("second", "second", TurnStatus::Completed),
            ];
            let first = ThreadKey::of(&sessions[0]);
            let second = ThreadKey::of(&sessions[1]);
            let mut sidebar = Sidebar::load_from(home.path().to_owned());
            sidebar.pin(&sessions, &first).unwrap();
            sidebar.pin(&sessions, &second).unwrap();
            sidebar.move_pin(&sessions, &second, -1).unwrap();
            assert_eq!(sidebar.store.threads[&first].pin, Some(1));

            MetaStore::update_pin(home.path(), first.clone(), threads::ThreadPin::Unpin, sidebar.now_ms + 1).unwrap();
            if background {
                sidebar.start_background_saves();
            }
            sidebar.undo().unwrap();
            drop(sidebar.take_writer());
            let saved = MetaStore::load(home.path()).unwrap();
            assert!(saved.threads.get(&first).is_none_or(|meta| meta.pin.is_none()));
        }
    }

    #[test]
    fn writer_persists_metadata_changes_and_undo_in_submission_order() {
        let home = tempfile::tempdir().unwrap();
        let sessions = [
            session("first", "first", TurnStatus::Completed),
            session("second", "second", TurnStatus::Completed),
        ];
        let first = ThreadKey::of(&sessions[0]);
        let second = ThreadKey::of(&sessions[1]);
        let mut sidebar = Sidebar::load_from(home.path().to_owned());
        sidebar.now_ms = 10;
        sidebar.start_background_saves();
        sidebar.pin(&sessions, &first).unwrap();
        sidebar.archive(&sessions, &second).unwrap();
        sidebar.undo().unwrap();
        drop(sidebar.take_writer());
        let stored = MetaStore::load(home.path()).unwrap();
        assert_eq!(stored.threads, sidebar.store.threads);
        assert!(stored.threads[&first].pin.is_some());
        assert!(!stored.threads.contains_key(&second));
    }

    #[test]
    fn disk_check_skips_own_save_and_absorbs_external_changes() {
        fn wait_for(mut done: impl FnMut() -> bool, message: &str) {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(3);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "{message}");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }

        fn save_external(base: &Path, key: ThreadKey, stamp: std::time::SystemTime) {
            let mut disk = MetaStore::load(base).unwrap();
            disk.pin(key, 20);
            disk.save(base).unwrap();
            std::fs::File::options().write(true).open(threads::threads_path(base)).unwrap()
                .set_modified(stamp).unwrap();
        }

        let home = tempfile::tempdir().unwrap();
        let base = home.path();
        let sessions = [session("local", "local", TurnStatus::Completed)];
        let local_key = ThreadKey::of(&sessions[0]);
        let mut sidebar = Sidebar::load_from(base.to_owned());
        sidebar.now_ms = 10;
        sidebar.start_background_saves();
        sidebar.pin(&sessions, &local_key).unwrap();

        let writer = sidebar.writer.as_ref().unwrap().clone();
        let timeout = std::time::Duration::from_secs(3);
        wait_for(|| writer.done.load(Ordering::Acquire) == sidebar.sent, "local save did not finish");
        assert!(!sidebar.absorb_disk());
        assert!(sidebar.disk_stamp.is_some());
        assert!(sidebar.disk_check_pending);

        let own_check = writer.results.lock().unwrap().recv_timeout(timeout).unwrap();
        assert!(own_check.checked);
        assert_eq!(own_check.stamp, sidebar.disk_stamp);
        assert!(own_check.disk.is_none(), "the worker reloaded its own save");
        sidebar.disk_check_pending = false;

        let external_key = ThreadKey("codex/external".into());
        let external_stamp = own_check.stamp.unwrap().modified + std::time::Duration::from_secs(2);
        save_external(base, external_key.clone(), external_stamp);
        wait_for(|| sidebar.absorb_disk(), "external change was not absorbed");
        assert!(sidebar.store.threads[&external_key].pin.is_some());

        let interleaved_key = ThreadKey("codex/interleaved".into());
        save_external(base, interleaved_key.clone(), external_stamp + std::time::Duration::from_secs(2));
        sidebar.undo().unwrap();
        wait_for(|| sidebar.absorb_disk(), "external change preceding the undo was not absorbed");
        assert!(sidebar.store.threads[&interleaved_key].pin.is_some());
        assert!(!sidebar.store.threads.contains_key(&local_key));
    }

    #[test]
    fn unreadable_store_survives_startup_and_saves_until_repaired() {
        for background in [false, true] {
            let home = tempfile::tempdir().unwrap();
            let base = home.path();
            let sessions = [session("s", "one", TurnStatus::Completed)];
            let key = ThreadKey::of(&sessions[0]);
            let mut pending = PendingQueue::default();
            pending.enqueue(PendingOp::Pin { key: key.clone() }, 1);
            pending.save(base).unwrap();
            let path = threads::threads_path(base);
            std::fs::write(&path, b"broken").unwrap();

            let mut sidebar = Sidebar::load_from(base.to_owned());
            assert_eq!(sidebar.visible_toast().unwrap().message, "スレッド情報を読めません");
            if background {
                sidebar.start_background_saves();
            }
            sidebar.archive(&sessions, &key).unwrap();
            sidebar.persist_now();
            drop(sidebar);
            assert_eq!(std::fs::read(&path).unwrap(), b"broken");
            assert_eq!(PendingQueue::load(base).unwrap().items.len(), 2);

            MetaStore::default().save(base).unwrap();
            let reopened = Sidebar::load_from(base.to_owned());
            assert!(reopened.pending.items.is_empty());
            assert!(matches!(reopened.store.threads[&key].placement, threads::Placement::Archived { .. }));
        }
    }

    #[test]
    fn persist_failure_enqueues_and_flush_on_load() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let base = std::env::temp_dir().join(format!(
            "hisyocode-pending-{}-{n}",
            std::process::id()
        ));
        assert!(
            !base.starts_with("/tmp/emptyhome"),
            "outbox home must not be the cargo HOME sandbox"
        );
        std::fs::create_dir_all(&base).unwrap();
        let sessions = vec![session("s", "one", TurnStatus::Completed)];
        let key = ThreadKey::of(&sessions[0]);
        {
            let mut sidebar = Sidebar::load_from(base.clone());
            sidebar.now_ms = 10;
            let path = hisyocode_core::threads::threads_path(&base);
            let _ = std::fs::remove_file(&path);
            std::fs::create_dir_all(&path).unwrap();
            sidebar.pin(&sessions, &key).unwrap();
            assert!(sidebar.store.threads.get(&key).unwrap().pin.is_some());
            assert_eq!(sidebar.pending.items.len(), 1);
            std::fs::remove_dir(&path).unwrap();
        }
        let loaded = Sidebar::load_from(base.clone());
        assert_eq!(loaded.store.threads.get(&key).unwrap().pin, Some(0));
        assert!(loaded.pending.items.is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}

pub(crate) fn hide_provider_segments(
    hidden: &std::collections::BTreeSet<ThreadKey>,
    sections: &mut [(String, String, Vec<ThreadKey>)],
    parents: &mut std::collections::BTreeMap<ThreadKey, ThreadKey>,
    children: &mut std::collections::BTreeMap<ThreadKey, Vec<ThreadKey>>,
) {
    if hidden.is_empty() {
        return;
    }
    for (_, _, keys) in sections {
        keys.retain(|key| !hidden.contains(key));
    }
    parents.retain(|key, parent| !hidden.contains(key) && !hidden.contains(parent));
    children.retain(|key, keys| {
        keys.retain(|child| !hidden.contains(child));
        !hidden.contains(key) && !keys.is_empty()
    });
}
