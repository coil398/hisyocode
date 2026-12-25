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
    pub launch_route: Option<crate::text::links::Route>,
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
    pub generated_title: crate::session::titles::Cached,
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
    pub links: Vec<crate::git::prlink::PrLink>,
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
    pub fn begin_title(&mut self, key: ThreadKey, stage: crate::session::titles::Stage, now: Timestamp) -> Undo {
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
                meta.generated_title.attempted = Some(crate::session::titles::Stage::Refined);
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
    pub fn link(&mut self, key: ThreadKey, link: crate::git::prlink::PrLink, now: Timestamp) -> Undo {
        self.edit(key, now, |meta| {
            let forgot = meta.unlinked.len();
            meta.unlinked.retain(|url| *url != link.url);
            let forgot = meta.unlinked.len() != forgot;
            use crate::git::prlink::{LinkKind, PrState};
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
                if crate::settings::sidebar_layout::move_relative(&mut ordered, &key, &target, after) {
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

    pub fn replay_pending(base: &Path, queue: &mut crate::queue::pending::PendingQueue, now: Timestamp) -> Result<Self, &'static str> {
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

fn is_default_title(title: &crate::session::titles::Cached) -> bool {
    title == &crate::session::titles::Cached::default()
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
    sections_sorted(sessions, store, now, crate::settings::sidebar_layout::ThreadSort::Manual)
}

pub fn sections_sorted(
    sessions: &[Session],
    store: &MetaStore,
    now: Timestamp,
    sort: crate::settings::sidebar_layout::ThreadSort,
) -> Sections {
    use crate::settings::sidebar_layout::ThreadSort;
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
        crate::git::worktrees::is_scratch_path_str(&cwd.to_string_lossy())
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
    project_groups_sorted(sessions, store, crate::settings::sidebar_layout::ThreadSort::Manual)
}

pub fn project_groups_sorted(
    sessions: &[Session],
    store: &MetaStore,
    sort: crate::settings::sidebar_layout::ThreadSort,
) -> Vec<(String, Vec<ThreadKey>)> {
    let mut buckets: std::collections::BTreeMap<String, Vec<(u64, ThreadKey)>> =
        std::collections::BTreeMap::new();
    for session in sessions {
        let key = ThreadKey::of(session);
        let meta = store.threads.get(&key);
        if meta.is_some_and(|meta| meta.side_session) || is_deleted(meta) || is_archived(meta) {
            continue;
        }
        let at = if sort == crate::settings::sidebar_layout::ThreadSort::Created {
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

fn new_or_merged_pr(saved: &[crate::git::prlink::PrLink], link: &crate::git::prlink::PrLink) -> bool {
    use crate::git::prlink::{LinkKind, PrState};
    link.kind == LinkKind::Pr && match saved.iter().find(|old| old.kind == LinkKind::Pr && old.url == link.url) {
        None => true,
        Some(old) => link.state == PrState::Merged && matches!(old.state, PrState::Open | PrState::Closed),
    }
}

fn merged_pr_pending(meta: &ThreadMeta) -> bool {
    !meta.merged_pr_handled && pr_merged(meta)
}

fn pr_merged(meta: &ThreadMeta) -> bool {
    use crate::git::prlink::{LinkKind, PrState};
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
    use crate::git::prlink::{LinkKind, PrState};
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
mod tests;
