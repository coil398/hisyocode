//! サイドバーの区分とピン・settle・snooze・archive。操作は core の MetaStore。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};

use hisyocode_core::pending::{PendingOp, PendingQueue};
use hisyocode_core::session::Session;
use hisyocode_core::threads::{
    self, AutoArchivePolicy, AutoSettle, AutoSettlePolicy, MetaStore, Sections, ThreadKey, ThreadMeta, Undo,
};

const DAY_MS: u64 = 86_400_000;
pub(super) const TOAST_MS: u64 = 4_000;
pub(crate) const ARCHIVE_SECTION: &str = "archive";
pub(crate) const DONE_SECTION: &str = "done";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toast {
    pub message: String,
    pub expires_at: u64,
    pub revision: u64,
    pub(crate) undoable: bool,
    paused_at: Option<u64>,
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
    Changes(Vec<(ThreadKey, Option<ThreadMeta>)>),
    Snapshot(MetaStore),
}

#[derive(Debug)]
pub(crate) struct SidebarWriter {
    sender: Option<mpsc::Sender<(MetadataUpdate, Vec<PendingOp>, u64)>>,
    /// Updates the worker has finished; compared with `Sidebar::sent`.
    done: Arc<AtomicU64>,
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
    pub last_undos: Vec<Undo>,
    pub toast: Option<Toast>,
    toast_revision: u64,
    pub now_ms: u64,
    persist: bool,
    store_unreadable: bool,
    base: Option<PathBuf>,
    pub pending: PendingQueue,
    writer: Option<Arc<SidebarWriter>>,
    sent: u64,
    disk_stamp: Option<std::time::SystemTime>,
    pub auto_settle_enabled: bool,
    pub auto_archive: AutoArchivePolicy,
    pub collapsed: bool,
    pub sort: hisyocode_core::sidebar_layout::ThreadSort,
}

fn archive_off() -> AutoArchivePolicy {
    AutoArchivePolicy { enabled: false, idle_hours: hisyocode_core::extra::archive_after_hours() }
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            store: MetaStore::default(),
            last_undos: Vec::new(),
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
        let loaded = MetaStore::load(&base);
        let store_unreadable = loaded.is_err();
        let mut store = loaded.unwrap_or_default();
        let now_ms = now_ms();
        let mut pending = PendingQueue::load(&base).unwrap_or_default();
        if !store_unreadable && !pending.items.is_empty() {
            let snapshot = pending.clone();
            if let Err(error) = pending.flush(&mut store, now_ms) {
                hisyocode_core::dlog::err("sidebar.pending.flush", &error);
            }
            if store.save(&base).is_ok() {
                let _ = pending.save(&base);
            } else {
                pending = snapshot;
            }
        }
        Self {
            store,
            last_undos: Vec::new(),
            toast: store_unreadable.then(|| Toast {
                message: "スレッド情報を読めません".into(),
                expires_at: now_ms.saturating_add(TOAST_MS),
                revision: 0,
                undoable: false,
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
            disk_stamp: None,
            auto_settle_enabled: true,
            auto_archive: archive_off(),
            collapsed: false,
            sort: Default::default(),
        }
    }

    pub(crate) fn start_background_saves(&mut self) {
        let (sender, snapshots) = mpsc::channel();
        let base = self.base();
        let mut pending = std::mem::take(&mut self.pending);
        let mut store = self.store.clone();
        let writable = !self.store_unreadable;
        let done = Arc::new(AtomicU64::new(self.sent));
        let finished = done.clone();
        let worker = std::thread::spawn(move || {
            while let Ok((update, ops, now)) = snapshots.recv() {
                let _span = hisyocode_core::dlog::slow("sidebar.metadata.save");
                let changes = match update {
                    MetadataUpdate::Snapshot(snapshot) => {
                        store = snapshot;
                        None
                    }
                    MetadataUpdate::Changes(changes) => {
                        for (key, meta) in &changes {
                            if let Some(meta) = meta {
                                store.threads.insert(key.clone(), meta.clone());
                            } else {
                                store.threads.remove(key);
                            }
                        }
                        Some(changes)
                    }
                };
                Self::save_snapshot(&base, writable.then_some(&store), changes.as_deref(), &mut pending, ops, now);
                finished.fetch_add(1, Ordering::Release);
            }
        });
        self.writer = Some(Arc::new(SidebarWriter {
            sender: Some(sender),
            done,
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

    pub fn auto_settle(&mut self, sessions: &[Session]) {
        let due = threads::due_for_settle(
            sessions,
            &self.store,
            AutoSettlePolicy {
                enabled: self.auto_settle_enabled,
                idle_days: 7,
            },
            self.now_ms,
        );
        let mut undos = Vec::new();
        let mut ops = Vec::new();
        for key in due {
            ops.push(PendingOp::Settle { key: key.clone() });
            undos.push(self.store.settle(key, self.now_ms));
        }
        self.persist_undos(undos, ops);
    }

    pub fn auto_archive(&mut self, sessions: &[Session]) -> Vec<ThreadKey> {
        let due = threads::due_for_archive(sessions, &self.store, self.auto_archive, self.now_ms);
        let mut undos = Vec::new();
        let mut ops = Vec::new();
        for key in &due {
            ops.push(PendingOp::Archive { key: key.clone() });
            undos.push(self.store.archive(key.clone(), self.now_ms));
        }
        self.persist_undos(undos, ops);
        due
    }

    pub fn pin(&mut self, sessions: &[Session], key: &ThreadKey) -> Result<(), String> {
        self.require(sessions, key)?;
        let undo = self.store.pin(key.clone(), self.now_ms);
        self.commit(undo, PendingOp::Pin { key: key.clone() }, "ピン留め");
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
        let mut list = self.sections(sessions).pinned;
        let Some(index) = list.iter().position(|item| item == key) else {
            return Err("ピン留めされていません".into());
        };
        let next = index as i32 + delta;
        if next < 0 || (next as usize) >= list.len() {
            return Ok(());
        }
        list.remove(index);
        list.insert(next as usize, key.clone());
        let undos = self.store.set_pins(&list, self.now_ms);
        self.commit_all(undos, vec![PendingOp::SetPins { keys: list }], "並べ替え");
        Ok(())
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
            paused_at: None,
        });
    }

    pub fn set_toast_hovered(&mut self, revision: u64, hovered: bool) {
        self.sync_clock();
        let Some(toast) = self.toast.as_mut().filter(|toast| toast.revision == revision) else { return };
        if hovered {
            if toast.paused_at.is_none() && self.now_ms < toast.expires_at {
                toast.paused_at = Some(self.now_ms);
            }
        } else if let Some(paused_at) = toast.paused_at.take() {
            toast.expires_at = toast.expires_at.saturating_add(self.now_ms.saturating_sub(paused_at));
        }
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
        self.store.restore_all(&undos);
        self.toast = None;
        self.persist_or_enqueue(Some(&undos), Vec::new());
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
        self.last_undos = undos;
        self.show_toast(message, true);
    }

    fn persist_undos(&mut self, undos: Vec<Undo>, ops: Vec<PendingOp>) {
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

    fn persist_or_enqueue(&mut self, changed: Option<&[Undo]>, ops: Vec<PendingOp>) {
        if !self.persist {
            return;
        }
        if let Some(sender) = self.writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
            let update = changed.map_or_else(
                || MetadataUpdate::Snapshot(self.store.clone()),
                |undos| MetadataUpdate::Changes(undos.iter().map(|undo| {
                    (undo.key.clone(), self.store.threads.get(&undo.key).cloned())
                }).collect()),
            );
            if sender.send((update, ops, self.now_ms)).is_err() {
                hisyocode_core::dlog::err("sidebar.metadata.save", "writer disconnected");
            } else {
                self.sent += 1;
            }
        } else {
            let changes: Option<Vec<_>> = changed.map(|undos| undos.iter().map(|undo| {
                (undo.key.clone(), self.store.threads.get(&undo.key).cloned())
            }).collect());
            Self::save_snapshot(&self.base(), (!self.store_unreadable).then_some(&self.store), changes.as_deref(), &mut self.pending, ops, self.now_ms);
        }
    }

    /// Picks up what another running hisyocode wrote, so neither app rolls the
    /// other back. Waits until our own queued writes are on disk.
    pub(crate) fn absorb_disk(&mut self) -> bool {
        if !self.persist || self.store_unreadable {
            return false;
        }
        if self.writer.as_ref().is_some_and(|writer| writer.done.load(Ordering::Acquire) != self.sent) {
            return false;
        }
        let base = self.base();
        let stamp = std::fs::metadata(threads::threads_path(&base)).and_then(|meta| meta.modified()).ok();
        if stamp.is_none() || stamp == self.disk_stamp {
            return false;
        }
        self.disk_stamp = stamp;
        match MetaStore::load(&base) {
            Ok(disk) => self.store.absorb(disk, false),
            Err(_) => false,
        }
    }

    fn save_snapshot(
        base: &Path, store: Option<&MetaStore>, changes: Option<&[(ThreadKey, Option<ThreadMeta>)]>,
        pending: &mut PendingQueue, ops: Vec<PendingOp>, now: u64,
    ) {
        let saved = store.is_some_and(|store| match changes {
            Some(changes) => MetaStore::save_changes(base, changes).is_ok(),
            None => store.save_merged(base).is_ok(),
        });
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
