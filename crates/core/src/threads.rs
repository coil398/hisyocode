//! スレッドの pin / archive / settle / snooze。エージェントのログには書かない。

use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::session::{AgentKind, Session, SessionId, Timestamp, TurnStatus};

const CORRUPT: &str = "corrupt threads file";
const IO: &str = "threads file";
static META_WRITE: std::sync::Mutex<()> = std::sync::Mutex::new(());
const DAY_MS: u64 = 86_400_000;

/// 安定キー `"<agent>/<session id>"`。
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ThreadKey(pub String);

impl ThreadKey {
    pub fn of(session: &Session) -> Self {
        Self::with_id(session, &session.id.0)
    }

    pub fn of_agent(info: &crate::agent::ThreadInfo) -> Self {
        Self::for_runtime(&info.provider.0, &info.thread_id.0)
    }

    pub fn with_id(session: &Session, id: &str) -> Self {
        Self(format!("{}/{id}", agent_label(&session.agent)))
    }

    pub fn for_runtime(runtime: &str, id: &str) -> Self {
        let agent = crate::event_replay::agent_kind(runtime);
        Self(format!("{}/{id}", agent_label(&agent)))
    }
}

fn agent_label(agent: &AgentKind) -> String {
    match agent {
        AgentKind::Codex => "codex".to_string(),
        AgentKind::Claude => "claude".to_string(),
        AgentKind::Cursor => "cursor".to_string(),
        AgentKind::Grok => "grok".to_string(),
        AgentKind::OpenCode => "opencode".to_string(),
        AgentKind::Devin => "devin".to_string(),
        AgentKind::DeepSeek => "deepseek".to_string(),
        AgentKind::Sakana => "sakana".to_string(),
        AgentKind::Other(name) => format!("other:{}", name.to_lowercase()),
    }
}

/// スレッドの置き場。pin は別フィールドで、snooze が切れても残る。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum Placement {
    #[default]
    Active,
    Settled { at: Timestamp },
    Archived { at: Timestamp },
    Snoozed { until: Timestamp },
    /// 一覧から隠すだけ。エージェントのログは消さない。
    Deleted { at: Timestamp },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AutoSettle {
    #[default]
    Follow,
    Never,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreadMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<crate::session::PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launch_route: Option<crate::links::Route>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<crate::agent::CodexSpeed>,
    /// Claude の ultracode。思考量とは別に、スレッドで選んだオン・オフを覚える。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ultracode: Option<bool>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "is_default_title")]
    pub generated_title: crate::titles::Cached,
    /// pin された並び。小さいほど先。
    #[serde(default)]
    pub pin: Option<u32>,
    /// サイドセッションのスレッド。一覧に出さない。
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub side_session: bool,
    /// Active の手動位置。小さいほど先。
    #[serde(default)]
    pub order: Option<u32>,
    #[serde(default)]
    pub placement: Placement,
    #[serde(default)]
    pub auto_settle: AutoSettle,
    #[serde(default)]
    pub changed_at: Timestamp,
    /// hisyocode が作ったフォーク / 切替の親。
    #[serde(default)]
    pub parent: Option<ThreadKey>,
    /// エージェントがこのスレッドを始めたときの、始めた側。一覧の入れ子だけに使い、
    /// 停止・完了・アーカイブでは `parent` のように扱わない。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub launched_by: Option<ThreadKey>,
    /// 手動または自動でつないだ PR と Issue。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub links: Vec<crate::prlink::PrLink>,
    /// 手で外したつなぎの URL。自動のひも付けで戻さない。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unlinked: Vec<String>,
    /// 手で完了やアーカイブを解除した時刻。放置時間はここから数え直す。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kept_at: Option<Timestamp>,
    /// Whether the current PR closure has been handled or dismissed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_pr_handled: Option<bool>,
    /// Whether manual restore dismissed completion for the current merged PRs.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub merged_pr_handled: bool,
    /// 自由に付けたラベル。一覧の絞り込みと検索に使う。
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub labels: Vec<String>,
}

impl Default for ThreadMeta {
    fn default() -> Self {
        Self {
            permission_mode: None,
            launch_route: None,
            model_override: None,
            effort: None,
            service_tier: None,
            ultracode: None,
            title: None,
            generated_title: Default::default(),
            pin: None,
            side_session: false,
            order: None,
            placement: Placement::Active,
            auto_settle: AutoSettle::Follow,
            changed_at: 0,
            parent: None,
            launched_by: None,
            links: Vec::new(),
            unlinked: Vec::new(),
            kept_at: None,
            closed_pr_handled: None,
            merged_pr_handled: false,
            labels: Vec::new(),
        }
    }
}

/// 操作の直前。`previous` が None ならそのキーは無かった。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Undo {
    pub key: ThreadKey,
    pub previous: Option<ThreadMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MetaStore {
    pub version: u32,
    #[serde(default)]
    pub threads: BTreeMap<ThreadKey, ThreadMeta>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSidebarState {
    pub key: ThreadKey,
    pub pin: Option<u32>,
    pub updated_at: Timestamp,
    pub unread: bool,
    pub read: crate::ui_prefs::ThreadRead,
}

impl ThreadSidebarState {
    pub fn new(
        key: ThreadKey, store: &MetaStore, reads: &crate::ui_prefs::ThreadReads,
        session: Option<&Session>, now: Timestamp,
    ) -> Self {
        let meta = store.threads.get(&key);
        let read = reads.0.get(&key).cloned().unwrap_or_default();
        let pin = active_pin(session, meta, now);
        Self { key, pin, updated_at: meta.map_or(0, |meta| meta.changed_at), unread: read.unread(), read }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "action")]
pub enum ThreadPin {
    Pin,
    Unpin,
    Relative { target: ThreadKey, after: bool },
}

impl Default for MetaStore {
    fn default() -> Self {
        Self {
            version: 1,
            threads: BTreeMap::new(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct AutoPlacementCandidate {
    pub key: ThreadKey,
    updated_at: Option<Timestamp>,
    kept_at: Option<Timestamp>,
    wakes_early: bool,
    requires_merged_pr: bool,
}

impl AutoPlacementCandidate {
    pub fn new(key: ThreadKey, session: &Session, store: &MetaStore) -> Self {
        let kept_at = store.threads.get(&key).and_then(|meta| meta.kept_at);
        Self { key, updated_at: session.updated_at, kept_at, wakes_early: wakes_early(session), requires_merged_pr: false }
    }

    pub fn for_settle(key: ThreadKey, session: &Session, store: &MetaStore, policy: AutoSettlePolicy, now: Timestamp) -> Self {
        let requires_merged_pr = !idle_done(session, store.threads.get(&key), policy, now);
        Self { requires_merged_pr, ..Self::new(key, session, store) }
    }
}

impl MetaStore {
    pub fn begin_title(&mut self, key: ThreadKey, stage: crate::titles::Stage, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            if meta.title.is_some() || is_deleted(Some(meta)) || meta.generated_title.attempted == Some(stage) {
                return false;
            }
            meta.generated_title.attempted = Some(stage);
            true
        })
    }

    pub fn finish_title(&mut self, key: ThreadKey, title: String, explicit: bool, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            if meta.title.is_some() || is_deleted(Some(meta)) {
                return false;
            }
            meta.generated_title.title = Some(title);
            if explicit {
                meta.generated_title.attempted = Some(crate::titles::Stage::Refined);
            }
            true
        })
    }

    pub fn set_title(&mut self, key: ThreadKey, title: &str, now: Timestamp) -> Undo {
        let title = normalize_title(title);
        self.edit(key, now, |meta| {
            if meta.title == title {
                return false;
            }
            meta.title = title;
            true
        })
    }

    /// ラベルを足す・外す。空白だけの名前は無視し、同じ名前は 1 つにまとめる。
    pub fn change_labels(&mut self, key: ThreadKey, add: &[String], remove: &[String], now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            let mut next = meta.labels.clone();
            next.retain(|label| !remove.contains(label));
            for label in add {
                let label = label.trim();
                if !label.is_empty() && !next.iter().any(|item| item == label) {
                    next.push(label.chars().take(40).collect());
                }
            }
            if next == meta.labels {
                return false;
            }
            meta.labels = next;
            true
        })
    }

    pub fn set_parent(&mut self, key: ThreadKey, parent: Option<ThreadKey>, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            if meta.parent == parent {
                return false;
            }
            meta.parent = parent;
            true
        })
    }

    pub fn set_launched_by(&mut self, key: ThreadKey, launcher: Option<ThreadKey>, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            let changed = meta.launched_by != launcher;
            meta.launched_by = launcher;
            changed
        })
    }

    /// 同じ URL のつなぎがあれば置き換え、なければ末尾に足す。
    pub fn link(&mut self, key: ThreadKey, link: crate::prlink::PrLink, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            let forgot = meta.unlinked.len();
            meta.unlinked.retain(|url| *url != link.url);
            let forgot = meta.unlinked.len() != forgot;
            use crate::prlink::{LinkKind, PrState};
            if new_or_merged_pr(&meta.links, &link) {
                meta.merged_pr_handled = false;
            }
            if link.kind == LinkKind::Pr && link.state == PrState::Closed
                && !meta.links.iter().any(|item| item.url == link.url && item.state == PrState::Closed)
            {
                meta.closed_pr_handled = Some(false);
            }
            match meta.links.iter_mut().find(|item| item.url == link.url) {
                Some(item) if *item == link => return forgot,
                Some(item) => *item = link,
                None => meta.links.push(link),
            }
            true
        })
    }

    pub fn unlink(&mut self, key: ThreadKey, url: &str, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            let before = meta.links.len();
            meta.links.retain(|item| item.url != url);
            let removed = meta.links.len() != before;
            if removed && !meta.unlinked.iter().any(|item| item == url) {
                meta.unlinked.push(url.to_owned());
            }
            removed
        })
    }

    /// 既存 pin の末尾に置く。すでに末尾なら変えない。
    pub fn pin(&mut self, key: ThreadKey, now: Timestamp) -> Undo {
        let next = next_pin(&self.threads, &key);
        self.edit(key, now, |meta| {
            if meta.pin == Some(next) {
                return false;
            }
            meta.pin = Some(next);
            true
        })
    }

    pub fn unpin(&mut self, key: ThreadKey, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            if meta.pin.is_none() {
                return false;
            }
            meta.pin = None;
            true
        })
    }

    pub fn change_pin(&mut self, key: ThreadKey, change: ThreadPin, now: Timestamp) -> Vec<Undo> {
        match change {
            ThreadPin::Pin if self.threads.get(&key).is_none_or(|meta| meta.pin.is_none()) => {
                vec![self.pin(key, now)]
            }
            ThreadPin::Pin => Vec::new(),
            ThreadPin::Unpin => vec![self.unpin(key, now)],
            ThreadPin::Relative { target, after } => {
                let mut pins: Vec<_> = self.threads.iter().filter_map(|(key, meta)| Some((meta.pin?, key.clone()))).collect();
                pins.sort_unstable();
                let mut ordered: Vec<_> = pins.into_iter().map(|(_, key)| key).collect();
                if crate::sidebar_layout::move_relative(&mut ordered, &key, &target, after) {
                    ordered.into_iter().enumerate().filter_map(|(index, key)| {
                        let pin = Some(u32::try_from(index).unwrap_or(u32::MAX));
                        if self.threads[&key].pin == pin {
                            return None;
                        }
                        Some(self.edit(key, now, |meta| {
                            meta.pin = pin;
                            true
                        }))
                    }).collect()
                } else {
                    Vec::new()
                }
            }
        }
    }

    /// Settled にし、pin を外す。
    pub fn settle(&mut self, key: ThreadKey, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            let placement = Placement::Settled { at: now };
            if meta.placement == placement && meta.pin.is_none() {
                return false;
            }
            meta.pin = None;
            meta.placement = placement;
            true
        })
    }

    pub fn unsettle(&mut self, key: ThreadKey, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            if !matches!(meta.placement, Placement::Settled { .. }) {
                return false;
            }
            meta.placement = Placement::Active;
            meta.kept_at = Some(now);
            if pr_merged(meta) {
                meta.merged_pr_handled = true;
            }
            if meta.closed_pr_handled.is_some() || pr_closed(meta) {
                meta.closed_pr_handled = Some(true);
            }
            true
        })
    }

    /// `until <= now` のときは何もしない。
    pub fn snooze(&mut self, key: ThreadKey, until: Timestamp, now: Timestamp) -> Undo {
        if until <= now {
            let previous = self.threads.get(&key).cloned();
            return Undo { key, previous };
        }
        self.edit(key, now, |meta| {
            let placement = Placement::Snoozed { until };
            if meta.placement == placement {
                return false;
            }
            meta.placement = placement;
            true
        })
    }

    pub fn wake(&mut self, key: ThreadKey, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            if !matches!(meta.placement, Placement::Snoozed { .. }) {
                return false;
            }
            meta.placement = Placement::Active;
            true
        })
    }

    pub fn archive(&mut self, key: ThreadKey, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            let placement = Placement::Archived { at: now };
            if meta.placement == placement {
                return false;
            }
            meta.placement = placement;
            true
        })
    }

    pub fn unarchive(&mut self, key: ThreadKey, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            if !matches!(meta.placement, Placement::Archived { .. }) {
                return false;
            }
            meta.placement = Placement::Active;
            meta.kept_at = Some(now);
            if pr_merged(meta) {
                meta.merged_pr_handled = true;
            }
            if meta.closed_pr_handled.is_some() || pr_closed(meta) {
                meta.closed_pr_handled = Some(true);
            }
            true
        })
    }

    /// 一覧から隠す。エージェントのログや hisyocode のイベントファイルは消さない。
    pub fn delete(&mut self, key: ThreadKey, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            let placement = Placement::Deleted { at: now };
            if meta.placement == placement {
                return false;
            }
            meta.placement = placement;
            true
        })
    }

    pub fn set_auto_settle(&mut self, key: ThreadKey, auto_settle: AutoSettle, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            if meta.auto_settle == auto_settle {
                return false;
            }
            meta.auto_settle = auto_settle;
            true
        })
    }

    pub fn remove(&mut self, key: ThreadKey, _now: Timestamp) -> Undo {
        let previous = self.threads.remove(&key);
        Undo { key, previous }
    }

    pub fn restore(&mut self, undo: &Undo) {
        match &undo.previous {
            Some(meta) if !blank(meta) => {
                self.threads.insert(undo.key.clone(), meta.clone());
            }
            _ => {
                self.threads.remove(&undo.key);
            }
        }
    }

    pub fn restore_all(&mut self, undos: &[Undo]) {
        for undo in undos.iter().rev() {
            self.restore(undo);
        }
    }

    /// 各キーを Settled にする。
    pub fn settle_many(&mut self, keys: &[ThreadKey], now: Timestamp) -> Vec<Undo> {
        keys.iter().map(|key| self.settle(key.clone(), now)).collect()
    }

    /// ピンの並びを `ordered` にし、番号を 0 から振り直す。Settled / Snoozed / Archived は外す。
    pub fn set_pins(&mut self, ordered: &[ThreadKey], now: Timestamp) -> Vec<Undo> {
        ordered
            .iter()
            .enumerate()
            .map(|(index, key)| {
                let want = u32::try_from(index).unwrap_or(u32::MAX);
                self.edit(key.clone(), now, |meta| {
                    let activate = !matches!(meta.placement, Placement::Active);
                    if activate {
                        meta.placement = Placement::Active;
                    }
                    if meta.pin == Some(want) && !activate {
                        return false;
                    }
                    meta.pin = Some(want);
                    true
                })
            })
            .collect()
    }

    /// Active の並びを `ordered` にし、番号を 0 から振り直す。ピンは外す。
    pub fn set_orders(&mut self, ordered: &[ThreadKey], now: Timestamp) -> Vec<Undo> {
        ordered
            .iter()
            .enumerate()
            .map(|(index, key)| {
                let want = u32::try_from(index).unwrap_or(u32::MAX);
                self.edit(key.clone(), now, |meta| {
                    let mut changed = false;
                    if meta.pin.is_some() {
                        meta.pin = None;
                        changed = true;
                    }
                    if !matches!(meta.placement, Placement::Active) {
                        meta.placement = Placement::Active;
                        changed = true;
                    }
                    if meta.order != Some(want) {
                        meta.order = Some(want);
                        changed = true;
                    }
                    changed
                })
            })
            .collect()
    }

    /// ファイルが無いときは空。壊れているときは上書きしない。
    pub fn load(base: &Path) -> Result<Self, &'static str> {
        let path = threads_path(base);
        let raw = match fs::read_to_string(&path) {
            Ok(raw) => raw,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(_) => return Err(CORRUPT),
        };
        let mut store: Self = serde_json::from_str(&raw).map_err(|_| CORRUPT)?;
        if store.version != 1 {
            return Err(CORRUPT);
        }
        store.threads.retain(|_, meta| !blank(meta));
        Ok(store)
    }

    pub fn save(&self, base: &Path) -> Result<(), &'static str> {
        let _lease = write_lease(base)?;
        self.save_locked(base)
    }

    fn save_locked(&self, base: &Path) -> Result<(), &'static str> {
        let path = threads_path(base);
        let Some(dir) = path.parent() else {
            return Err(IO);
        };
        ensure_dir(dir)?;
        let mut body = serde_json::to_vec_pretty(&self.persisted()).map_err(|_| IO)?;
        body.push(b'\n');
        save_atomic(dir, &path, &body)
    }

    /// Another running app may have written the file since we read it.
    /// `other` wins where it is newer; on a tie `other_wins_tie` decides.
    pub fn absorb(&mut self, other: MetaStore, other_wins_tie: bool) -> bool {
        let mut changed = false;
        for (key, meta) in other.threads {
            let take = self.threads.get(&key).is_none_or(|mine| {
                meta.changed_at > mine.changed_at
                    || (other_wins_tie && meta.changed_at == mine.changed_at)
            });
            if take && self.threads.get(&key) != Some(&meta) {
                self.threads.insert(key, meta);
                changed = true;
            }
        }
        changed
    }

    pub fn absorb_disk(&mut self, disk: MetaStore) -> bool {
        let mut changed = false;
        for (key, meta) in &mut self.threads {
            let pin = disk.threads.get(key).and_then(|saved| saved.pin);
            changed |= meta.pin != pin;
            meta.pin = pin;
        }
        self.threads.retain(|_, meta| !blank(meta));
        self.absorb(disk, true) || changed
    }

    /// Writes only these keys over what is on disk now, so edits by another
    /// running app to other threads survive.
    pub fn save_changes(base: &Path, changes: &[(ThreadKey, Option<ThreadMeta>)]) -> Result<(), &'static str> {
        let _lease = write_lease(base)?;
        let mut disk = Self::load(base)?;
        for (key, meta) in changes {
            match meta {
                Some(meta) => disk.threads.insert(key.clone(), meta.clone()),
                None => disk.threads.remove(key),
            };
        }
        disk.save_locked(base)
    }

    /// Read, edit and save the current store while holding the same write lease.
    pub fn edit_saved<T>(base: &Path, edit: impl FnOnce(&mut Self) -> (T, bool)) -> Result<T, &'static str> {
        let _lease = write_lease(base)?;
        let mut disk = Self::load(base)?;
        let (result, changed) = edit(&mut disk);
        if changed {
            disk.save_locked(base)?;
        }
        Ok(result)
    }

    pub fn replay_pending(base: &Path, queue: &mut crate::pending::PendingQueue, now: Timestamp) -> Result<Self, &'static str> {
        let _lease = write_lease(base)?;
        let mut disk = Self::load(base)?;
        if let Err(error) = queue.flush(&mut disk, now) {
            crate::dlog::err("sidebar.pending.flush", &error);
        }
        disk.save_locked(base)?;
        Ok(disk)
    }

    /// Apply changes to individual fields on the latest saved row.
    pub fn save_edits(base: &Path, edits: &[(Undo, Option<ThreadMeta>)], undoing: bool) -> Result<(), &'static str> {
        let _lease = write_lease(base)?;
        let mut disk = Self::load(base)?;
        for (undo, after) in edits {
            disk.apply_edit(&undo.key, undo.previous.as_ref(), after.as_ref(), undoing);
        }
        disk.save_locked(base)
    }

    pub fn apply_edit(&mut self, key: &ThreadKey, before: Option<&ThreadMeta>, after: Option<&ThreadMeta>, undo: bool) -> Undo {
        let default = ThreadMeta::default();
        let before = before.unwrap_or(&default);
        let after = after.unwrap_or(&default);
        let previous = self.threads.get(key).cloned();
        let mut meta = previous.clone().unwrap_or_default();
        macro_rules! edit_fields {
            ($($field:ident),+ $(,)?) => {
                $(if before.$field != after.$field && (!undo || meta.$field == before.$field) {
                    meta.$field.clone_from(&after.$field);
                })+
            };
        }
        // Undoing a pin addition removes the pin even when its saved rank
        // differs from the optimistic rank assigned by the sidebar.
        if before.pin != after.pin
            && (!undo || meta.pin == before.pin || (after.pin.is_none() && meta.pin.is_some()))
        {
            meta.pin = after.pin;
        }
        // Preserve a restore on disk if another writer already saved the PR transition.
        let pr_changed = !undo && after.links.iter().any(|link| new_or_merged_pr(&before.links, link));
        if pr_changed {
            if after.links.iter().any(|link| new_or_merged_pr(&before.links, link) && new_or_merged_pr(&meta.links, link)) {
                meta.merged_pr_handled = false;
            }
        } else {
            edit_fields!(merged_pr_handled);
        }
        edit_fields!(
            permission_mode, launch_route, model_override, effort, service_tier, ultracode,
            title, generated_title, order, placement, auto_settle, parent, launched_by,
            links, unlinked, kept_at, closed_pr_handled, labels,
        );
        if !undo && before.placement != after.placement && matches!(after.placement, Placement::Settled { .. }) {
            meta.pin = None;
        }
        if blank(&meta) {
            self.threads.remove(key);
        } else {
            meta.changed_at = meta.changed_at.max(after.changed_at);
            self.threads.insert(key.clone(), meta);
        }
        Undo { key: key.clone(), previous }
    }

    pub fn apply_auto_placement(&mut self, candidates: &[AutoPlacementCandidate], archive: bool, closed_pr: bool, now: Timestamp) -> Vec<ThreadKey> {
        let mut applied = Vec::new();
        for candidate in candidates {
            let AutoPlacementCandidate { key, updated_at, kept_at, wakes_early, requires_merged_pr } = candidate;
            let meta = self.threads.get(key);
            if meta.is_some_and(|meta| {
                (archive && meta.pin.is_some())
                    || ((!archive || closed_pr) && meta.auto_settle == AutoSettle::Never)
                    || (meta.kept_at.is_some() && meta.kept_at != *kept_at)
                    || (!archive && matches!(meta.placement, Placement::Settled { at } if *updated_at <= Some(at)))
                    || (!closed_pr && !wakes_early && matches!(effective_placement(meta, now), Placement::Snoozed { .. }))
                    || matches!(meta.placement, Placement::Archived { .. } | Placement::Deleted { .. })
            }) || (closed_pr && !meta.is_some_and(|meta| closed_pr_pending_after(meta, *updated_at)))
                || (*requires_merged_pr && !meta.is_some_and(merged_pr_pending))
            {
                continue;
            }
            let now = now.max(meta.map_or(0, |meta| meta.changed_at)).max(updated_at.unwrap_or(0));
            if archive {
                self.archive(key.clone(), now);
            } else {
                self.settle(key.clone(), now);
            }
            if closed_pr {
                self.threads.get_mut(key).unwrap().closed_pr_handled = Some(true);
            }
            applied.push(key.clone());
        }
        applied
    }

    pub fn save_auto_placement(base: &Path, candidates: &[AutoPlacementCandidate], archive: bool, closed_pr: bool, now: Timestamp)
        -> Result<Vec<ThreadKey>, &'static str>
    {
        Self::edit_saved(base, |disk| {
            let applied = disk.apply_auto_placement(candidates, archive, closed_pr, now);
            let changed = !applied.is_empty();
            (applied, changed)
        })
    }

    pub fn update_pin(base: &Path, key: ThreadKey, change: ThreadPin, now: Timestamp) -> Result<(), &'static str> {
        Self::edit_saved(base, |disk| {
            disk.change_pin(key, change, now);
            ((), true)
        })
    }

    /// Like `save`, but keeps entries on disk that are newer than ours.
    pub fn save_merged(&self, base: &Path) -> Result<(), &'static str> {
        let _lease = write_lease(base)?;
        let mut disk = Self::load(base)?;
        disk.absorb(self.clone(), true);
        disk.save_locked(base)
    }

    pub fn save_merged_without_pins(&self, base: &Path) -> Result<(), &'static str> {
        let _lease = write_lease(base)?;
        let mut disk = Self::load(base)?;
        let mut incoming = self.clone();
        for (key, meta) in &mut incoming.threads {
            meta.pin = disk.threads.get(key).and_then(|saved| saved.pin);
        }
        disk.absorb(incoming, true);
        disk.save_locked(base)
    }

    fn persisted(&self) -> Self {
        let mut threads = self.threads.clone();
        threads.retain(|_, meta| !blank(meta));
        Self {
            version: 1,
            threads,
        }
    }

    fn edit(&mut self, key: ThreadKey, now: Timestamp, apply: impl FnOnce(&mut ThreadMeta) -> bool) -> Undo {
        let previous = self.threads.get(&key).cloned();
        let mut meta = previous.clone().unwrap_or_default();
        if !apply(&mut meta) {
            return Undo { key, previous };
        }
        if blank(&meta) {
            self.threads.remove(&key);
        } else {
            meta.changed_at = now;
            self.threads.insert(key.clone(), meta);
        }
        Undo { key, previous }
    }
}

fn is_default_title(title: &crate::titles::Cached) -> bool {
    title == &crate::titles::Cached::default()
}

/// 表示する状態が Default と同じ記録は `changed_at` だけ残さない。
fn blank(meta: &ThreadMeta) -> bool {
    meta.permission_mode.is_none()
        && meta.launch_route.is_none()
        && meta.model_override.is_none()
        && meta.effort.is_none()
        && meta.ultracode.is_none()
        && meta.service_tier.is_none()
        && meta.title.is_none()
        && is_default_title(&meta.generated_title)
        && meta.pin.is_none()
        && meta.order.is_none()
        && meta.placement == Placement::Active
        && meta.auto_settle == AutoSettle::Follow
        && meta.parent.is_none()
        && meta.launched_by.is_none()
        && meta.links.is_empty()
        && meta.unlinked.is_empty()
        && meta.kept_at.is_none()
        && meta.closed_pr_handled.is_none()
        && !meta.merged_pr_handled
        && meta.labels.is_empty()
}

fn normalize_title(title: &str) -> Option<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }
    Some(trimmed.chars().take(200).collect())
}

/// 末尾の pin はそのまま。それ以外は最大値の次。
fn next_pin(threads: &BTreeMap<ThreadKey, ThreadMeta>, key: &ThreadKey) -> u32 {
    let current = threads.get(key).and_then(|meta| meta.pin);
    let max = threads.values().filter_map(|meta| meta.pin).max();
    match (current, max) {
        (Some(pin), Some(top)) if pin == top => pin,
        (_, Some(top)) => top.saturating_add(1),
        (_, None) => 0,
    }
}

/// Seed the permission selected at launch without replacing a saved desktop choice.
pub fn remember_launch_permission(
    base: &Path,
    id: &crate::agent::ThreadId,
    provider: &str,
    mode: crate::session::PermissionMode,
    now: Timestamp,
) -> Result<(), &'static str> {
    let _lease = write_lease(base)?;
    let key = ThreadKey::for_runtime(provider, &id.0);
    let mut store = MetaStore::load(base)?;
    let meta = store.threads.entry(key).or_default();
    if meta.permission_mode.is_none() {
        meta.permission_mode = Some(mode);
        meta.changed_at = now;
        store.save_locked(base)?;
    }
    Ok(())
}

pub fn threads_path(base: &Path) -> PathBuf {
    base.join(".hisyocode").join("threads.json")
}

/// `until <= now` の Snoozed は Active。
pub fn effective_placement(meta: &ThreadMeta, now: Timestamp) -> Placement {
    match meta.placement {
        Placement::Snoozed { until } if until <= now => Placement::Active,
        other => other,
    }
}

pub fn is_deleted(meta: Option<&ThreadMeta>) -> bool {
    matches!(meta.map(|item| item.placement), Some(Placement::Deleted { .. }))
}

pub fn is_archived(meta: Option<&ThreadMeta>) -> bool {
    matches!(meta.map(|item| item.placement), Some(Placement::Archived { .. }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sections {
    pub pinned: Vec<ThreadKey>,
    pub working: Vec<ThreadKey>,
    pub active: Vec<ThreadKey>,
    pub snoozed: Vec<ThreadKey>,
    pub settled: Vec<ThreadKey>,
    pub archived: Vec<ThreadKey>,
}

pub fn sections(sessions: &[Session], store: &MetaStore, now: Timestamp) -> Sections {
    sections_sorted(sessions, store, now, crate::sidebar_layout::ThreadSort::Manual)
}

pub fn sections_sorted(
    sessions: &[Session],
    store: &MetaStore,
    now: Timestamp,
    sort: crate::sidebar_layout::ThreadSort,
) -> Sections {
    use crate::sidebar_layout::ThreadSort;
    let mut pinned = Vec::new();
    let mut working = Vec::new();
    let mut active = Vec::new();
    let mut snoozed = Vec::new();
    let mut settled = Vec::new();
    let mut archived = Vec::new();
    let (running_parents, running_implicit_children) = running_children(sessions);

    for session in sessions {
        let key = ThreadKey::of(session);
        let meta = store.threads.get(&key);
        if meta.is_some_and(|meta| meta.side_session) {
            continue;
        }
        match resolved(session, meta, now) {
            Placement::Archived { at } => archived.push((at, key)),
            Placement::Deleted { .. } => {}
            Placement::Snoozed { until } => snoozed.push((until, key)),
            Placement::Settled { at } => {
                let by_sort = match sort {
                    ThreadSort::Manual => at,
                    ThreadSort::Created => session.started_at.unwrap_or(0),
                    ThreadSort::Recent => session.updated_at.unwrap_or(0),
                };
                settled.push((by_sort, key));
            }
            Placement::Active => {
                if let Some(pin) = meta.and_then(|item| item.pin) {
                    pinned.push((pin, key));
                } else if matches!(session.turns.last().map(|turn| &turn.status), Some(TurnStatus::Running))
                    || running_parents.contains(&session.id)
                    || (!running_implicit_children.is_empty() && session.turns.iter().flat_map(|turn| &turn.items).any(|item| {
                        matches!(item, crate::session::TurnItem::Subagent { child } if child != &session.id && running_implicit_children.contains(child))
                    })) {
                    working.push((if sort == ThreadSort::Created { session.started_at } else { last_spoke_at(session) }.unwrap_or(0), key));
                } else {
                    let order = if sort == ThreadSort::Manual { meta.and_then(|item| item.order) } else { None };
                    let at = if sort == ThreadSort::Created { session.started_at } else { session.updated_at };
                    active.push((order, at.unwrap_or(0), key));
                }
            }
        }
    }

    pinned.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    if sort != ThreadSort::Manual {
        working.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    }
    active.sort_by(|a, b| order_rank(a.0).cmp(&order_rank(b.0)).then(b.1.cmp(&a.1)).then(a.2.cmp(&b.2)));
    snoozed.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    settled.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    archived.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));

    Sections {
        pinned: pinned.into_iter().map(|(_, key)| key).collect(),
        working: working.into_iter().map(|(_, key)| key).collect(),
        active: active.into_iter().map(|(_, _, key)| key).collect(),
        snoozed: snoozed.into_iter().map(|(_, key)| key).collect(),
        settled: settled.into_iter().map(|(_, key)| key).collect(),
        archived: archived.into_iter().map(|(_, key)| key).collect(),
    }
}

/// 最後に発言した時刻。返答の途中で進む `updated_at` と違い、動作中に並びが変わらない。
fn last_spoke_at(session: &Session) -> Option<Timestamp> {
    session.turns.last().and_then(|turn| turn.started_at).or(session.updated_at)
}

/// 作業フォルダの末尾。無いときは「その他」。
pub fn project_label(session: &Session) -> String {
    if session.cwd.as_ref().is_some_and(|cwd| {
        crate::worktrees::is_scratch_path_str(&cwd.to_string_lossy())
    }) {
        return "一時作業".into();
    }
    session
        .cwd
        .as_ref()
        .and_then(|path| path.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| "その他".into())
}

/// 作業フォルダごとの通常スレッドを、新しいものから並べる。
pub fn project_groups(sessions: &[Session], store: &MetaStore) -> Vec<(String, Vec<ThreadKey>)> {
    project_groups_sorted(sessions, store, crate::sidebar_layout::ThreadSort::Manual)
}

pub fn project_groups_sorted(
    sessions: &[Session],
    store: &MetaStore,
    sort: crate::sidebar_layout::ThreadSort,
) -> Vec<(String, Vec<ThreadKey>)> {
    let mut buckets: std::collections::BTreeMap<String, Vec<(u64, ThreadKey)>> =
        std::collections::BTreeMap::new();
    for session in sessions {
        let key = ThreadKey::of(session);
        let meta = store.threads.get(&key);
        if meta.is_some_and(|meta| meta.side_session) || is_deleted(meta) || is_archived(meta) {
            continue;
        }
        let at = if sort == crate::sidebar_layout::ThreadSort::Created {
            session.started_at.or(session.updated_at)
        } else {
            last_spoke_at(session).or(session.started_at)
        }
        .unwrap_or(0);
        buckets
            .entry(project_label(session))
            .or_default()
            .push((at, key));
    }
    let mut groups: Vec<(u64, String, Vec<ThreadKey>)> = buckets
        .into_iter()
        .map(|(name, mut items)| {
            items.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
            let newest = items.first().map(|item| item.0).unwrap_or(0);
            (
                newest,
                name,
                items.into_iter().map(|(_, key)| key).collect(),
            )
        })
        .collect();
    groups.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    groups
        .into_iter()
        .map(|(_, name, keys)| (name, keys))
        .collect()
}

/// 期限切れ、失敗、未処理の承認、settle より新しい `updated_at` は Active。
pub fn resolved(session: &Session, meta: Option<&ThreadMeta>, now: Timestamp) -> Placement {
    let fallback = ThreadMeta::default();
    let placement = effective_placement(meta.unwrap_or(&fallback), now);
    match placement {
        Placement::Snoozed { .. } if wakes_early(session) => Placement::Active,
        Placement::Settled { at } if session.updated_at.is_some_and(|updated| updated > at) => Placement::Active,
        other => other,
    }
}

pub fn active_pin(session: Option<&Session>, meta: Option<&ThreadMeta>, now: Timestamp) -> Option<u32> {
    let meta = meta?;
    let pin = meta.pin?;
    let placement = session.map_or_else(|| effective_placement(meta, now), |session| resolved(session, Some(meta), now));
    (placement == Placement::Active).then_some(pin)
}

fn wakes_early(session: &Session) -> bool {
    !session.pending_approvals.is_empty()
        || matches!(
            session.turns.last().map(|turn| &turn.status),
            Some(TurnStatus::WaitingApproval | TurnStatus::Failed(_))
        )
}

fn running_children(sessions: &[Session]) -> (HashSet<&SessionId>, HashSet<&SessionId>) {
    let mut parents = HashSet::new();
    let mut implicit = HashSet::new();
    for session in sessions.iter().filter(|session| {
        matches!(session.turns.last().map(|turn| &turn.status), Some(TurnStatus::Running))
    }) {
        match &session.parent {
            Some(parent) if parent != &session.id => { parents.insert(parent); }
            None => { implicit.insert(&session.id); }
            _ => {}
        }
    }
    (parents, implicit)
}

fn child_running(session: &Session, sessions: &[Session]) -> bool {
    crate::subagents::children(sessions, session).iter().any(|child| {
        !child.pending_approvals.is_empty()
            || matches!(child.turns.last().map(|turn| &turn.status), Some(TurnStatus::Running | TurnStatus::WaitingApproval))
    })
}

fn order_rank(order: Option<u32>) -> (u8, u32) {
    match order {
        Some(value) => (0, value),
        None => (1, 0),
    }
}

/// 仮。既定は有効、7 日アイドルで settle する。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoSettlePolicy {
    pub enabled: bool,
    pub idle_days: u32,
}

impl Default for AutoSettlePolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            idle_days: 7,
        }
    }
}

/// 呼び出し側が `settle` する。pin は対象から外さない。
pub fn due_for_settle(
    sessions: &[Session],
    store: &MetaStore,
    policy: AutoSettlePolicy,
    now: Timestamp,
) -> Vec<ThreadKey> {
    due_for_settle_with(sessions, store, policy, now, |session| auto_move_blocked(session, sessions))
}

pub fn due_for_settle_with(
    sessions: &[Session], store: &MetaStore, policy: AutoSettlePolicy, now: Timestamp,
    blocked: impl Fn(&Session) -> bool,
) -> Vec<ThreadKey> {
    if !policy.enabled {
        return Vec::new();
    }
    sessions
        .iter()
        .filter(|session| due(session, store, policy, now) && !blocked(session))
        .map(ThreadKey::of)
        .collect()
}

fn due(session: &Session, store: &MetaStore, policy: AutoSettlePolicy, now: Timestamp) -> bool {
    let meta = store.threads.get(&ThreadKey::of(session));
    if !matches!(resolved(session, meta, now), Placement::Active) {
        return false;
    }
    if matches!(meta.map(|item| item.auto_settle), Some(AutoSettle::Never)) {
        return false;
    }
    meta.is_some_and(merged_pr_pending) || idle_done(session, meta, policy, now)
}

fn auto_move_blocked(session: &Session, sessions: &[Session]) -> bool {
    !session.pending_approvals.is_empty()
        || matches!(
            session.turns.last().map(|turn| &turn.status),
            Some(TurnStatus::Running | TurnStatus::WaitingApproval)
        )
        || child_running(session, sessions)
}

fn new_or_merged_pr(saved: &[crate::prlink::PrLink], link: &crate::prlink::PrLink) -> bool {
    use crate::prlink::{LinkKind, PrState};
    link.kind == LinkKind::Pr && match saved.iter().find(|old| old.kind == LinkKind::Pr && old.url == link.url) {
        None => true,
        Some(old) => link.state == PrState::Merged && matches!(old.state, PrState::Open | PrState::Closed),
    }
}

fn merged_pr_pending(meta: &ThreadMeta) -> bool {
    !meta.merged_pr_handled && pr_merged(meta)
}

fn pr_merged(meta: &ThreadMeta) -> bool {
    use crate::prlink::{LinkKind, PrState};
    let mut prs = meta.links.iter().filter(|link| link.kind == LinkKind::Pr).peekable();
    prs.peek().is_some() && prs.all(|link| link.state == PrState::Merged)
}

/// A closed PR takes precedence over idle completion when configured.
pub fn due_for_closed_pr(
    sessions: &[Session], store: &MetaStore, action: crate::ui_prefs::ClosedPrAction, now: Timestamp,
) -> Vec<ThreadKey> {
    due_for_closed_pr_with(sessions, store, action, now, |session| auto_move_blocked(session, sessions))
}

pub fn due_for_closed_pr_with(
    sessions: &[Session], store: &MetaStore, action: crate::ui_prefs::ClosedPrAction, now: Timestamp,
    blocked: impl Fn(&Session) -> bool,
) -> Vec<ThreadKey> {
    use crate::ui_prefs::ClosedPrAction;
    if action == ClosedPrAction::Keep {
        return Vec::new();
    }
    sessions.iter().filter_map(|session| {
        let key = ThreadKey::of(session);
        let meta = store.threads.get(&key)?;
        match resolved(session, Some(meta), now) {
            Placement::Archived { .. } | Placement::Deleted { .. } => return None,
            Placement::Settled { .. } if action == ClosedPrAction::Settle => return None,
            _ => {}
        }
        if !closed_pr_pending_after(meta, session.updated_at)
            || (action == ClosedPrAction::Archive && meta.pin.is_some()) || blocked(session)
        {
            return None;
        }
        Some(key)
    }).collect()
}

pub fn closed_pr_pending(meta: &ThreadMeta) -> bool {
    closed_pr_pending_after(meta, None)
}

pub fn closed_pr_pending_after(meta: &ThreadMeta, updated_at: Option<Timestamp>) -> bool {
    let reopened = matches!(meta.placement, Placement::Settled { at } if updated_at > Some(at));
    meta.auto_settle != AutoSettle::Never && pr_closed(meta)
        && (meta.closed_pr_handled == Some(false) || (meta.closed_pr_handled == Some(true) && reopened))
        && !matches!(meta.placement, Placement::Archived { .. } | Placement::Deleted { .. })
}

pub fn pr_closed(meta: &ThreadMeta) -> bool {
    use crate::prlink::{LinkKind, PrState};
    let mut closed = false;
    for pr in meta.links.iter().filter(|link| link.kind == LinkKind::Pr) {
        match pr.state {
            PrState::Closed => closed = true,
            PrState::Merged => {}
            _ => return false,
        }
    }
    closed
}

fn idle_done(session: &Session, meta: Option<&ThreadMeta>, policy: AutoSettlePolicy, now: Timestamp) -> bool {
    let Some(at) = session.updated_at.or(session.started_at).max(meta.and_then(|meta| meta.kept_at)) else {
        return false;
    };
    if now < at {
        return false;
    }
    let limit = u64::from(policy.idle_days).saturating_mul(DAY_MS);
    now - at >= limit
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AutoArchivePolicy {
    pub enabled: bool,
    pub idle_hours: u32,
}

/// 最後の動きから `idle_hours` 経ったスレッド。ピン留め・スヌーズ・実行中・承認待ちは外す。
pub fn due_for_archive(
    sessions: &[Session],
    store: &MetaStore,
    policy: AutoArchivePolicy,
    now: Timestamp,
) -> Vec<ThreadKey> {
    due_for_archive_with(sessions, store, policy, now, |session| auto_move_blocked(session, sessions))
}

pub fn due_for_archive_with(
    sessions: &[Session], store: &MetaStore, policy: AutoArchivePolicy, now: Timestamp,
    blocked: impl Fn(&Session) -> bool,
) -> Vec<ThreadKey> {
    if !policy.enabled || policy.idle_hours == 0 {
        return Vec::new();
    }
    let limit = u64::from(policy.idle_hours).saturating_mul(3_600_000);
    sessions
        .iter()
        .filter(|session| {
            let meta = store.threads.get(&ThreadKey::of(session));
            let Some(last) = session
                .updated_at
                .or(session.started_at)
                .max(meta.and_then(|item| item.kept_at))
            else {
                return false;
            };
            if now < last || now - last < limit {
                return false;
            }
            if !matches!(resolved(session, meta, now), Placement::Active | Placement::Settled { .. }) {
                return false;
            }
            meta.is_none_or(|meta| meta.pin.is_none()) && !blocked(session)
        })
        .map(ThreadKey::of)
        .collect()
}

// The lease inode stays in place while threads.json is atomically replaced.
fn write_lease(base: &Path) -> Result<(File, std::sync::MutexGuard<'static, ()>), &'static str> {
    let guard = META_WRITE.lock().unwrap_or_else(|error| error.into_inner());
    let dir = base.join(".hisyocode");
    if !dir.is_dir() {
        ensure_dir(&dir)?;
    }
    let path = threads_path(base).with_extension("lease");
    let lease = fs::OpenOptions::new().read(true).write(true).create(true).truncate(false)
        .open(&path).and_then(|file| {
            file.lock()?;
            Ok(file)
        }).map_err(|error| {
            crate::dlog::kv("threads.lease", &[("path", &path.to_string_lossy()), ("error", &error.to_string())]);
            IO
        })?;
    Ok((lease, guard))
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

#[cfg(unix)]
fn publish(tmp: &Path, dest: &Path) -> Result<(), &'static str> {
    fs::rename(tmp, dest).map_err(|_| IO)
}

#[cfg(not(unix))]
fn publish(tmp: &Path, dest: &Path) -> Result<(), &'static str> {
    fs::rename(tmp, dest).map_err(|_| IO)
}

fn save_atomic(dir: &Path, dest: &Path, bytes: &[u8]) -> Result<(), &'static str> {
    let tmp = dir.join(tmp_name());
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

fn tmp_name() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    format!(".threads.json.{}.{n}.tmp", std::process::id())
}

#[cfg(test)]
mod tests {
    use crate::session::TurnItem;
    use super::*;
    use crate::session::{
        ApprovalKind, ApprovalRequest, ErrorClass, ModelSelection, SessionId, TokenUsage, Turn,
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    const DAY: u64 = 86_400_000;

    struct Tmp(PathBuf);

    impl Tmp {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
            let path = std::env::temp_dir().join(format!("hisyocode-threads-{n}-{nanos}-{}", std::process::id()));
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

    fn bare(agent: AgentKind, id: &str) -> Session {
        Session {
            id: SessionId(id.into()),
            agent,
            title: None,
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
            updated_at: None,
        }
    }

    fn with_status(mut session: Session, status: TurnStatus) -> Session {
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

    fn key_of(agent: AgentKind, id: &str) -> ThreadKey {
        ThreadKey::of(&bare(agent, id))
    }

    fn title_of(store: &MetaStore, key: &ThreadKey) -> Option<String> {
        store.threads.get(key).and_then(|meta| meta.title.clone())
    }

    #[test]
    fn thread_key_uses_lowercase_agent_label() {
        let cases = [
            (AgentKind::Codex, "Ab", "codex/Ab"),
            (AgentKind::Claude, "c", "claude/c"),
            (AgentKind::Cursor, "c", "cursor/c"),
            (AgentKind::Grok, "c", "grok/c"),
            (AgentKind::OpenCode, "c", "opencode/c"),
            (AgentKind::Devin, "c", "devin/c"),
            (AgentKind::Other("My Agent".into()), "c", "other:my agent/c"),
        ];
        for (agent, id, expect) in cases {
            assert_eq!(ThreadKey::of(&bare(agent, id)).0, expect);
        }
    }

    #[test]
    fn each_mutation_restores_the_previous_record() {
        let mut store = MetaStore::default();
        let key = key_of(AgentKind::Codex, "s");

        let undo = store.set_title(key.clone(), "  題  ", 10);
        assert_eq!(undo.previous, None);
        assert_eq!(title_of(&store, &key).as_deref(), Some("題"));
        assert_eq!(store.threads[&key].changed_at, 10);
        store.restore(&undo);
        assert!(store.threads.get(&key).is_none());

        store.set_title(key.clone(), "題", 10);
        let undo = store.pin(key.clone(), 11);
        assert_eq!(store.threads[&key].pin, Some(0));
        store.restore(&undo);
        assert_eq!(store.threads[&key].pin, None);
        assert_eq!(store.threads[&key].changed_at, 10);

        store.pin(key.clone(), 11);
        let undo = store.unpin(key.clone(), 12);
        assert!(store.threads[&key].pin.is_none());
        store.restore(&undo);
        assert_eq!(store.threads[&key].pin, Some(0));

        let undo = store.settle(key.clone(), 13);
        assert_eq!(store.threads[&key].placement, Placement::Settled { at: 13 });
        assert!(store.threads[&key].pin.is_none());
        store.restore(&undo);
        assert_eq!(store.threads[&key].pin, Some(0));
        assert_eq!(store.threads[&key].placement, Placement::Active);

        store.settle(key.clone(), 13);
        store.set_auto_settle(key.clone(), AutoSettle::Never, 14);
        let undo = store.unsettle(key.clone(), 15);
        assert_eq!(store.threads[&key].placement, Placement::Active);
        assert_eq!(store.threads[&key].auto_settle, AutoSettle::Never);
        store.restore(&undo);
        assert_eq!(store.threads[&key].placement, Placement::Settled { at: 13 });

        let undo = store.snooze(key.clone(), 40, 16);
        assert_eq!(store.threads[&key].placement, Placement::Snoozed { until: 40 });
        store.restore(&undo);
        assert_eq!(store.threads[&key].placement, Placement::Settled { at: 13 });

        store.snooze(key.clone(), 40, 16);
        let undo = store.wake(key.clone(), 17);
        assert_eq!(store.threads[&key].placement, Placement::Active);
        store.restore(&undo);
        assert_eq!(store.threads[&key].placement, Placement::Snoozed { until: 40 });

        store.pin(key.clone(), 18);
        let undo = store.archive(key.clone(), 19);
        assert_eq!(store.threads[&key].placement, Placement::Archived { at: 19 });
        assert_eq!(store.threads[&key].pin, Some(0));
        store.restore(&undo);
        assert_eq!(store.threads[&key].placement, Placement::Snoozed { until: 40 });
        assert_eq!(store.threads[&key].pin, Some(0));

        store.archive(key.clone(), 18);
        let undo = store.unarchive(key.clone(), 19);
        assert_eq!(store.threads[&key].placement, Placement::Active);
        assert_eq!(store.threads[&key].kept_at, Some(19));
        store.restore(&undo);
        assert_eq!(store.threads[&key].placement, Placement::Archived { at: 18 });

        let undo = store.set_auto_settle(key.clone(), AutoSettle::Follow, 20);
        assert_eq!(store.threads[&key].auto_settle, AutoSettle::Follow);
        store.restore(&undo);
        assert_eq!(store.threads[&key].auto_settle, AutoSettle::Never);

        let before = store.threads[&key].clone();
        let undo = store.remove(key.clone(), 21);
        assert!(store.threads.get(&key).is_none());
        assert_eq!(undo.previous.as_ref(), Some(&before));
        store.restore(&undo);
        assert_eq!(store.threads[&key], before);

        let missing = key_of(AgentKind::Grok, "none");
        let undo = store.remove(missing.clone(), 22);
        assert_eq!(undo.previous, None);
        store.restore(&undo);
        assert!(store.threads.get(&missing).is_none());
    }

    #[test]
    fn pin_appends_and_settle_clears_it() {
        let mut store = MetaStore::default();
        let a = key_of(AgentKind::Codex, "a");
        let b = key_of(AgentKind::Claude, "b");
        let c = key_of(AgentKind::Cursor, "c");

        store.pin(a.clone(), 1);
        assert_eq!(store.threads[&a].pin, Some(0));
        store.pin(a.clone(), 2);
        assert_eq!(store.threads[&a].pin, Some(0));
        assert_eq!(store.threads[&a].changed_at, 1);

        store.pin(b.clone(), 3);
        assert_eq!(store.threads[&b].pin, Some(1));
        store.pin(a.clone(), 4);
        assert_eq!(store.threads[&a].pin, Some(2));
        assert_eq!(store.threads[&b].pin, Some(1));

        store.settle(a.clone(), 5);
        assert!(store.threads[&a].pin.is_none());
        assert_eq!(store.threads[&a].placement, Placement::Settled { at: 5 });
        store.pin(c.clone(), 6);
        assert_eq!(store.threads[&c].pin, Some(2));
        assert_eq!(store.threads[&b].pin, Some(1));
    }

    #[test]
    fn due_for_archive_skips_kept_threads() {
        let now = 10 * DAY_MS;
        let old = now - 2 * DAY_MS;
        let mut sessions = Vec::new();
        for (id, updated_at) in [
            ("normal", old),
            ("settled", old),
            ("recent", now - 3_600_000),
            ("pinned", old),
            ("snoozed", old),
            ("running", old),
            ("kept", old),
        ] {
            let mut session = bare(AgentKind::Codex, id);
            session.updated_at = Some(updated_at);
            sessions.push(session);
        }

        let mut store = MetaStore::default();
        store.settle(key_of(AgentKind::Codex, "settled"), old + 1);
        store.pin(key_of(AgentKind::Codex, "pinned"), now);
        store.snooze(key_of(AgentKind::Codex, "snoozed"), now + 1, now);
        store.threads.entry(key_of(AgentKind::Codex, "kept")).or_default().kept_at =
            Some(now - 3_600_000);
        sessions[5] = with_status(sessions[5].clone(), TurnStatus::Running);

        let policy = AutoArchivePolicy { enabled: true, idle_hours: 24 };
        let due = due_for_archive(&sessions, &store, policy, now);
        assert_eq!(
            due,
            vec![
                key_of(AgentKind::Codex, "normal"),
                key_of(AgentKind::Codex, "settled"),
            ]
        );
        assert!(due_for_archive(
            &sessions,
            &store,
            AutoArchivePolicy { enabled: false, idle_hours: 24 },
            now,
        )
        .is_empty());
    }

    #[test]
    fn snooze_refuses_the_past_and_expiry_is_active() {
        let mut store = MetaStore::default();
        let key = key_of(AgentKind::Codex, "s");
        let undo = store.snooze(key.clone(), 5, 5);
        assert!(store.threads.get(&key).is_none());
        store.restore(&undo);
        assert!(store.threads.get(&key).is_none());

        store.set_title(key.clone(), "t", 1);
        let before = store.threads[&key].clone();
        let undo = store.snooze(key.clone(), 4, 5);
        assert_eq!(store.threads[&key], before);
        store.restore(&undo);
        assert_eq!(store.threads[&key], before);

        store.snooze(key.clone(), 6, 5);
        assert_eq!(store.threads[&key].placement, Placement::Snoozed { until: 6 });
        let meta = store.threads[&key].clone();
        assert_eq!(effective_placement(&meta, 5), Placement::Snoozed { until: 6 });
        assert_eq!(effective_placement(&meta, 6), Placement::Active);
        assert_eq!(effective_placement(&meta, 7), Placement::Active);
        assert_eq!(
            effective_placement(&ThreadMeta::default(), 1),
            Placement::Active
        );
        let settled = ThreadMeta {
            placement: Placement::Settled { at: 3 },
            ..ThreadMeta::default()
        };
        assert_eq!(effective_placement(&settled, 9), Placement::Settled { at: 3 });
    }

    #[test]
    fn title_trims_and_caps_at_200_chars() {
        let mut store = MetaStore::default();
        let key = key_of(AgentKind::Grok, "t");
        store.set_title(key.clone(), " \n\t ", 1);
        assert!(store.threads.get(&key).is_none());

        store.set_title(key.clone(), "  a b  ", 2);
        assert_eq!(title_of(&store, &key).as_deref(), Some("a b"));

        let exact = "a".repeat(200);
        store.set_title(key.clone(), &exact, 3);
        assert_eq!(title_of(&store, &key).as_deref(), Some(exact.as_str()));

        let wide = "あ".repeat(201);
        store.set_title(key.clone(), &format!("\n{wide}\t"), 4);
        let title = title_of(&store, &key).unwrap();
        assert_eq!(title.chars().count(), 200);
        assert_eq!(title, "あ".repeat(200));

        let undo = store.set_title(key.clone(), "   ", 5);
        assert!(store.threads.get(&key).is_none());
        store.restore(&undo);
        assert_eq!(title_of(&store, &key).unwrap().chars().count(), 200);
    }

    #[test]
    fn sections_sort_and_apply_wake_rules() {
        let now = 1_000u64;
        let p1 = with_status(bare(AgentKind::Codex, "p1"), TurnStatus::Running);
        let p0 = with_status(bare(AgentKind::Codex, "p0"), TurnStatus::Completed);
        let mut sx = with_status(bare(AgentKind::Codex, "sx"), TurnStatus::Running);
        sx.updated_at = Some(1);
        let run = with_status(bare(AgentKind::Claude, "run"), TurnStatus::Running);
        let wait = with_status(bare(AgentKind::Claude, "wait"), TurnStatus::WaitingApproval);
        let mut parent = with_status(bare(AgentKind::Claude, "parent"), TurnStatus::Completed);
        parent.turns[0].items.push(TurnItem::Subagent {
            child: SessionId("child".into()),
        });
        let child = with_status(bare(AgentKind::Cursor, "child"), TurnStatus::Running);
        let mut back = with_status(bare(AgentKind::Claude, "back"), TurnStatus::Running);
        back.updated_at = Some(11);
        let mut done_parent = with_status(bare(AgentKind::Claude, "done-parent"), TurnStatus::Completed);
        done_parent.updated_at = Some(400);
        done_parent.turns[0].items.push(TurnItem::Subagent {
            child: SessionId("done-child".into()),
        });
        let mut done_child = with_status(bare(AgentKind::Cursor, "done-child"), TurnStatus::Completed);
        done_child.updated_at = Some(40);

        let mut a0 = bare(AgentKind::Grok, "a0");
        a0.updated_at = Some(1);
        let mut a1 = bare(AgentKind::Grok, "a1");
        a1.updated_at = Some(9);
        let mut an = bare(AgentKind::Grok, "an");
        an.updated_at = Some(800);
        let mut sn = with_status(bare(AgentKind::Codex, "sn"), TurnStatus::Completed);
        sn.updated_at = Some(700);
        let mut sf = with_status(
            bare(AgentKind::Devin, "sf"),
            TurnStatus::Failed(ErrorClass::Provider),
        );
        sf.updated_at = Some(600);
        let mut sq = with_status(bare(AgentKind::Devin, "sq"), TurnStatus::Completed);
        sq.updated_at = Some(500);
        sq.pending_approvals.push(ApprovalRequest {
            kind: ApprovalKind::UserInput,
            detail: "q".into(),
            requested_at: None,
            call_id: String::new(),
        });
        let mut ao = bare(AgentKind::Grok, "ao");
        ao.updated_at = Some(100);
        let mut plain = bare(AgentKind::OpenCode, "plain");
        plain.updated_at = Some(50);

        let mut soon = with_status(bare(AgentKind::OpenCode, "soon"), TurnStatus::Running);
        soon.updated_at = Some(900);
        let mut hold = with_status(bare(AgentKind::OpenCode, "hold"), TurnStatus::WaitingApproval);
        hold.updated_at = Some(900);
        let mut late = bare(AgentKind::OpenCode, "late");
        late.updated_at = Some(900);
        let mut sr = bare(AgentKind::Codex, "sr");
        sr.updated_at = Some(20);
        let mut so = bare(AgentKind::Codex, "so");
        so.updated_at = Some(40);
        let mut archived = with_status(bare(AgentKind::Codex, "ar"), TurnStatus::Running);
        archived.updated_at = Some(9_999);

        let sessions = [
            p1, p0, sx, run, wait, parent, child, back, done_parent, done_child, a0, a1, an, sn, sf, sq, ao,
            plain, soon, hold, late, sr, so, archived,
        ];
        let mut store = MetaStore::default();
        let put = |store: &mut MetaStore, id: &str, agent: AgentKind, meta: ThreadMeta| {
            store.threads.insert(ThreadKey::of(&bare(agent, id)), meta);
        };
        put(&mut store, "p1", AgentKind::Codex, ThreadMeta { pin: Some(0), ..ThreadMeta::default() });
        put(&mut store, "p0", AgentKind::Codex, ThreadMeta { pin: Some(1), ..ThreadMeta::default() });
        put(
            &mut store,
            "sx",
            AgentKind::Codex,
            ThreadMeta {
                pin: Some(5),
                placement: Placement::Snoozed { until: now },
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "back",
            AgentKind::Claude,
            ThreadMeta {
                placement: Placement::Settled { at: 10 },
                ..ThreadMeta::default()
            },
        );
        put(&mut store, "a0", AgentKind::Grok, ThreadMeta { order: Some(0), ..ThreadMeta::default() });
        put(&mut store, "a1", AgentKind::Grok, ThreadMeta { order: Some(1), ..ThreadMeta::default() });
        put(
            &mut store,
            "sn",
            AgentKind::Codex,
            ThreadMeta {
                placement: Placement::Settled { at: 10 },
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "sf",
            AgentKind::Devin,
            ThreadMeta {
                pin: Some(4),
                placement: Placement::Snoozed { until: 5_000 },
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "sq",
            AgentKind::Devin,
            ThreadMeta {
                placement: Placement::Snoozed { until: 5_000 },
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "ao",
            AgentKind::Grok,
            ThreadMeta {
                auto_settle: AutoSettle::Never,
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "soon",
            AgentKind::OpenCode,
            ThreadMeta {
                pin: Some(9),
                placement: Placement::Snoozed { until: 1_100 },
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "hold",
            AgentKind::OpenCode,
            ThreadMeta {
                placement: Placement::Snoozed { until: 1_500 },
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "late",
            AgentKind::OpenCode,
            ThreadMeta {
                placement: Placement::Snoozed { until: 2_000 },
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "sr",
            AgentKind::Codex,
            ThreadMeta {
                placement: Placement::Settled { at: 80 },
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "so",
            AgentKind::Codex,
            ThreadMeta {
                pin: Some(0),
                placement: Placement::Settled { at: 50 },
                ..ThreadMeta::default()
            },
        );
        put(
            &mut store,
            "ar",
            AgentKind::Codex,
            ThreadMeta {
                placement: Placement::Archived { at: 1 },
                ..ThreadMeta::default()
            },
        );
        store.threads.insert(
            key_of(AgentKind::Grok, "ghost"),
            ThreadMeta {
                title: Some("ghost".into()),
                ..ThreadMeta::default()
            },
        );

        let got = sections(&sessions, &store, now);
        assert_eq!(
            got.pinned,
            vec![
                key_of(AgentKind::Codex, "p1"),
                key_of(AgentKind::Codex, "p0"),
                key_of(AgentKind::Devin, "sf"),
                key_of(AgentKind::Codex, "sx"),
            ]
        );
        assert_eq!(
            got.working,
            vec![
                key_of(AgentKind::Claude, "run"),
                key_of(AgentKind::Claude, "parent"),
                key_of(AgentKind::Cursor, "child"),
                key_of(AgentKind::Claude, "back"),
            ]
        );
        assert_eq!(
            got.active,
            vec![
                key_of(AgentKind::Grok, "a0"),
                key_of(AgentKind::Grok, "a1"),
                key_of(AgentKind::OpenCode, "hold"),
                key_of(AgentKind::Grok, "an"),
                key_of(AgentKind::Codex, "sn"),
                key_of(AgentKind::Devin, "sq"),
                key_of(AgentKind::Claude, "done-parent"),
                key_of(AgentKind::Grok, "ao"),
                key_of(AgentKind::OpenCode, "plain"),
                key_of(AgentKind::Cursor, "done-child"),
                key_of(AgentKind::Claude, "wait"),
            ]
        );
        assert_eq!(
            got.snoozed,
            vec![
                key_of(AgentKind::OpenCode, "soon"),
                key_of(AgentKind::OpenCode, "late"),
            ]
        );
        assert_eq!(
            got.settled,
            vec![key_of(AgentKind::Codex, "sr"), key_of(AgentKind::Codex, "so")]
        );
    }

    #[test]
    fn due_for_settle_uses_idle_window_and_keeps_pinned() {
        let now = 30 * DAY;
        let old = now - 7 * DAY;
        let fresh = old + 1;

        let mut exact = bare(AgentKind::Codex, "exact");
        exact.updated_at = Some(old);
        let mut fresh_session = bare(AgentKind::Codex, "fresh");
        fresh_session.updated_at = Some(fresh);
        let mut never = bare(AgentKind::Codex, "never");
        never.updated_at = Some(old);
        let mut pending = with_status(bare(AgentKind::Codex, "pending"), TurnStatus::Completed);
        pending.updated_at = Some(old);
        pending.pending_approvals.push(ApprovalRequest {
            kind: ApprovalKind::Command,
            detail: "rm".into(),
            requested_at: None,
            call_id: String::new(),
        });
        let mut running = with_status(bare(AgentKind::Claude, "running"), TurnStatus::Running);
        running.updated_at = Some(old);
        let mut waiting = with_status(bare(AgentKind::Claude, "waiting"), TurnStatus::WaitingApproval);
        waiting.updated_at = Some(old);
        let mut parent = with_status(bare(AgentKind::Claude, "parent"), TurnStatus::Completed);
        parent.updated_at = Some(old);
        parent.turns[0].items.push(TurnItem::Subagent {
            child: SessionId("child".into()),
        });
        let mut child = with_status(bare(AgentKind::Cursor, "child"), TurnStatus::Running);
        child.updated_at = Some(old);
        let mut parent_done = with_status(bare(AgentKind::Claude, "parent-done"), TurnStatus::Completed);
        parent_done.updated_at = Some(old);
        parent_done.turns[0].items.push(TurnItem::Subagent {
            child: SessionId("child-done".into()),
        });
        let mut child_done = with_status(bare(AgentKind::Cursor, "child-done"), TurnStatus::Completed);
        child_done.updated_at = Some(now);
        let mut pinned = bare(AgentKind::Grok, "pinned");
        pinned.updated_at = Some(old);
        let nostamp = bare(AgentKind::Grok, "nostamp");
        let mut started = bare(AgentKind::Grok, "started");
        started.started_at = Some(old);
        let mut recent = bare(AgentKind::Grok, "recent");
        recent.updated_at = Some(now);
        recent.started_at = Some(old);
        let mut settled_same = bare(AgentKind::OpenCode, "settled-same");
        settled_same.updated_at = Some(old);
        let mut settled_new = bare(AgentKind::OpenCode, "settled-new");
        settled_new.updated_at = Some(old);
        let mut future = bare(AgentKind::Devin, "future");
        future.updated_at = Some(old);
        let mut expired = bare(AgentKind::Devin, "expired");
        expired.updated_at = Some(old);
        let mut archived = bare(AgentKind::Codex, "archived");
        archived.updated_at = Some(old);
        let mut failed = with_status(
            bare(AgentKind::Devin, "failed"),
            TurnStatus::Failed(ErrorClass::Unknown),
        );
        failed.updated_at = Some(old);

        let sessions = [
            exact, fresh_session, never, pending, running, waiting, parent, child, parent_done, child_done, pinned,
            nostamp, started, recent, settled_same, settled_new, future, expired, archived, failed,
        ];
        let mut store = MetaStore::default();
        store.threads.insert(
            key_of(AgentKind::Codex, "never"),
            ThreadMeta {
                auto_settle: AutoSettle::Never,
                ..ThreadMeta::default()
            },
        );
        store.threads.insert(
            key_of(AgentKind::Grok, "pinned"),
            ThreadMeta {
                pin: Some(4),
                ..ThreadMeta::default()
            },
        );
        store.threads.insert(
            key_of(AgentKind::OpenCode, "settled-same"),
            ThreadMeta {
                placement: Placement::Settled { at: old },
                ..ThreadMeta::default()
            },
        );
        store.threads.insert(
            key_of(AgentKind::OpenCode, "settled-new"),
            ThreadMeta {
                placement: Placement::Settled { at: 1 },
                ..ThreadMeta::default()
            },
        );
        store.threads.insert(
            key_of(AgentKind::Devin, "future"),
            ThreadMeta {
                placement: Placement::Snoozed { until: now + 1 },
                ..ThreadMeta::default()
            },
        );
        store.threads.insert(
            key_of(AgentKind::Devin, "expired"),
            ThreadMeta {
                placement: Placement::Snoozed { until: now },
                ..ThreadMeta::default()
            },
        );
        store.threads.insert(
            key_of(AgentKind::Codex, "archived"),
            ThreadMeta {
                placement: Placement::Archived { at: 1 },
                ..ThreadMeta::default()
            },
        );
        store.threads.insert(
            key_of(AgentKind::Devin, "failed"),
            ThreadMeta {
                placement: Placement::Snoozed { until: now + DAY },
                ..ThreadMeta::default()
            },
        );

        let policy = AutoSettlePolicy::default();
        assert_eq!(policy.enabled, true);
        assert_eq!(policy.idle_days, 7);
        assert_eq!(
            due_for_settle(&sessions, &store, policy, now),
            vec![
                key_of(AgentKind::Codex, "exact"),
                key_of(AgentKind::Claude, "parent-done"),
                key_of(AgentKind::Grok, "pinned"),
                key_of(AgentKind::Grok, "started"),
                key_of(AgentKind::OpenCode, "settled-new"),
                key_of(AgentKind::Devin, "expired"),
                key_of(AgentKind::Devin, "failed"),
            ]
        );
        assert!(due_for_settle(
            &sessions,
            &store,
            AutoSettlePolicy {
                enabled: true,
                idle_days: 8
            },
            now
        )
        .is_empty());
        assert!(due_for_settle(
            &sessions,
            &store,
            AutoSettlePolicy {
                enabled: false,
                idle_days: 7
            },
            now
        )
        .is_empty());
    }


    fn auto_candidate(key: &ThreadKey, updated_at: Option<Timestamp>) -> AutoPlacementCandidate {
        AutoPlacementCandidate { key: key.clone(), updated_at, kept_at: None, wakes_early: false, requires_merged_pr: false }
    }

    #[test]
    fn closed_pr_manual_restore_and_processed_state_survive_disk_until_next_close() {
        use crate::prlink::{LinkKind, PrLink, PrState};
        let home = tempfile::tempdir().unwrap();
        let key = ThreadKey("codex/h-closed".into());
        let mut store = MetaStore::default();
        let mut link = PrLink {
            kind: LinkKind::Pr, state: PrState::Closed, number: 1,
            url: "https://example.org/pull/1".into(), title: None,
        };
        store.link(key.clone(), link.clone(), 1);
        assert_eq!(store.apply_auto_placement(&[auto_candidate(&key, None)], false, true, 2), [key.clone()]);
        assert!(!closed_pr_pending(&store.threads[&key]));
        store.unsettle(key.clone(), 3);
        store.save(home.path()).unwrap();
        let mut store = MetaStore::load(home.path()).unwrap();
        assert!(!closed_pr_pending(&store.threads[&key]));
        assert!(store.apply_auto_placement(&[auto_candidate(&key, None)], true, true, 4).is_empty());

        link.state = PrState::Open;
        store.link(key.clone(), link.clone(), 5);
        link.state = PrState::Closed;
        store.link(key.clone(), link, 6);
        let candidate = AutoPlacementCandidate::new(key.clone(), &bare(AgentKind::Codex, "h-closed"), &store);
        assert_eq!(store.apply_auto_placement(&[candidate], true, true, 7), [key.clone()]);
        store.unarchive(key.clone(), 8);
        assert!(!closed_pr_pending(&store.threads[&key]));

        let mut mixed = PrLink {
            kind: LinkKind::Pr, state: PrState::Open, number: 2,
            url: "https://example.org/pull/2".into(), title: None,
        };
        store.link(key.clone(), mixed.clone(), 9);
        let mut fresh = mixed.clone();
        fresh.number = 3;
        fresh.url = "https://example.org/pull/3".into();
        fresh.state = PrState::Closed;
        store.link(key.clone(), fresh, 10);
        store.archive(key.clone(), 11);
        store.unarchive(key.clone(), 12);
        mixed.state = PrState::Merged;
        store.link(key.clone(), mixed, 13);
        assert!(!closed_pr_pending(&store.threads[&key]));
    }

    #[test]
    fn reopened_threads_can_settle_again_after_idle_merge_or_close() {
        use crate::prlink::{LinkKind, PrLink, PrState};
        use crate::ui_prefs::ClosedPrAction;

        let policy = AutoSettlePolicy { enabled: true, idle_days: 7 };
        for state in [None, Some(PrState::Merged), Some(PrState::Closed)] {
            let home = tempfile::tempdir().unwrap();
            let mut store = MetaStore::default();
            let mut session = bare(AgentKind::Codex, "reopened");
            let key = ThreadKey::of(&session);
            let closed = state == Some(PrState::Closed);
            let settled_at = 2 * DAY;
            session.updated_at = Some(settled_at);
            if let Some(state) = state {
                store.link(key.clone(), PrLink {
                    kind: LinkKind::Pr, state, number: 1,
                    url: "https://example.org/pull/1".into(), title: None,
                }, settled_at - 1);
            }
            assert_eq!(store.apply_auto_placement(&[auto_candidate(&key, None)], false, closed, settled_at), [key.clone()]);
            store.save(home.path()).unwrap();
            assert!(MetaStore::save_auto_placement(
                home.path(), &[auto_candidate(&key, session.updated_at)], false, closed, settled_at + 1,
            ).unwrap().is_empty());

            session.updated_at = Some(settled_at + 1);
            let now = if state.is_none() { settled_at + 7 * DAY + 1 } else { settled_at + 2 };
            assert_eq!(resolved(&session, store.threads.get(&key), now), Placement::Active);
            if state.is_none() {
                assert!(due_for_settle(std::slice::from_ref(&session), &store, policy, now - 1).is_empty());
            }
            let due = if closed {
                due_for_closed_pr(std::slice::from_ref(&session), &store, ClosedPrAction::Settle, now)
            } else {
                due_for_settle(std::slice::from_ref(&session), &store, policy, now)
            };
            assert_eq!(due, [key.clone()]);
            assert_eq!(MetaStore::save_auto_placement(
                home.path(), &[auto_candidate(&key, session.updated_at)], false, closed, now,
            ).unwrap(), due);
            let saved = MetaStore::load(home.path()).unwrap();
            assert_eq!(resolved(&session, saved.threads.get(&key), now), Placement::Settled { at: now });
        }
    }

    #[test]
    fn threads_lease_worker() {
        let Some(home) = std::env::var_os("HISYOCODE_TEST_THREADS_LEASE_HOME") else { return };
        let worker = std::env::var("HISYOCODE_TEST_THREADS_LEASE_WORKER").unwrap();
        let home = Path::new(&home);
        let lease = File::options().read(true).write(true).open(threads_path(home).with_extension("lease")).unwrap();
        assert!(matches!(lease.try_lock(), Err(std::fs::TryLockError::WouldBlock)));
        println!("threads lease worker ready");
        for index in 0..12 {
            let key = ThreadKey(format!("codex/{worker}-{index}"));
            MetaStore::update_pin(home, key, ThreadPin::Pin, index).unwrap();
        }
    }

    #[test]
    fn threads_lease_preserves_parallel_process_updates() {
        use std::io::{BufRead, BufReader};
        use std::process::{Command, Stdio};

        let home = tempfile::tempdir().unwrap();
        let lease = write_lease(home.path()).unwrap();
        let executable = std::env::current_exe().unwrap();
        let mut workers: Vec<_> = (0..2).map(|worker| {
            Command::new(&executable)
                .args(["--exact", "threads::tests::threads_lease_worker", "--nocapture"])
                .env("HISYOCODE_TEST_THREADS_LEASE_HOME", home.path())
                .env("HISYOCODE_TEST_THREADS_LEASE_WORKER", worker.to_string())
                .stdout(Stdio::piped())
                .spawn().unwrap()
        }).collect();
        for worker in &mut workers {
            let ready = BufReader::new(worker.stdout.as_mut().unwrap()).lines()
                .any(|line| line.unwrap() == "threads lease worker ready");
            assert!(ready);
        }
        assert!(MetaStore::load(home.path()).unwrap().threads.is_empty());
        drop(lease);
        for worker in &mut workers {
            assert!(worker.wait().unwrap().success());
        }
        let saved = MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads.len(), 24);
        let mut pins: Vec<_> = saved.threads.values().map(|meta| meta.pin.unwrap()).collect();
        pins.sort_unstable();
        assert_eq!(pins, (0..24).collect::<Vec<_>>());
    }

    #[test]
    fn pin_written_by_host_blocks_automatic_archive_in_disk_transaction() {
        let home = tempfile::tempdir().unwrap();
        let key = ThreadKey("codex/h-pinned".into());
        let other = ThreadKey("codex/h-other".into());
        MetaStore::update_pin(home.path(), key.clone(), ThreadPin::Pin, 10).unwrap();
        let archived = MetaStore::save_auto_placement(home.path(), &[auto_candidate(&key, None), auto_candidate(&other, None)], true, false, 11).unwrap();
        assert_eq!(archived, [other.clone()]);
        let saved = MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads[&key].placement, Placement::Active);
        assert_eq!(saved.threads[&key].pin, Some(0));
        assert!(is_archived(saved.threads.get(&other)));
    }

    #[test]
    fn auto_placement_rechecks_latest_exclusions_under_the_lease() {
        let home = tempfile::tempdir().unwrap();
        let session = bare(AgentKind::Codex, "new-exclusion");
        let key = ThreadKey::of(&session);
        let mut store = MetaStore::default();
        let candidate = AutoPlacementCandidate::new(key.clone(), &session, &store);
        store.set_auto_settle(key.clone(), AutoSettle::Never, 11);
        store.save(home.path()).unwrap();
        assert!(MetaStore::save_auto_placement(home.path(), std::slice::from_ref(&candidate), false, false, 10)
            .unwrap().is_empty());
        store.set_auto_settle(key.clone(), AutoSettle::Follow, 12);
        store.snooze(key.clone(), 20, 12);
        store.save(home.path()).unwrap();
        assert!(MetaStore::save_auto_placement(home.path(), std::slice::from_ref(&candidate), false, false, 10)
            .unwrap().is_empty());
        store.wake(key.clone(), 13);
        store.settle(key.clone(), 13);
        store.unsettle(key.clone(), 14);
        store.save(home.path()).unwrap();
        assert!(MetaStore::save_auto_placement(home.path(), &[candidate], false, false, 10)
            .unwrap().is_empty());
        assert_eq!(MetaStore::load(home.path()).unwrap(), store);
    }

    fn placement_pr(number: u64, state: crate::prlink::PrState) -> crate::prlink::PrLink {
        crate::prlink::PrLink {
            kind: crate::prlink::LinkKind::Pr, state, number,
            url: format!("https://example.org/pull/{number}"), title: None,
        }
    }

    #[test]
    fn linking_open_pr_does_not_restart_archive_after_manual_restore() {
        let home = tempfile::tempdir().unwrap();
        let mut session = bare(AgentKind::Codex, "archive-restore");
        session.updated_at = Some(1);
        let key = ThreadKey::of(&session);
        let mut store = MetaStore::default();
        let policy = AutoArchivePolicy { enabled: true, idle_hours: 24 };
        let now = DAY + 1;
        assert_eq!(due_for_archive(std::slice::from_ref(&session), &store, policy, now), [key.clone()]);
        store.archive(key.clone(), now);
        store.unarchive(key.clone(), now + 1);
        store.save(home.path()).unwrap();

        let undo = store.link(key.clone(), placement_pr(1, crate::prlink::PrState::Open), now + 2);
        MetaStore::save_edits(home.path(), &[(undo, store.threads.get(&key).cloned())], false).unwrap();
        let saved = MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads[&key].kept_at, Some(now + 1));
        assert!(due_for_archive(std::slice::from_ref(&session), &saved, policy, now + 2).is_empty());
        assert_eq!(due_for_archive(&[session], &saved, policy, now + DAY + 1), [key]);
    }

    #[test]
    fn open_pr_can_auto_settle_on_merge_after_idle_settle_and_manual_restore() {
        use crate::prlink::PrState;

        let home = tempfile::tempdir().unwrap();
        let mut session = bare(AgentKind::Codex, "idle-restore");
        session.updated_at = Some(1);
        let key = ThreadKey::of(&session);
        let mut store = MetaStore::default();
        let policy = AutoSettlePolicy::default();
        let now = 7 * DAY + 1;
        store.link(key.clone(), placement_pr(1, PrState::Open), 2);
        assert_eq!(due_for_settle(std::slice::from_ref(&session), &store, policy, now), [key.clone()]);
        let candidate = AutoPlacementCandidate::for_settle(key.clone(), &session, &store, policy, now);
        assert_eq!(store.apply_auto_placement(&[candidate], false, false, now), [key.clone()]);
        store.unsettle(key.clone(), now + 1);
        assert!(!store.threads[&key].merged_pr_handled);
        store.save(home.path()).unwrap();
        assert!(due_for_settle(std::slice::from_ref(&session), &store, policy, now + 1).is_empty());

        let undo = store.link(key.clone(), placement_pr(1, PrState::Merged), now + 2);
        MetaStore::save_edits(home.path(), &[(undo, store.threads.get(&key).cloned())], false).unwrap();
        let mut saved = MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads[&key].kept_at, Some(now + 1));
        assert_eq!(due_for_settle(std::slice::from_ref(&session), &saved, policy, now + 2), [key.clone()]);
        let candidate = AutoPlacementCandidate::for_settle(key.clone(), &session, &saved, policy, now + 2);
        assert_eq!(saved.apply_auto_placement(&[candidate], false, false, now + 2), [key]);
    }

    #[test]
    fn auto_settle_rechecks_merged_pr_on_disk_before_clearing_pin() {
        use crate::prlink::PrState;

        let home = tempfile::tempdir().unwrap();
        let mut session = bare(AgentKind::Codex, "merge-race");
        session.updated_at = Some(1);
        let key = ThreadKey::of(&session);
        let mut store = MetaStore::default();
        let policy = AutoSettlePolicy::default();
        store.pin(key.clone(), 1);
        store.link(key.clone(), placement_pr(1, PrState::Merged), 2);
        assert_eq!(due_for_settle(std::slice::from_ref(&session), &store, policy, 2), [key.clone()]);
        let candidate = AutoPlacementCandidate::for_settle(key.clone(), &session, &store, policy, 2);

        store.link(key.clone(), placement_pr(2, PrState::Open), 3);
        store.save(home.path()).unwrap();
        assert!(MetaStore::save_auto_placement(home.path(), &[candidate], false, false, 4).unwrap().is_empty());
        let saved = MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads[&key].placement, Placement::Active);
        assert_eq!(saved.threads[&key].pin, Some(0));
    }

    #[test]
    fn a_new_pr_reenables_auto_settle_after_manual_restore() {
        use crate::prlink::{LinkKind, PrLink, PrState};

        let home = tempfile::tempdir().unwrap();
        let mut session = bare(AgentKind::Codex, "next-pr");
        session.updated_at = Some(1);
        let key = ThreadKey::of(&session);
        let mut store = MetaStore::default();
        let mut previous = PrLink {
            kind: LinkKind::Pr, state: PrState::Merged, number: 1,
            url: "https://example.org/pull/1".into(), title: None,
        };
        let policy = AutoSettlePolicy { enabled: true, idle_days: 7 };
        store.link(key.clone(), previous.clone(), 2);
        store.settle(key.clone(), 3);
        store.unsettle(key.clone(), 4);
        previous.title = Some("タイトル更新".into());
        store.link(key.clone(), previous, 5);
        assert_eq!(store.threads[&key].kept_at, Some(4));
        assert!(due_for_settle(std::slice::from_ref(&session), &store, policy, 5).is_empty());

        store.save(home.path()).unwrap();
        let mut next = PrLink {
            kind: LinkKind::Pr, state: PrState::Open, number: 2,
            url: "https://example.org/pull/2".into(), title: None,
        };
        let undo = store.link(key.clone(), next.clone(), 6);
        assert_eq!(store.threads[&key].kept_at, Some(4));
        assert!(!store.threads[&key].merged_pr_handled);
        assert!(due_for_settle(std::slice::from_ref(&session), &store, policy, 6).is_empty());
        MetaStore::save_edits(home.path(), &[(undo, store.threads.get(&key).cloned())], false).unwrap();
        let mut saved = MetaStore::load(home.path()).unwrap();
        next.state = PrState::Merged;
        saved.link(key.clone(), next, 7);
        assert_eq!(due_for_settle(&[session], &saved, policy, 7), [key]);
    }

    #[test]
    fn sidebar_pin_uses_effective_placement() {
        let mut session = bare(AgentKind::Codex, "pin-placement");
        let key = ThreadKey::of(&session);
        let mut store = MetaStore::default();
        let reads = Default::default();
        for (placement, expected) in [
            (Placement::Active, Some(3)),
            (Placement::Snoozed { until: 11 }, None),
            (Placement::Snoozed { until: 10 }, Some(3)),
            (Placement::Archived { at: 9 }, None),
            (Placement::Settled { at: 9 }, None),
        ] {
            store.threads.insert(key.clone(), ThreadMeta { pin: Some(3), placement, ..Default::default() });
            assert_eq!(ThreadSidebarState::new(key.clone(), &store, &reads, Some(&session), 10).pin, expected);
        }
        session.updated_at = Some(10);
        assert_eq!(ThreadSidebarState::new(key, &store, &reads, Some(&session), 10).pin, Some(3));
    }

    #[test]
    fn closed_pr_policy_respects_all_links_placement_and_opt_out() {
        use crate::prlink::{LinkKind, PrLink, PrState};
        use crate::ui_prefs::ClosedPrAction::{Archive, Keep, Settle};
        let now = 30 * DAY;
        let mut store = MetaStore::default();
        let sessions: Vec<_> = ["closed", "mixed", "open", "merged", "never", "archived", "deleted", "done", "issue"]
            .into_iter().map(|id| {
                let mut session = bare(AgentKind::Codex, id);
                session.updated_at = Some(now);
                session
            }).collect();
        let keys: Vec<_> = sessions.iter().map(ThreadKey::of).collect();
        let mut link = |index: usize, number: u64, kind, state| {
            store.link(keys[index].clone(), PrLink { kind, number, url: format!("https://example.org/{number}"), title: None, state }, now);
        };
        for index in [0, 1, 2, 4, 5, 6, 7] {
            link(index, 1, LinkKind::Pr, PrState::Closed);
        }
        link(1, 2, LinkKind::Pr, PrState::Merged);
        link(2, 2, LinkKind::Pr, PrState::Open);
        link(3, 1, LinkKind::Pr, PrState::Merged);
        link(8, 1, LinkKind::Issue, PrState::Closed);
        store.set_auto_settle(keys[4].clone(), AutoSettle::Never, now);
        store.archive(keys[5].clone(), now);
        store.delete(keys[6].clone(), now);
        store.settle(keys[7].clone(), now);

        assert!(due_for_closed_pr(&sessions, &store, Keep, now).is_empty());
        assert_eq!(due_for_closed_pr(&sessions, &store, Settle, now), [keys[0].clone(), keys[1].clone()]);
        assert_eq!(due_for_closed_pr(&sessions, &store, Archive, now), [keys[0].clone(), keys[1].clone(), keys[7].clone()]);
        assert_eq!(due_for_settle(&sessions, &store, AutoSettlePolicy::default(), now), [keys[3].clone()]);
    }

    #[test]
    fn relative_pin_move_uses_saved_pins_and_keeps_other_fields() {
        let home = tempfile::tempdir().unwrap();
        let a = ThreadKey("codex/a".into());
        let b = ThreadKey("codex/b".into());
        let mut disk = MetaStore::default();
        disk.set_pins(&[a.clone(), b.clone()], 1);
        disk.set_title(b.clone(), "更新されたタイトル", 2);
        disk.snooze(b.clone(), 100, 2);
        disk.save(home.path()).unwrap();
        let before_a = ThreadPin::Relative { target: a.clone(), after: false };
        MetaStore::update_pin(home.path(), b.clone(), before_a.clone(), 3).unwrap();
        let saved = MetaStore::load(home.path()).unwrap();
        assert_eq!(saved.threads[&b].pin, Some(0));
        assert_eq!(saved.threads[&b].title, disk.threads[&b].title);
        assert_eq!(saved.threads[&b].placement, disk.threads[&b].placement);
        MetaStore::update_pin(home.path(), b.clone(), ThreadPin::Unpin, 4).unwrap();
        let unpinned = MetaStore::load(home.path()).unwrap();
        MetaStore::update_pin(home.path(), b, before_a, 5).unwrap();
        assert_eq!(MetaStore::load(home.path()).unwrap().threads, unpinned.threads);
    }

    #[test]
    fn pin_sync_preserves_other_edits_and_removes_unpinned_entries() {
        let home = tempfile::tempdir().unwrap();
        let key = ThreadKey("codex/thread".into());
        let second = ThreadKey("codex/second".into());
        let mut desktop = MetaStore::default();
        let undo = desktop.set_title(key.clone(), "会話", 2);
        MetaStore::update_pin(home.path(), key.clone(), ThreadPin::Pin, 1).unwrap();
        MetaStore::update_pin(home.path(), second.clone(), ThreadPin::Pin, 2).unwrap();
        MetaStore::save_edits(home.path(), &[(undo, desktop.threads.get(&key).cloned())], false).unwrap();
        assert!(desktop.absorb_disk(MetaStore::load(home.path()).unwrap()));
        assert_eq!(desktop.threads[&key].pin, Some(0));
        assert_eq!(desktop.threads[&key].title.as_deref(), Some("会話"));
        MetaStore::update_pin(home.path(), second.clone(), ThreadPin::Unpin, 3).unwrap();
        desktop.save_merged_without_pins(home.path()).unwrap();
        assert!(desktop.absorb_disk(MetaStore::load(home.path()).unwrap()));
        assert!(!desktop.threads.contains_key(&second));
    }

    #[test]
    fn merged_pr_is_due_even_if_still_fresh() {
        let now = 30 * DAY;
        let mut session = bare(AgentKind::Codex, "pr");
        session.updated_at = Some(now);
        let key = key_of(AgentKind::Codex, "pr");
        let mut store = MetaStore::default();
        store.link(
            key.clone(),
            crate::prlink::PrLink {
                kind: crate::prlink::LinkKind::Pr,
                number: 1,
                url: "https://github.com/example-repo/app/pull/1".into(),
                title: Some("fix".into()),
                state: crate::prlink::PrState::Merged,
            },
            now,
        );
        let due = due_for_settle(&[session], &store, AutoSettlePolicy::default(), now);
        assert_eq!(due, vec![key]);
    }

    #[test]
    fn save_round_trip_drops_defaults_and_keeps_corrupt_files() {
        let tmp = Tmp::new();
        let base = tmp.path();
        assert!(!threads_path(base).exists());
        let loaded = MetaStore::load(base).unwrap();
        assert_eq!(loaded, MetaStore::default());
        assert!(!threads_path(base).exists());

        let mut store = MetaStore::default();
        let key = key_of(AgentKind::Codex, "s");
        store.set_title(key.clone(), "  題  ", 4);
        store.pin(key.clone(), 5);
        store.threads.get_mut(&key).unwrap().order = Some(3);
        store.threads.get_mut(&key).unwrap().side_session = true;
        store.snooze(key.clone(), 99, 6);
        store.set_auto_settle(key.clone(), AutoSettle::Never, 7);
        let other = key_of(AgentKind::Claude, "gone");
        store.pin(other.clone(), 8);
        store.unpin(other.clone(), 9);
        assert!(store.threads.get(&other).is_none());

        store.save(base).unwrap();
        let loaded = MetaStore::load(base).unwrap();
        assert_eq!(loaded.version, 1);
        assert_eq!(loaded.threads.len(), 1);
        assert_eq!(loaded.threads[&key].title.as_deref(), Some("題"));
        assert_eq!(loaded.threads[&key].pin, Some(0));
        assert_eq!(loaded.threads[&key].order, Some(3));
        assert_eq!(loaded.threads[&key].placement, Placement::Snoozed { until: 99 });
        assert_eq!(loaded.threads[&key].auto_settle, AutoSettle::Never);
        assert!(loaded.threads[&key].side_session);
        assert_eq!(loaded.threads[&key].changed_at, 7);
        let raw = fs::read_to_string(threads_path(base)).unwrap();
        assert!(!raw.contains("gone"));
        let mut names: Vec<_> = fs::read_dir(base.join(".hisyocode"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["threads.json", "threads.lease"].map(std::ffi::OsString::from));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(threads_path(base)).unwrap().permissions().mode() & 0o777;
            let dir_mode = fs::metadata(base.join(".hisyocode")).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }

        let hand = r#"{"version":1,"threads":{"codex/blank":{},"codex/stamp":{"changed_at":5},"codex/kept":{"title":"kept","changed_at":1}}}"#;
        let hand_base = Tmp::new();
        fs::create_dir_all(hand_base.path().join(".hisyocode")).unwrap();
        fs::write(threads_path(hand_base.path()), hand).unwrap();
        let loaded = MetaStore::load(hand_base.path()).unwrap();
        assert_eq!(loaded.threads.len(), 1);
        assert_eq!(title_of(&loaded, &key_of(AgentKind::Codex, "kept")).as_deref(), Some("kept"));
        assert_eq!(fs::read_to_string(threads_path(hand_base.path())).unwrap(), hand);

        for body in [
            b"{".as_slice(),
            b"",
            b"{\"version\":2,\"threads\":{}}",
            &[0xff, 0xfe][..],
        ] {
            let dir = Tmp::new();
            fs::create_dir_all(dir.path().join(".hisyocode")).unwrap();
            fs::write(threads_path(dir.path()), body).unwrap();
            assert_eq!(MetaStore::load(dir.path()).unwrap_err(), "corrupt threads file");
            assert_eq!(fs::read(threads_path(dir.path())).unwrap(), body);
        }

        let blocked = Tmp::new();
        fs::create_dir_all(threads_path(blocked.path())).unwrap();
        assert_eq!(MetaStore::load(blocked.path()).unwrap_err(), "corrupt threads file");
        assert!(threads_path(blocked.path()).is_dir());

        let file_dir = Tmp::new();
        fs::write(file_dir.path().join(".hisyocode"), b"x").unwrap();
        assert!(store.save(file_dir.path()).is_err());
        assert_eq!(fs::read(file_dir.path().join(".hisyocode")).unwrap(), b"x");
    }

    #[test]
    fn set_pins_reorders_and_restore_all_puts_them_back() {
        let mut store = MetaStore::default();
        let a = ThreadKey("codex/a".into());
        let b = ThreadKey("codex/b".into());
        let c = ThreadKey("codex/c".into());
        store.pin(a.clone(), 1);
        store.pin(b.clone(), 2);
        store.pin(c.clone(), 3);
        let before = [
            store.threads[&a].pin,
            store.threads[&b].pin,
            store.threads[&c].pin,
        ];
        let undos = store.set_pins(&[c.clone(), a.clone(), b.clone()], 4);
        assert_eq!(store.threads[&c].pin, Some(0));
        assert_eq!(store.threads[&a].pin, Some(1));
        assert_eq!(store.threads[&b].pin, Some(2));
        store.restore_all(&undos);
        assert_eq!(
            [
                store.threads[&a].pin,
                store.threads[&b].pin,
                store.threads[&c].pin,
            ],
            before
        );
    }

    #[test]
    fn settle_many_and_set_orders_can_be_undone() {
        let mut store = MetaStore::default();
        let a = ThreadKey("codex/a".into());
        let b = ThreadKey("codex/b".into());
        let undos = store.settle_many(&[a.clone(), b.clone()], 10);
        assert!(matches!(store.threads[&a].placement, Placement::Settled { at: 10 }));
        assert!(matches!(store.threads[&b].placement, Placement::Settled { at: 10 }));
        store.restore_all(&undos);
        assert!(!store.threads.contains_key(&a));
        assert!(!store.threads.contains_key(&b));
        let moved = store.set_orders(&[b.clone(), a.clone()], 11);
        assert_eq!(store.threads[&b].order, Some(0));
        assert_eq!(store.threads[&a].order, Some(1));
        store.restore_all(&moved);
        assert!(!store.threads.contains_key(&a));
        assert!(!store.threads.contains_key(&b));
    }

    #[test]
    fn delete_hides_from_sections_and_undo_restores() {
        let mut session = bare(AgentKind::Codex, "gone");
        session.title = Some("keep-the-log-title".into());
        session.updated_at = Some(10);
        let sessions = [session];
        let key = key_of(AgentKind::Codex, "gone");
        let mut store = MetaStore::default();
        store.pin(key.clone(), 1);
        assert_eq!(sections(&sessions, &store, 2).pinned, vec![key.clone()]);
        let undo = store.delete(key.clone(), 3);
        assert!(matches!(store.threads[&key].placement, Placement::Deleted { at: 3 }));
        assert!(is_deleted(store.threads.get(&key)));
        let got = sections(&sessions, &store, 4);
        assert!(got.pinned.is_empty());
        assert!(got.active.is_empty());
        assert!(got.working.is_empty());
        assert!(got.snoozed.is_empty());
        assert!(got.settled.is_empty());
        store.restore(&undo);
        assert_eq!(sections(&sessions, &store, 5).pinned, vec![key.clone()]);
        assert_eq!(store.threads[&key].pin, Some(0));
    }

    #[test]
    fn labels_are_trimmed_deduplicated_and_undoable() {
        let key = key_of(AgentKind::Codex, "lab");
        let mut store = MetaStore::default();
        let undo = store.change_labels(key.clone(), &[" 調査 ".into(), "調査".into(), "".into()], &[], 1);
        assert_eq!(store.threads[&key].labels, ["調査"]);
        store.change_labels(key.clone(), &[], &["調査".into()], 2);
        assert!(!store.threads.contains_key(&key));
        store.restore(&undo);
        assert!(store.threads.get(&key).is_none_or(|meta| meta.labels.is_empty()));
    }

    #[test]
    fn sort_orders_active_threads_by_last_message_or_creation() {
        use crate::sidebar_layout::ThreadSort;
        let mut old = bare(AgentKind::Codex, "old");
        old.started_at = Some(1);
        old.updated_at = Some(90);
        let mut new = bare(AgentKind::Codex, "new");
        new.started_at = Some(50);
        new.updated_at = Some(60);
        let sessions = [old, new];
        let store = MetaStore::default();
        let old_key = key_of(AgentKind::Codex, "old");
        let new_key = key_of(AgentKind::Codex, "new");
        assert_eq!(sections_sorted(&sessions, &store, 100, ThreadSort::Recent).active, vec![old_key.clone(), new_key.clone()]);
        assert_eq!(sections_sorted(&sessions, &store, 100, ThreadSort::Created).active, vec![new_key, old_key]);
    }

    #[test]
    fn sort_orders_settled_threads_too() {
        use crate::sidebar_layout::ThreadSort;
        let mut a = bare(AgentKind::Codex, "a");
        a.started_at = Some(1);
        a.updated_at = Some(90);
        let mut b = bare(AgentKind::Codex, "b");
        b.started_at = Some(50);
        b.updated_at = Some(60);
        let sessions = [a, b];
        let mut store = MetaStore::default();
        store.settle(key_of(AgentKind::Codex, "a"), 100);
        store.settle(key_of(AgentKind::Codex, "b"), 100);
        let ka = key_of(AgentKind::Codex, "a");
        let kb = key_of(AgentKind::Codex, "b");
        assert_eq!(sections_sorted(&sessions, &store, 100, ThreadSort::Recent).settled, vec![ka.clone(), kb.clone()]);
        assert_eq!(sections_sorted(&sessions, &store, 100, ThreadSort::Created).settled, vec![kb, ka]);
    }

    #[test]
    fn streaming_replies_do_not_reorder_running_threads() {
        use crate::sidebar_layout::ThreadSort;
        let row = |id: &str, cwd: &str, spoke: u64| {
            let mut session = with_status(bare(AgentKind::Codex, id), TurnStatus::Running);
            session.cwd = Some(PathBuf::from(cwd));
            session.turns[0].started_at = Some(spoke);
            session.updated_at = Some(spoke);
            session
        };
        let mut sessions = [row("a", "/w/one", 10), row("b", "/w/two", 20), row("c", "/w/two", 5)];
        let store = MetaStore::default();
        let order = |sessions: &[Session]| (
            sections_sorted(sessions, &store, 1_000, ThreadSort::Recent).working,
            project_groups_sorted(sessions, &store, ThreadSort::Recent),
        );
        let before = order(&sessions);
        assert_eq!(before.0[0], key_of(AgentKind::Codex, "b"));
        for (index, at) in [(0, 30), (2, 40), (1, 50), (0, 60)] {
            sessions[index].updated_at = Some(at);
            assert_eq!(order(&sessions), before, "{index} が {at} に出力した");
        }
        let mut next = sessions[2].turns[0].clone();
        next.started_at = Some(70);
        sessions[2].turns.push(next);
        let (working, groups) = order(&sessions);
        assert_eq!(working[0], key_of(AgentKind::Codex, "c"));
        assert_eq!(groups[0].1[0], key_of(AgentKind::Codex, "c"));
    }

    #[test]
    fn project_groups_clusters_by_cwd_and_skips_deleted() {
        let mut docs = bare(AgentKind::Claude, "docs-1");
        docs.cwd = Some(PathBuf::from("/tmp/example/docs"));
        docs.updated_at = Some(20);
        let mut api = bare(AgentKind::Claude, "api-1");
        api.cwd = Some(PathBuf::from("/tmp/example/api-server"));
        api.updated_at = Some(10);
        let mut gone = bare(AgentKind::Claude, "gone");
        gone.cwd = Some(PathBuf::from("/tmp/example/docs"));
        gone.updated_at = Some(30);
        let mut other = bare(AgentKind::Claude, "loose");
        other.updated_at = Some(5);
        let sessions = [docs, api, gone, other];
        let mut store = MetaStore::default();
        store.delete(key_of(AgentKind::Claude, "gone"), 1);
        let groups = project_groups(&sessions, &store);
        let names: Vec<_> = groups.iter().map(|(name, _)| name.as_str()).collect();
        assert_eq!(names, ["docs", "api-server", "その他"]);
        assert_eq!(groups[0].1, vec![key_of(AgentKind::Claude, "docs-1")]);
        assert_eq!(groups[1].1, vec![key_of(AgentKind::Claude, "api-1")]);
        assert_eq!(groups[2].1, vec![key_of(AgentKind::Claude, "loose")]);
        assert_eq!(project_label(&sessions[0]), "docs");
        assert_eq!(project_label(&sessions[3]), "その他");
    }

    #[test]
    fn side_session_threads_are_hidden_from_every_list() {
        let mut side = bare(AgentKind::Codex, "side");
        side.cwd = Some(PathBuf::from("/tmp/example/project"));
        side.updated_at = Some(20);
        let mut regular = bare(AgentKind::Codex, "regular");
        regular.cwd = Some(PathBuf::from("/tmp/example/project"));
        regular.updated_at = Some(10);
        let sessions = [side, regular];
        let side_key = key_of(AgentKind::Codex, "side");
        let regular_key = key_of(AgentKind::Codex, "regular");
        let mut store = MetaStore::default();
        store.threads.entry(side_key.clone()).or_default().side_session = true;

        let sections = sections(&sessions, &store, 100);
        let listed: Vec<_> = sections
            .pinned
            .iter()
            .chain(&sections.working)
            .chain(&sections.active)
            .chain(&sections.snoozed)
            .chain(&sections.settled)
            .chain(&sections.archived)
            .collect();
        assert!(!listed.contains(&&side_key));
        assert!(listed.contains(&&regular_key));

        let groups = project_groups(&sessions, &store);
        let project_threads: Vec<_> = groups.iter().flat_map(|(_, keys)| keys).collect();
        assert!(!project_threads.contains(&&side_key));
        assert!(project_threads.contains(&&regular_key));
    }

    #[test]
    fn scratch_project_label_is_shared() {
        let mut session = bare(AgentKind::Claude, "scratch");
        session.cwd = Some(PathBuf::from("/home/user/.hisyocode/scratch/h-thread"));
        assert_eq!(project_label(&session), "一時作業");
    }

    #[test]
    fn two_running_apps_do_not_roll_each_other_back() {
        let home = tempfile::tempdir().unwrap();
        let (a_key, b_key) = (ThreadKey("claude/a".into()), ThreadKey("claude/b".into()));
        let mut seed = MetaStore::default();
        seed.begin_title(a_key.clone(), crate::titles::Stage::Initial, 1);
        seed.begin_title(b_key.clone(), crate::titles::Stage::Initial, 1);
        seed.save(home.path()).unwrap();
        let mut first = MetaStore::load(home.path()).unwrap();
        let mut second = MetaStore::load(home.path()).unwrap();

        first.finish_title(a_key.clone(), "Aの題".into(), false, 5);
        MetaStore::save_changes(home.path(), &[(a_key.clone(), first.threads.get(&a_key).cloned())]).unwrap();
        // The second app still holds the old A and writes B.
        second.finish_title(b_key.clone(), "Bの題".into(), false, 6);
        MetaStore::save_changes(home.path(), &[(b_key.clone(), second.threads.get(&b_key).cloned())]).unwrap();
        // A whole-store write from the stale app keeps the newer A on disk.
        second.save_merged(home.path()).unwrap();

        let disk = MetaStore::load(home.path()).unwrap();
        assert_eq!(disk.threads[&a_key].generated_title.title.as_deref(), Some("Aの題"));
        assert_eq!(disk.threads[&b_key].generated_title.title.as_deref(), Some("Bの題"));
        assert!(second.absorb(disk.clone(), false));
        assert_eq!(second.threads[&a_key].generated_title.title.as_deref(), Some("Aの題"));
        assert!(first.absorb(disk, false));
        assert_eq!(first.threads[&b_key].generated_title.title.as_deref(), Some("Bの題"));
    }
}
