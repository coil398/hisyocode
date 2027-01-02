//! 永続カスタムスレッドグループと複数セッション分割グリッドのモデル・保存・分割木演算。

use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};

use crate::{
    events::{ensure_dir, save_atomic},
    project::work_split::UuidString,
    session::Timestamp,
    settings::sidebar_layout::move_relative,
    threads::ThreadKey,
};

pub const MIN_SPLIT_RATIO: f32 = 0.15;
pub const MAX_SPLIT_RATIO: f32 = 0.85;
pub const DEFAULT_SPLIT_RATIO: f32 = 0.5;

pub fn clamp_ratio(ratio: f32) -> f32 {
    if ratio.is_finite() {
        ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO)
    } else {
        DEFAULT_SPLIT_RATIO
    }
}

fn default_ratio() -> f32 {
    DEFAULT_SPLIT_RATIO
}

fn deserialize_ratio<'de, D>(deserializer: D) -> Result<f32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = f32::deserialize(deserializer)?;
    Ok(clamp_ratio(value))
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GridLayoutMode {
    #[default]
    AutoGrid,
    Horizontal,
    Vertical,
    FreeSplit,
}

impl GridLayoutMode {
    pub const ALL: [Self; 4] = [
        Self::AutoGrid,
        Self::Horizontal,
        Self::Vertical,
        Self::FreeSplit,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::AutoGrid => "自動グリッド",
            Self::Horizontal => "横並び",
            Self::Vertical => "縦並び",
            Self::FreeSplit => "自由分割",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GridInputMode {
    #[default]
    PerTile,
    SharedComposer,
}

impl GridInputMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::PerTile => "個別入力",
            Self::SharedComposer => "監視・共通入力",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SplitAxis {
    /// 左右分割（縦の仕切り線）。
    Horizontal,
    /// 上下分割（横の仕切り線）。
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DropEdge {
    Left,
    Right,
    Top,
    Bottom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SplitNode {
    Leaf {
        thread: ThreadKey,
    },
    Split {
        id: u64,
        axis: SplitAxis,
        #[serde(default = "default_ratio", deserialize_with = "deserialize_ratio")]
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    pub fn leaf(thread: ThreadKey) -> Self {
        Self::Leaf { thread }
    }

    pub fn max_split_id(&self) -> u64 {
        match self {
            Self::Leaf { .. } => 0,
            Self::Split {
                id, first, second, ..
            } => (*id)
                .max(first.max_split_id())
                .max(second.max_split_id()),
        }
    }

    pub fn next_split_id(&self) -> u64 {
        self.max_split_id().saturating_add(1)
    }

    pub fn leaves(&self) -> Vec<ThreadKey> {
        let mut out = Vec::new();
        self.collect_leaves(&mut out);
        out
    }

    fn collect_leaves(&self, out: &mut Vec<ThreadKey>) {
        match self {
            Self::Leaf { thread } => out.push(thread.clone()),
            Self::Split { first, second, .. } => {
                first.collect_leaves(out);
                second.collect_leaves(out);
            }
        }
    }

    pub fn contains(&self, key: &ThreadKey) -> bool {
        match self {
            Self::Leaf { thread } => thread == key,
            Self::Split { first, second, .. } => first.contains(key) || second.contains(key),
        }
    }

    pub fn from_threads(mode: GridLayoutMode, threads: &[ThreadKey]) -> Option<Self> {
        let items = dedup_threads(threads.iter().cloned());
        if items.is_empty() {
            return None;
        }
        let mut next_id = 1u64;
        Some(match mode {
            GridLayoutMode::Horizontal => {
                build_balanced_leaves(&items, SplitAxis::Horizontal, &mut next_id)
            }
            GridLayoutMode::Vertical => {
                build_balanced_leaves(&items, SplitAxis::Vertical, &mut next_id)
            }
            GridLayoutMode::AutoGrid | GridLayoutMode::FreeSplit => {
                let (cols, _) = auto_grid_dims(items.len(), 1200.0, 1.0);
                let row_nodes: Vec<SplitNode> = items
                    .chunks(cols.max(1))
                    .map(|row| build_balanced_leaves(row, SplitAxis::Horizontal, &mut next_id))
                    .collect();
                build_balanced_nodes(row_nodes, SplitAxis::Vertical, &mut next_id)
            }
        })
    }

    pub fn reconcile(self, valid_threads: &[ThreadKey]) -> Option<Self> {
        let valid_order = dedup_threads(valid_threads.iter().cloned());
        let valid_set: BTreeSet<&ThreadKey> = valid_order.iter().collect();
        let mut seen = BTreeSet::new();
        let mut tree = self.prune(&valid_set, &mut seen);
        for thread in valid_order {
            if seen.contains(&thread) {
                continue;
            }
            match tree {
                None => {
                    seen.insert(thread.clone());
                    tree = Some(Self::leaf(thread));
                }
                Some(mut current) => {
                    let next_id = current.next_split_id();
                    let axis = if current.min_cols() <= current.min_rows() {
                        SplitAxis::Horizontal
                    } else {
                        SplitAxis::Vertical
                    };
                    current.append_to_trailing_leaf(thread.clone(), axis, next_id);
                    seen.insert(thread);
                    tree = Some(current);
                }
            }
        }
        tree
    }

    fn prune(
        self,
        valid_set: &BTreeSet<&ThreadKey>,
        seen: &mut BTreeSet<ThreadKey>,
    ) -> Option<Self> {
        match self {
            Self::Leaf { thread } => {
                if valid_set.contains(&thread) && seen.insert(thread.clone()) {
                    Some(Self::Leaf { thread })
                } else {
                    None
                }
            }
            Self::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                let first = first.prune(valid_set, seen);
                let second = second.prune(valid_set, seen);
                match (first, second) {
                    (Some(first), Some(second)) => Some(Self::Split {
                        id,
                        axis,
                        ratio: clamp_ratio(ratio),
                        first: Box::new(first),
                        second: Box::new(second),
                    }),
                    (Some(node), None) | (None, Some(node)) => Some(node),
                    (None, None) => None,
                }
            }
        }
    }

    fn append_to_trailing_leaf(&mut self, incoming: ThreadKey, axis: SplitAxis, split_id: u64) {
        match self {
            Self::Leaf { thread } => {
                let existing = thread.clone();
                *self = Self::Split {
                    id: split_id,
                    axis,
                    ratio: DEFAULT_SPLIT_RATIO,
                    first: Box::new(Self::Leaf { thread: existing }),
                    second: Box::new(Self::Leaf { thread: incoming }),
                };
            }
            Self::Split { second, .. } => {
                second.append_to_trailing_leaf(incoming, axis, split_id);
            }
        }
    }

    pub fn split_leaf(&mut self, target: &ThreadKey, incoming: ThreadKey, edge: DropEdge) -> bool {
        if target == &incoming || !self.contains(target) {
            return false;
        }
        let placeholder = Self::leaf(target.clone());
        let original = std::mem::replace(self, placeholder);
        let Some(mut cleaned) = original.remove_leaf(&incoming) else {
            return false;
        };
        let next_id = cleaned.next_split_id();
        let inserted = cleaned.split_leaf_in_place(target, incoming, edge, next_id);
        *self = cleaned;
        inserted
    }

    fn split_leaf_in_place(
        &mut self,
        target: &ThreadKey,
        incoming: ThreadKey,
        edge: DropEdge,
        split_id: u64,
    ) -> bool {
        match self {
            Self::Leaf { thread } if thread == target => {
                let existing = Self::Leaf {
                    thread: thread.clone(),
                };
                let added = Self::Leaf { thread: incoming };
                let (axis, first, second) = match edge {
                    DropEdge::Left => (SplitAxis::Horizontal, added, existing),
                    DropEdge::Right => (SplitAxis::Horizontal, existing, added),
                    DropEdge::Top => (SplitAxis::Vertical, added, existing),
                    DropEdge::Bottom => (SplitAxis::Vertical, existing, added),
                };
                *self = Self::Split {
                    id: split_id,
                    axis,
                    ratio: DEFAULT_SPLIT_RATIO,
                    first: Box::new(first),
                    second: Box::new(second),
                };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                first.split_leaf_in_place(target, incoming.clone(), edge, split_id)
                    || second.split_leaf_in_place(target, incoming, edge, split_id)
            }
        }
    }

    pub fn remove_leaf(self, key: &ThreadKey) -> Option<Self> {
        match self {
            Self::Leaf { thread } => (&thread != key).then_some(Self::Leaf { thread }),
            Self::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => match (first.remove_leaf(key), second.remove_leaf(key)) {
                (Some(first), Some(second)) => Some(Self::Split {
                    id,
                    axis,
                    ratio: clamp_ratio(ratio),
                    first: Box::new(first),
                    second: Box::new(second),
                }),
                (Some(node), None) | (None, Some(node)) => Some(node),
                (None, None) => None,
            },
        }
    }

    pub fn swap_leaves(&mut self, a: &ThreadKey, b: &ThreadKey) -> bool {
        if a == b || !self.contains(a) || !self.contains(b) {
            return false;
        }
        self.swap_leaves_unchecked(a, b);
        true
    }

    fn swap_leaves_unchecked(&mut self, a: &ThreadKey, b: &ThreadKey) {
        match self {
            Self::Leaf { thread } => {
                if thread == a {
                    *thread = b.clone();
                } else if thread == b {
                    *thread = a.clone();
                }
            }
            Self::Split { first, second, .. } => {
                first.swap_leaves_unchecked(a, b);
                second.swap_leaves_unchecked(a, b);
            }
        }
    }

    pub fn replace_leaf(&mut self, old: &ThreadKey, new: ThreadKey) -> bool {
        if old == &new || !self.contains(old) {
            return false;
        }
        if self.contains(&new) {
            let placeholder = Self::leaf(new.clone());
            let original = std::mem::replace(self, placeholder);
            if let Some(cleaned) = original.remove_leaf(old) {
                *self = cleaned;
            }
            return true;
        }
        self.replace_leaf_unchecked(old, &new)
    }

    fn replace_leaf_unchecked(&mut self, old: &ThreadKey, new: &ThreadKey) -> bool {
        match self {
            Self::Leaf { thread } if thread == old => {
                *thread = new.clone();
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                first.replace_leaf_unchecked(old, new) || second.replace_leaf_unchecked(old, new)
            }
        }
    }

    pub fn set_ratio(&mut self, split_id: u64, ratio: f32) -> bool {
        match self {
            Self::Leaf { .. } => false,
            Self::Split {
                id,
                ratio: current,
                first,
                second,
                ..
            } => {
                if *id == split_id {
                    *current = clamp_ratio(ratio);
                    return true;
                }
                first.set_ratio(split_id, ratio) || second.set_ratio(split_id, ratio)
            }
        }
    }

    pub fn min_cols(&self) -> usize {
        match self {
            Self::Leaf { .. } => 1,
            Self::Split {
                axis: SplitAxis::Horizontal,
                first,
                second,
                ..
            } => first.min_cols() + second.min_cols(),
            Self::Split {
                axis: SplitAxis::Vertical,
                first,
                second,
                ..
            } => first.min_cols().max(second.min_cols()),
        }
    }

    pub fn min_rows(&self) -> usize {
        match self {
            Self::Leaf { .. } => 1,
            Self::Split {
                axis: SplitAxis::Horizontal,
                first,
                second,
                ..
            } => first.min_rows().max(second.min_rows()),
            Self::Split {
                axis: SplitAxis::Vertical,
                first,
                second,
                ..
            } => first.min_rows() + second.min_rows(),
        }
    }

    pub fn clamp_all_ratios(&mut self) {
        if let Self::Split {
            ratio,
            first,
            second,
            ..
        } = self
        {
            *ratio = clamp_ratio(*ratio);
            first.clamp_all_ratios();
            second.clamp_all_ratios();
        }
    }
}

fn build_balanced_leaves(items: &[ThreadKey], axis: SplitAxis, next_id: &mut u64) -> SplitNode {
    debug_assert!(!items.is_empty());
    if items.len() == 1 {
        return SplitNode::leaf(items[0].clone());
    }
    let mid = items.len() / 2;
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    let ratio = clamp_ratio(mid as f32 / items.len() as f32);
    let first = build_balanced_leaves(&items[..mid], axis, next_id);
    let second = build_balanced_leaves(&items[mid..], axis, next_id);
    SplitNode::Split {
        id,
        axis,
        ratio,
        first: Box::new(first),
        second: Box::new(second),
    }
}

fn build_balanced_nodes(
    mut nodes: Vec<SplitNode>,
    axis: SplitAxis,
    next_id: &mut u64,
) -> SplitNode {
    debug_assert!(!nodes.is_empty());
    if nodes.len() == 1 {
        return nodes.pop().unwrap();
    }
    let mid = nodes.len() / 2;
    let total = nodes.len();
    let right = nodes.split_off(mid);
    let id = *next_id;
    *next_id = next_id.saturating_add(1);
    let ratio = clamp_ratio(mid as f32 / total as f32);
    let first = build_balanced_nodes(nodes, axis, next_id);
    let second = build_balanced_nodes(right, axis, next_id);
    SplitNode::Split {
        id,
        axis,
        ratio,
        first: Box::new(first),
        second: Box::new(second),
    }
}

pub fn auto_grid_dims(count: usize, avail_width: f32, min_tile_width: f32) -> (usize, usize) {
    if count == 0 {
        return (0, 0);
    }
    let cols = match count {
        1 => 1,
        2 => 2,
        3..=4 => 2,
        5..=6 => 3,
        7..=9 => 3,
        _ => {
            if avail_width >= 1400.0 {
                4
            } else {
                3
            }
        }
    };
    let max_cols = if avail_width.is_finite() && min_tile_width.is_finite() {
        (avail_width / min_tile_width.max(1.0)).floor().max(1.0) as usize
    } else {
        cols
    };
    let effective_cols = cols.min(max_cols).max(1);
    let rows = count.div_ceil(effective_cols);
    (effective_cols, rows)
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct GroupGridPrefs {
    pub layout_mode: GridLayoutMode,
    pub input_mode: GridInputMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split_tree: Option<SplitNode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub active_thread: Option<ThreadKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionGroup {
    pub id: String,
    pub name: String,
    pub threads: Vec<ThreadKey>,
    pub grid: GroupGridPrefs,
    pub created_at: Timestamp,
    pub updated_at: Timestamp,
}

impl Default for SessionGroup {
    fn default() -> Self {
        Self {
            id: String::new(),
            name: String::new(),
            threads: Vec::new(),
            grid: GroupGridPrefs::default(),
            created_at: 0,
            updated_at: 0,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SessionGroups {
    pub groups: Vec<SessionGroup>,
    pub collapsed: BTreeSet<String>,
    pub all_collapsed: bool,
    pub muted: BTreeSet<String>,
    pub project_layouts: BTreeMap<String, GroupGridPrefs>,
}

pub fn path(home: &Path) -> PathBuf {
    home.join(".hisyocode").join("session-groups.json")
}

impl SessionGroups {
    pub fn load(home: &Path) -> Result<Self, String> {
        Self::load_from(&path(home))
    }

    pub fn save(&self, home: &Path) -> Result<(), String> {
        self.save_to(&path(home))
    }

    pub fn load_from(path: &Path) -> Result<Self, String> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error.to_string()),
        };
        let mut groups: Self = serde_json::from_slice(&bytes).map_err(|error| error.to_string())?;
        groups.normalize();
        Ok(groups)
    }

    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let dir = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .ok_or_else(|| "保存先がありません".to_string())?;
        ensure_dir(dir).map_err(str::to_owned)?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|error| error.to_string())?;
        save_atomic(dir, path, &bytes).map_err(str::to_owned)
    }

    pub fn group_of(&self, key: &ThreadKey) -> Option<&SessionGroup> {
        self.groups
            .iter()
            .find(|group| group.threads.iter().any(|thread| thread == key))
    }

    pub fn group_id_of(&self, key: &ThreadKey) -> Option<&str> {
        self.group_of(key).map(|group| group.id.as_str())
    }

    pub fn get(&self, id: &str) -> Option<&SessionGroup> {
        self.groups.iter().find(|group| group.id == id)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut SessionGroup> {
        self.groups.iter_mut().find(|group| group.id == id)
    }

    pub fn create_group(
        &mut self,
        name: String,
        threads: Vec<ThreadKey>,
    ) -> Result<&SessionGroup, String> {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err("グループ名を入力してください".into());
        }
        let threads = dedup_threads(threads);
        let thread_set: BTreeSet<ThreadKey> = threads.iter().cloned().collect();
        let now = crate::sys::now_ms();
        self.remove_threads_with_time(&thread_set, now);
        self.groups.push(SessionGroup {
            id: UuidString::new_v4().to_string(),
            name,
            threads,
            grid: GroupGridPrefs::default(),
            created_at: now,
            updated_at: now,
        });
        Ok(self.groups.last().unwrap())
    }

    pub fn rename_group(&mut self, id: &str, name: String) -> Result<(), String> {
        let name = name.trim().to_owned();
        if name.is_empty() {
            return Err("グループ名を入力してください".into());
        }
        let group = self
            .get_mut(id)
            .ok_or_else(|| "グループが見つかりません".to_string())?;
        if group.name != name {
            group.name = name;
            group.updated_at = crate::sys::now_ms();
        }
        Ok(())
    }

    pub fn delete_group(&mut self, id: &str) -> bool {
        let before = self.groups.len();
        self.groups.retain(|group| group.id != id);
        let removed = self.groups.len() != before;
        self.collapsed.remove(id);
        self.muted.remove(id);
        removed
    }

    pub fn add_thread(&mut self, group_id: &str, key: ThreadKey) -> bool {
        let Some(target_idx) = self.groups.iter().position(|group| group.id == group_id) else {
            return false;
        };
        if self.groups[target_idx].threads.contains(&key) {
            return false;
        }
        let now = crate::sys::now_ms();
        for (idx, group) in self.groups.iter_mut().enumerate() {
            if idx != target_idx {
                remove_key_from_group(group, &key, now);
            }
        }
        let target = &mut self.groups[target_idx];
        target.threads.push(key);
        if let Some(tree) = target.grid.split_tree.take() {
            target.grid.split_tree = tree.reconcile(&target.threads);
        }
        target.updated_at = now;
        true
    }

    pub fn set_group_threads(&mut self, group_id: &str, threads: Vec<ThreadKey>) -> bool {
        let Some(target_idx) = self.groups.iter().position(|group| group.id == group_id) else {
            return false;
        };
        let deduped = dedup_threads(threads);
        let thread_set: BTreeSet<ThreadKey> = deduped.iter().cloned().collect();
        let now = crate::sys::now_ms();
        let mut changed = false;
        for (idx, group) in self.groups.iter_mut().enumerate() {
            if idx != target_idx {
                changed |= remove_keys_from_group(group, &thread_set, now);
            }
        }
        let target = &mut self.groups[target_idx];
        if target.threads != deduped {
            target.threads = deduped;
            sync_group_grid(target);
            target.updated_at = now;
            changed = true;
        }
        changed
    }

    pub fn remove_thread(&mut self, key: &ThreadKey) -> Option<String> {
        let now = crate::sys::now_ms();
        for group in &mut self.groups {
            if remove_key_from_group(group, key, now) {
                return Some(group.id.clone());
            }
        }
        None
    }

    pub fn remove_threads(&mut self, keys: &BTreeSet<ThreadKey>) -> bool {
        if keys.is_empty() {
            return false;
        }
        self.remove_threads_with_time(keys, crate::sys::now_ms())
    }

    fn remove_threads_with_time(&mut self, keys: &BTreeSet<ThreadKey>, now: Timestamp) -> bool {
        let mut changed = false;
        for group in &mut self.groups {
            changed |= remove_keys_from_group(group, keys, now);
        }
        changed
    }

    pub fn reorder_thread(
        &mut self,
        group_id: &str,
        dragged: &ThreadKey,
        target: &ThreadKey,
        after: bool,
    ) -> bool {
        let Some(group) = self.get_mut(group_id) else {
            return false;
        };
        if move_relative(&mut group.threads, dragged, target, after) {
            group.updated_at = crate::sys::now_ms();
            return true;
        }
        false
    }

    pub fn reorder_group(&mut self, dragged_id: &str, target_id: &str, after: bool) -> bool {
        if dragged_id == target_id {
            return false;
        }
        let Some(from) = self.groups.iter().position(|group| group.id == dragged_id) else {
            return false;
        };
        let Some(target) = self.groups.iter().position(|group| group.id == target_id) else {
            return false;
        };
        let to = target + usize::from(after) - usize::from(from < target);
        if from == to {
            return false;
        }
        let item = self.groups.remove(from);
        self.groups.insert(to, item);
        true
    }

    pub fn toggle_collapsed(&mut self, id: &str) {
        if !self.collapsed.remove(id) {
            self.collapsed.insert(id.to_owned());
        }
    }

    pub fn toggle_all_collapsed(&mut self) {
        self.all_collapsed = !self.all_collapsed;
    }

    pub fn is_collapsed(&self, id: &str) -> bool {
        self.collapsed.contains(id)
    }

    pub fn toggle_muted(&mut self, id: &str) {
        if !self.muted.remove(id) {
            self.muted.insert(id.to_owned());
        }
    }

    pub fn is_muted(&self, id: &str) -> bool {
        self.muted.contains(id)
    }

    pub fn replace_thread_key(&mut self, old: &ThreadKey, new: &ThreadKey) -> bool {
        if old == new {
            return false;
        }
        let now = crate::sys::now_ms();
        let new_already_grouped = self.groups.iter().any(|group| group.threads.contains(new));
        let mut changed = false;
        for group in &mut self.groups {
            let mut group_changed = false;
            if let Some(pos) = group.threads.iter().position(|thread| thread == old) {
                if new_already_grouped {
                    group.threads.remove(pos);
                } else {
                    group.threads[pos] = new.clone();
                }
                group_changed = true;
            }
            if group.grid.active_thread.as_ref() == Some(old) {
                if new_already_grouped && !group.threads.contains(new) {
                    group.grid.active_thread = group.threads.first().cloned();
                } else {
                    group.grid.active_thread = Some(new.clone());
                }
                group_changed = true;
            }
            if let Some(tree) = group.grid.split_tree.as_mut() {
                group_changed |= tree.replace_leaf(old, new.clone());
            }
            if group_changed {
                sync_group_grid(group);
                group.updated_at = now;
                changed = true;
            }
        }
        for prefs in self.project_layouts.values_mut() {
            if prefs.active_thread.as_ref() == Some(old) {
                prefs.active_thread = Some(new.clone());
                changed = true;
            }
            if let Some(tree) = prefs.split_tree.as_mut() {
                changed |= tree.replace_leaf(old, new.clone());
            }
        }
        changed
    }

    pub fn normalize(&mut self) {
        let mut seen = BTreeSet::new();
        for group in &mut self.groups {
            group.threads.retain(|thread| seen.insert(thread.clone()));
            sync_group_grid(group);
        }
        let valid_ids: BTreeSet<String> = self.groups.iter().map(|group| group.id.clone()).collect();
        self.collapsed.retain(|id| valid_ids.contains(id));
        self.muted.retain(|id| valid_ids.contains(id));
        for prefs in self.project_layouts.values_mut() {
            if let Some(tree) = prefs.split_tree.as_mut() {
                tree.clamp_all_ratios();
            }
        }
    }
}

fn dedup_threads(threads: impl IntoIterator<Item = ThreadKey>) -> Vec<ThreadKey> {
    let mut seen = BTreeSet::new();
    threads
        .into_iter()
        .filter(|thread| seen.insert(thread.clone()))
        .collect()
}

fn remove_key_from_group(group: &mut SessionGroup, key: &ThreadKey, now: Timestamp) -> bool {
    let before = group.threads.len();
    group.threads.retain(|thread| thread != key);
    if group.threads.len() == before {
        return false;
    }
    sync_group_grid(group);
    group.updated_at = now;
    true
}

fn remove_keys_from_group(
    group: &mut SessionGroup,
    keys: &BTreeSet<ThreadKey>,
    now: Timestamp,
) -> bool {
    let before = group.threads.len();
    group.threads.retain(|thread| !keys.contains(thread));
    if group.threads.len() == before {
        return false;
    }
    sync_group_grid(group);
    group.updated_at = now;
    true
}

fn sync_group_grid(group: &mut SessionGroup) {
    if let Some(active) = &group.grid.active_thread {
        if !group.threads.contains(active) {
            group.grid.active_thread = group.threads.first().cloned();
        }
    }
    if let Some(tree) = group.grid.split_tree.take() {
        let mut tree = tree;
        tree.clamp_all_ratios();
        group.grid.split_tree = tree.reconcile(&group.threads);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: &str) -> ThreadKey {
        ThreadKey(format!("claude/{name}"))
    }

    #[test]
    fn persistence_round_trip_and_missing_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(".hisyocode").join("session-groups.json");
        assert_eq!(SessionGroups::load_from(&file).unwrap(), SessionGroups::default());
        assert_eq!(SessionGroups::load(dir.path()).unwrap(), SessionGroups::default());

        let mut store = SessionGroups::default();
        let id = store
            .create_group("開発".into(), vec![key("a"), key("b"), key("a")])
            .unwrap()
            .id
            .clone();
        store.toggle_collapsed(&id);
        store.toggle_all_collapsed();
        store.toggle_muted(&id);
        store.project_layouts.insert(
            "project-1".into(),
            GroupGridPrefs {
                layout_mode: GridLayoutMode::FreeSplit,
                input_mode: GridInputMode::SharedComposer,
                split_tree: SplitNode::from_threads(
                    GridLayoutMode::Horizontal,
                    &[key("a"), key("b")],
                ),
                active_thread: Some(key("b")),
            },
        );
        store.save(dir.path()).unwrap();

        let loaded = SessionGroups::load(dir.path()).unwrap();
        assert_eq!(loaded, store);
        assert_eq!(loaded.get(&id).unwrap().threads, vec![key("a"), key("b")]);
        assert!(loaded.is_collapsed(&id));
        assert!(loaded.all_collapsed);
        assert!(loaded.is_muted(&id));
    }

    #[test]
    fn single_group_invariant_and_member_operations() {
        let mut store = SessionGroups::default();
        assert!(store.create_group("   ".into(), vec![]).is_err());

        let g1 = store
            .create_group("G1".into(), vec![key("a"), key("b")])
            .unwrap()
            .id
            .clone();
        let g2 = store
            .create_group("G2".into(), vec![key("b"), key("c")])
            .unwrap()
            .id
            .clone();

        assert_eq!(store.get(&g1).unwrap().threads, vec![key("a")]);
        assert_eq!(store.get(&g2).unwrap().threads, vec![key("b"), key("c")]);
        assert_eq!(store.group_id_of(&key("b")), Some(g2.as_str()));

        assert!(store.rename_group(&g1, "   ".into()).is_err());
        store.rename_group(&g1, "Renamed".into()).unwrap();
        assert_eq!(store.get(&g1).unwrap().name, "Renamed");

        assert!(!store.add_thread("missing", key("b")));
        assert_eq!(store.group_id_of(&key("b")), Some(g2.as_str()));

        assert!(store.add_thread(&g1, key("b")));
        assert!(!store.add_thread(&g1, key("b")));
        assert_eq!(store.get(&g1).unwrap().threads, vec![key("a"), key("b")]);
        assert_eq!(store.get(&g2).unwrap().threads, vec![key("c")]);

        assert!(store.set_group_threads(&g2, vec![key("b"), key("d"), key("b")]));
        assert_eq!(store.get(&g1).unwrap().threads, vec![key("a")]);
        assert_eq!(store.get(&g2).unwrap().threads, vec![key("b"), key("d")]);

        store.get_mut(&g2).unwrap().grid.active_thread = Some(key("b"));
        assert_eq!(store.remove_thread(&key("b")), Some(g2.clone()));
        assert_eq!(store.get(&g2).unwrap().grid.active_thread, Some(key("d")));
        assert_eq!(store.remove_thread(&key("missing")), None);

        store.toggle_collapsed(&g1);
        store.toggle_muted(&g1);
        assert!(store.delete_group(&g1));
        assert!(!store.delete_group(&g1));
        assert!(!store.is_collapsed(&g1));
        assert!(!store.is_muted(&g1));

        let bulk = BTreeSet::from([key("d")]);
        assert!(store.remove_threads(&bulk));
        assert!(store.get(&g2).unwrap().threads.is_empty());
        assert_eq!(store.get(&g2).unwrap().grid.active_thread, None);
    }

    #[test]
    fn reorder_groups_and_threads() {
        let mut store = SessionGroups::default();
        let g1 = store
            .create_group("1".into(), vec![key("a"), key("b"), key("c")])
            .unwrap()
            .id
            .clone();
        let g2 = store.create_group("2".into(), vec![]).unwrap().id.clone();
        let g3 = store.create_group("3".into(), vec![]).unwrap().id.clone();

        assert!(store.reorder_thread(&g1, &key("a"), &key("c"), true));
        assert_eq!(
            store.get(&g1).unwrap().threads,
            vec![key("b"), key("c"), key("a")]
        );
        assert!(store.reorder_thread(&g1, &key("a"), &key("b"), false));
        assert_eq!(
            store.get(&g1).unwrap().threads,
            vec![key("a"), key("b"), key("c")]
        );

        assert!(store.reorder_group(&g1, &g3, true));
        let ids: Vec<&str> = store.groups.iter().map(|g| g.id.as_str()).collect();
        assert_eq!(ids, vec![g2.as_str(), g3.as_str(), g1.as_str()]);
        assert!(!store.reorder_group(&g1, &g1, false));
    }

    #[test]
    fn replace_thread_key_and_normalize() {
        let mut store = SessionGroups::default();
        let g1 = store
            .create_group("G1".into(), vec![key("a"), key("b")])
            .unwrap()
            .id
            .clone();
        let g2 = store
            .create_group("G2".into(), vec![key("c")])
            .unwrap()
            .id
            .clone();
        store.get_mut(&g1).unwrap().grid = GroupGridPrefs {
            layout_mode: GridLayoutMode::FreeSplit,
            input_mode: GridInputMode::PerTile,
            split_tree: SplitNode::from_threads(GridLayoutMode::Horizontal, &[key("a"), key("b")]),
            active_thread: Some(key("a")),
        };

        assert!(store.replace_thread_key(&key("a"), &key("a2")));
        assert_eq!(store.get(&g1).unwrap().threads, vec![key("a2"), key("b")]);
        assert_eq!(store.get(&g1).unwrap().grid.active_thread, Some(key("a2")));
        assert_eq!(
            store.get(&g1).unwrap().grid.split_tree.as_ref().unwrap().leaves(),
            vec![key("a2"), key("b")]
        );

        // Replacing into a key already owned by another group preserves global uniqueness.
        assert!(store.replace_thread_key(&key("b"), &key("c")));
        assert_eq!(store.get(&g1).unwrap().threads, vec![key("a2")]);
        assert_eq!(store.get(&g2).unwrap().threads, vec![key("c")]);
        assert_eq!(
            store.get(&g1).unwrap().grid.split_tree.as_ref().unwrap().leaves(),
            vec![key("a2")]
        );

        // Inject corrupt state and verify normalize() repairs it.
        store.groups.push(SessionGroup {
            id: "dup".into(),
            name: "Dup".into(),
            threads: vec![key("a2"), key("x"), key("x")],
            grid: GroupGridPrefs {
                layout_mode: GridLayoutMode::FreeSplit,
                input_mode: GridInputMode::PerTile,
                split_tree: Some(SplitNode::Split {
                    id: 1,
                    axis: SplitAxis::Horizontal,
                    ratio: f32::NAN,
                    first: Box::new(SplitNode::leaf(key("x"))),
                    second: Box::new(SplitNode::leaf(key("stale"))),
                }),
                active_thread: Some(key("stale")),
            },
            created_at: 0,
            updated_at: 0,
        });
        store.collapsed.insert("missing".into());
        store.muted.insert("missing".into());
        store.normalize();

        let dup = store.get("dup").unwrap();
        assert_eq!(dup.threads, vec![key("x")]);
        assert_eq!(dup.grid.active_thread, Some(key("x")));
        assert_eq!(dup.grid.split_tree, Some(SplitNode::leaf(key("x"))));
        assert!(!store.is_collapsed("missing"));
        assert!(!store.is_muted("missing"));
    }

    #[test]
    fn split_ratio_clamping_and_deserialization() {
        assert_eq!(clamp_ratio(f32::NAN), DEFAULT_SPLIT_RATIO);
        assert_eq!(clamp_ratio(f32::INFINITY), DEFAULT_SPLIT_RATIO);
        assert_eq!(clamp_ratio(f32::NEG_INFINITY), DEFAULT_SPLIT_RATIO);
        assert_eq!(clamp_ratio(0.01), MIN_SPLIT_RATIO);
        assert_eq!(clamp_ratio(0.99), MAX_SPLIT_RATIO);
        assert_eq!(clamp_ratio(0.42), 0.42);

        let raw = r#"{"kind":"split","id":1,"axis":"horizontal","ratio":0.95,"first":{"kind":"leaf","thread":"claude/a"},"second":{"kind":"leaf","thread":"claude/b"}}"#;
        let node: SplitNode = serde_json::from_str(raw).unwrap();
        match node {
            SplitNode::Split { ratio, .. } => assert_eq!(ratio, MAX_SPLIT_RATIO),
            _ => panic!("expected split"),
        }
    }

    #[test]
    fn split_node_algebra_operations() {
        assert_eq!(
            SplitNode::from_threads(GridLayoutMode::AutoGrid, &[]),
            None
        );

        let mut tree = SplitNode::from_threads(
            GridLayoutMode::Horizontal,
            &[key("a"), key("b"), key("c")],
        )
        .unwrap();
        assert_eq!(tree.leaves(), vec![key("a"), key("b"), key("c")]);
        assert_eq!(tree.min_cols(), 3);
        assert_eq!(tree.min_rows(), 1);
        assert_eq!(tree.max_split_id(), 2);
        assert_eq!(tree.next_split_id(), 3);

        assert!(tree.set_ratio(1, 0.99));
        assert!(!tree.set_ratio(99, 0.5));
        match &tree {
            SplitNode::Split { ratio, .. } => assert_eq!(*ratio, MAX_SPLIT_RATIO),
            _ => panic!("expected root split"),
        }

        // Split leaf with new thread on Top.
        assert!(tree.split_leaf(&key("b"), key("d"), DropEdge::Top));
        assert_eq!(tree.leaves(), vec![key("a"), key("d"), key("b"), key("c")]);
        assert_eq!(tree.min_rows(), 2);
        assert_eq!(tree.min_cols(), 3);

        // Split leaf with existing thread moves it cleanly without duplicates.
        assert!(tree.split_leaf(&key("c"), key("a"), DropEdge::Right));
        assert_eq!(tree.leaves(), vec![key("d"), key("b"), key("c"), key("a")]);
        assert!(!tree.split_leaf(&key("c"), key("c"), DropEdge::Left));
        assert!(!tree.split_leaf(&key("missing"), key("z"), DropEdge::Left));

        // Swap leaves.
        assert!(tree.swap_leaves(&key("d"), &key("a")));
        assert_eq!(tree.leaves(), vec![key("a"), key("b"), key("c"), key("d")]);
        assert!(!tree.swap_leaves(&key("a"), &key("a")));
        assert!(!tree.swap_leaves(&key("a"), &key("missing")));

        // Replace leaf (both fresh key and colliding key).
        assert!(tree.replace_leaf(&key("b"), key("b2")));
        assert_eq!(tree.leaves(), vec![key("a"), key("b2"), key("c"), key("d")]);
        assert!(tree.replace_leaf(&key("b2"), key("c")));
        assert_eq!(tree.leaves(), vec![key("a"), key("c"), key("d")]);

        // Reconcile drops removed keys, appends missing keys, clamps ratios.
        let reconciled = tree
            .reconcile(&[key("c"), key("d"), key("e"), key("c")])
            .unwrap();
        assert_eq!(reconciled.leaves(), vec![key("c"), key("d"), key("e")]);

        // Removing all leaves collapses to None.
        let only_one = reconciled
            .remove_leaf(&key("c"))
            .unwrap()
            .remove_leaf(&key("d"))
            .unwrap();
        assert_eq!(only_one, SplitNode::leaf(key("e")));
        assert_eq!(only_one.remove_leaf(&key("e")), None);
    }

    #[test]
    fn from_threads_modes_and_auto_grid_dims() {
        assert_eq!(auto_grid_dims(0, 1200.0, 360.0), (0, 0));
        assert_eq!(auto_grid_dims(1, 1200.0, 360.0), (1, 1));
        assert_eq!(auto_grid_dims(2, 1200.0, 360.0), (2, 1));
        assert_eq!(auto_grid_dims(3, 1200.0, 360.0), (2, 2));
        assert_eq!(auto_grid_dims(4, 1200.0, 360.0), (2, 2));
        assert_eq!(auto_grid_dims(5, 1200.0, 360.0), (3, 2));
        assert_eq!(auto_grid_dims(6, 1200.0, 360.0), (3, 2));
        assert_eq!(auto_grid_dims(7, 1200.0, 360.0), (3, 3));
        assert_eq!(auto_grid_dims(9, 1200.0, 360.0), (3, 3));
        assert_eq!(auto_grid_dims(10, 1400.0, 320.0), (4, 3));
        assert_eq!(auto_grid_dims(10, 1200.0, 320.0), (3, 4));
        assert_eq!(auto_grid_dims(4, 600.0, 360.0), (1, 4));
        assert_eq!(auto_grid_dims(4, f32::NAN, 360.0), (2, 2));

        let vertical = SplitNode::from_threads(
            GridLayoutMode::Vertical,
            &[key("1"), key("2"), key("3")],
        )
        .unwrap();
        assert_eq!(vertical.min_cols(), 1);
        assert_eq!(vertical.min_rows(), 3);

        let seven: Vec<ThreadKey> = (1..=7).map(|i| key(&i.to_string())).collect();
        let horiz = SplitNode::from_threads(GridLayoutMode::Horizontal, &seven).unwrap();
        assert_eq!(horiz.min_cols(), 7);
        assert_eq!(horiz.min_rows(), 1);
        assert_eq!(horiz.leaves(), seven);

        let auto = SplitNode::from_threads(GridLayoutMode::AutoGrid, &seven).unwrap();
        assert_eq!(auto.min_cols(), 3);
        assert_eq!(auto.min_rows(), 3);
        assert_eq!(auto.leaves(), seven);
    }
}
