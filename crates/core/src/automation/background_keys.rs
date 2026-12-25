//! 常駐サーバーを別の PC として扱っていた間に保存された鍵の移行。

use std::{
    collections::{BTreeMap, BTreeSet},
    path::Path,
};

use crate::{
    agent::delegate,
    agent_projects, queue::drafts, event_replay, events,
    text::links::BACKGROUND_REMOTE_ID,
    providers::multimodel::FanoutStore,
    queue::pending::{PendingOp, PendingQueue},
    session::plan_doc, providers::provider_switch,
    queue::QueueStore,
    automation::schedule,
    threads::{MetaStore, ThreadKey, ThreadMeta},
    ui_prefs::ThreadReads,
    usage::usage_history::LimitCache,
    project::work_split,
    project::workspaces::Workspaces,
};

const PREFIX: &str = "@local-background:";

type Replacements = BTreeMap<ThreadKey, Option<ThreadKey>>;

enum Keys<'a> {
    Collect(&'a mut BTreeSet<ThreadKey>),
    Replace(&'a Replacements),
}

impl Keys<'_> {
    // Some(None) deletes a reference. None leaves it in place.
    fn replacement(&mut self, key: &ThreadKey) -> Option<Option<ThreadKey>> {
        match self {
            Self::Collect(keys) => {
                keys.insert(key.clone());
                None
            }
            Self::Replace(replacements) => replacements.get(key).cloned(),
        }
    }

    fn applying(&self) -> bool {
        matches!(self, Self::Replace(_))
    }

    fn optional(&mut self, key: &mut Option<ThreadKey>) -> bool {
        if let Some(next) = key.as_ref().and_then(|key| self.replacement(key)) {
            *key = next;
            return true;
        }
        false
    }

    // Returns false when a record requiring this reference must be removed.
    fn required(&mut self, key: &mut ThreadKey, changed: &mut bool) -> bool {
        match self.replacement(key) {
            None => true,
            Some(next) => {
                *changed = true;
                if let Some(next) = next {
                    *key = next;
                    true
                } else {
                    false
                }
            }
        }
    }

    fn map<V>(
        &mut self,
        map: &mut BTreeMap<ThreadKey, V>,
        mut merge: impl FnMut(&mut V, V),
    ) -> bool {
        let updates: Vec<_> = map
            .keys()
            .filter_map(|key| self.replacement(key).map(|next| (key.clone(), next)))
            .collect();
        let changed = !updates.is_empty();
        for (old, next) in updates {
            let value = map.remove(&old).expect("original key");
            if let Some(next) = next {
                match map.entry(next) {
                    std::collections::btree_map::Entry::Occupied(mut target) => {
                        merge(target.get_mut(), value)
                    }
                    std::collections::btree_map::Entry::Vacant(target) => {
                        target.insert(value);
                    }
                }
            }
        }
        changed
    }
}

/// Call before loading the desktop startup state, once the old writers are gone.
pub fn migrate(home: &Path) -> Result<(), String> {
    let mut discovered = BTreeSet::new();
    visit_stores(home, &mut Keys::Collect(&mut discovered))?;
    let mut normal_by_id = BTreeMap::<&str, BTreeSet<&ThreadKey>>::new();
    for key in &discovered {
        if !key.0.starts_with('@') {
            if let Some((_, id)) = key.0.split_once('/') {
                normal_by_id.entry(id).or_default().insert(key);
            }
        }
    }
    let mut aliases: BTreeSet<_> = discovered
        .iter()
        .filter(|key| key.0.starts_with(PREFIX))
        .cloned()
        .collect();
    aliases.extend(plan_doc::discover_aliases(
        home,
        normal_by_id.keys().map(|id| (*id).to_owned()),
        PREFIX,
    )?);
    let mut replacements = Replacements::new();
    for key in aliases {
        let id = key.0.strip_prefix(PREFIX).expect("background key");
        let next = if let Some(meta) = event_replay::load_meta(home, id) {
            Some(ThreadKey::for_runtime(&meta.agent, id))
        } else if event_replay::meta_path(home, id)?
            .try_exists()
            .map_err(|error| error.to_string())?
        {
            return Err(format!("Could not read thread metadata for {id}"));
        } else if events::has_records(home, id)? {
            let candidates = normal_by_id.get(id).filter(|set| set.len() == 1);
            let Some(next) = candidates.and_then(|set| set.first()) else {
                crate::dlog::kv(
                    "background_keys.unresolved",
                    &[("thread", id), ("warning", "provider unknown")],
                );
                continue;
            };
            Some((**next).clone())
        } else {
            None
        };
        replacements.insert(key, next);
    }

    // Plan filenames cannot recover the key. Keep every discovery source
    // intact until all plans have been processed.
    for (old, next) in &replacements {
        plan_doc::migrate_key(home, old, next.as_ref())?;
    }
    visit_stores(home, &mut Keys::Replace(&replacements))
}

fn merge_meta(target: &mut ThreadMeta, old: ThreadMeta) {
    let default = ThreadMeta::default();
    macro_rules! fill {
        ($($field:ident),+ $(,)?) => {$(
            if target.$field == default.$field {
                target.$field = old.$field;
            }
        )+};
    }
    fill!(
        permission_mode,
        model_override,
        effort,
        service_tier,
        ultracode,
        title,
        generated_title,
        pin,
        side_session,
        order,
        parent,
        launched_by,
        links,
        unlinked,
        kept_at,
        closed_pr_handled,
        merged_pr_handled,
        labels,
    );
}

fn visit_stores(home: &Path, keys: &mut Keys<'_>) -> Result<(), String> {
    let mut reads = ThreadReads::load(home);
    if keys.map(&mut reads.0, |target, old| target.merge_alias(old)) {
        reads.save(home)?;
    }

    let mut workspaces = Workspaces::load(home)?;
    let mut changed = keys.map(&mut workspaces.threads, |_, _| {});
    workspaces.muted_threads = workspaces
        .muted_threads
        .into_iter()
        .filter_map(|mut key| keys.required(&mut key, &mut changed).then_some(key))
        .collect();
    if keys.applying() {
        for workspace in &mut workspaces.workspaces {
            changed |= clear_remote(&mut workspace.remote);
        }
    }
    if changed {
        workspaces.save(home)?;
    }

    let mut rewrite_queue = |queue: &mut QueueStore| {
        let mut changed = keys.map(&mut queue.threads, |target, old| {
            target.held |= old.held;
            let ids: BTreeSet<_> = target.items.iter().map(|item| item.id.clone()).collect();
            target
                .items
                .extend(old.items.into_iter().filter(|item| !ids.contains(&item.id)));
        });
        for thread in queue.threads.values_mut() {
            thread
                .items
                .retain_mut(|item| keys.required(&mut item.thread, &mut changed));
        }
        changed |= keys.map(&mut queue.auto_resume, |_, _| {});
        changed
    };
    if rewrite_queue(&mut QueueStore::load(home)?) {
        QueueStore::update(home, |queue| {
            rewrite_queue(queue);
            Ok(())
        })?;
    }

    let mut drafts = drafts::load_drafts(home);
    let updates: Vec<_> = drafts
        .keys()
        .filter_map(|slot| {
            let key = ThreadKey(slot.strip_prefix("thread:")?.to_owned());
            keys.replacement(&key).map(|next| (slot.clone(), next))
        })
        .collect();
    if !updates.is_empty() {
        for (slot, next) in updates {
            let old = drafts.remove(&slot).expect("original slot");
            if let Some(next) = next {
                let target = drafts.entry(format!("thread:{}", next.0)).or_default();
                if target.text.is_empty() {
                    target.text = old.text;
                }
                if target.attachments.is_empty() {
                    target.attachments = old.attachments;
                }
            }
        }
        drafts::save_drafts(home, &drafts)?;
    }

    let mut switches = provider_switch::load(home);
    let mut changed = false;
    switches
        .chains
        .retain(|_, chain| keys.required(&mut chain.anchor, &mut changed));
    for chain in switches.chains.values_mut() {
        chain
            .segments
            .retain_mut(|segment| keys.required(&mut segment.key, &mut changed));
    }
    changed |= keys.map(&mut switches.chains, |target, old| {
        if target.segments.is_empty() {
            target.segments = old.segments;
        }
        if target.pending.is_none() {
            target.pending = old.pending;
        }
    });
    if changed {
        provider_switch::save(home, &switches)?;
    }

    let mut pending = PendingQueue::load(home)?;
    let mut changed = false;
    pending.items.retain_mut(|item| {
        use PendingOp::*;
        match &mut item.op {
            Pin { key }
            | Unpin { key }
            | Settle { key }
            | Unsettle { key }
            | Snooze { key, .. }
            | Wake { key }
            | Archive { key }
            | Unarchive { key }
            | Delete { key }
            | Rename { key, .. } => keys.required(key, &mut changed),
            MovePin { key, target, .. } => {
                let keep = keys.required(key, &mut changed);
                keys.required(target, &mut changed) && keep
            }
            SetPins { keys: ordered } | SetOrders { keys: ordered } => {
                let mut updated = false;
                ordered.retain_mut(|key| keys.required(key, &mut updated));
                if updated {
                    let mut seen = BTreeSet::new();
                    ordered.retain(|key| seen.insert(key.clone()));
                    changed = true;
                }
                !updated || !ordered.is_empty()
            }
        }
    });
    if changed {
        pending.save(home)?;
    }

    visit_projects(home, keys)?;
    let fanout_path = FanoutStore::path(home);
    let mut fanout = FanoutStore::load(&fanout_path)?;
    let mut changed = false;
    for entry in fanout
        .groups
        .iter_mut()
        .flat_map(|group| &mut group.entries)
    {
        let rekeyed = keys.optional(&mut entry.key);
        changed |= rekeyed;
        if rekeyed {
            clear_remote(&mut entry.remote);
            entry.launch_route = None;
        }
    }
    if changed {
        fanout.save_atomic(&fanout_path)?;
    }

    schedule::visit_thread_references(home, |key| keys.replacement(key))?;
    visit_delegations(home, keys)?;
    visit_work_splits(home, keys)?;

    if keys.applying() {
        let mut limits = LimitCache::load(home);
        if let Some(old) = limits.remotes.remove(BACKGROUND_REMOTE_ID) {
            for limit in old {
                limits.merge(
                    None,
                    &limit.location,
                    limit.provider.as_str(),
                    limit.account.as_deref(),
                    &limit.state,
                );
            }
            limits.save(home)?;
        }
    }

    // Keep the metadata keys available until the rest of the stores are saved.
    let mut meta = MetaStore::load(home)?;
    if rewrite_meta(&mut meta, keys) {
        MetaStore::edit_saved(home, |current| ((), rewrite_meta(current, keys)))?;
    }
    Ok(())
}

fn clear_remote(remote: &mut Option<String>) -> bool {
    if remote.as_deref() == Some(BACKGROUND_REMOTE_ID) {
        *remote = None;
        return true;
    }
    false
}

fn rewrite_meta(meta: &mut MetaStore, keys: &mut Keys<'_>) -> bool {
    let mut changed = false;
    for (key, item) in &mut meta.threads {
        changed |= keys.optional(&mut item.parent);
        changed |= keys.optional(&mut item.launched_by);
        if matches!(keys, Keys::Replace(replacements) if replacements.contains_key(key)) {
            item.launch_route = None;
        }
    }
    changed | keys.map(&mut meta.threads, merge_meta)
}

fn visit_projects(home: &Path, keys: &mut Keys<'_>) -> Result<(), String> {
    let mut members = agent_projects::members(home)?;
    let merge = |target: &mut agent_projects::Member, old: agent_projects::Member| {
        if target.project.is_none() {
            target.project = old.project;
            target.coordinator = old.coordinator;
        }
        if target.delivered.is_none()
            && old
                .delivered
                .as_ref()
                .is_some_and(|receipt| Some(&receipt.project) == target.project.as_ref())
        {
            target.delivered = old.delivered;
        }
    };
    if keys.map(&mut members, merge) {
        agent_projects::edit_members(home, |members| keys.map(members, merge))?;
    }
    for project in agent_projects::list(home)? {
        agent_projects::tasks::visit_coordinator(home, &project.id, |key| keys.optional(key))?;
        agent_projects::memory::visit_sources(home, &project.id, |key| keys.optional(key))?;
    }
    Ok(())
}

fn visit_delegations(home: &Path, keys: &mut Keys<'_>) -> Result<(), String> {
    let mut links = delegate::remote_delegations(home)?;
    let mut migrate = |links: &mut Vec<delegate::RemoteDelegation>| {
        let canonical: BTreeSet<_> = links
            .iter()
            .filter(|link| !link.child_key.0.starts_with(PREFIX))
            .map(|link| link.child_key.clone())
            .collect();
        let mut delivered = BTreeSet::new();
        let mut changed = false;
        links.retain_mut(|link| {
            let mut parent = false;
            let mut child = false;
            let keep_parent = keys.required(&mut link.parent_key, &mut parent);
            let keep_child = keys.required(&mut link.child_key, &mut child);
            changed |= parent || child;
            if !keep_parent || !keep_child {
                return false;
            }
            if child && canonical.contains(&link.child_key) {
                if link.delivered {
                    delivered.insert(link.child_key.clone());
                }
                return false;
            }
            if parent {
                clear_remote(&mut link.parent_remote);
            }
            if child {
                clear_remote(&mut link.child_remote);
                link.launch_route = None;
            }
            true
        });
        for link in links {
            link.delivered |= delivered.contains(&link.child_key);
        }
        changed
    };
    if migrate(&mut links) {
        delegate::edit_remote_delegations(home, migrate)?;
    }
    Ok(())
}

fn visit_work_splits(home: &Path, keys: &mut Keys<'_>) -> Result<(), String> {
    for mut plan in work_split::load_new(home, |_| false)? {
        let mut changed = false;
        // A work split requires its parent. Retire the persisted plan if the
        // parent is gone so its steps cannot be dispatched against a new thread.
        if !keys.required(&mut plan.parent, &mut changed) {
            work_split::remove_for_migration(home, &plan.id)?;
            continue;
        }
        for step in &mut plan.steps {
            changed |= keys.optional(&mut step.child);
            if keys.applying()
                && step
                    .child
                    .as_ref()
                    .is_none_or(|key| !key.0.starts_with(PREFIX))
            {
                changed |= clear_remote(&mut step.assignment.remote);
            }
        }
        if changed {
            work_split::update(home, &plan.id.clone(), |saved| {
                *saved = plan;
                Ok(())
            })?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
