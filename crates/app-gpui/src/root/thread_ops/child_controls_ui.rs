use super::refresh::ThreadJob;
use super::text_input::{self, InputField};
use super::{
    AgentClient, ApprovalDecision, ApprovalKind, ApprovalRequest, Focus, LivePanel, RootView,
    RowStatus, Session, SessionStatus, ThreadId, ThreadKey, TurnItem, collect_input_answer,
};
use crate::{
    live::provider_label,
    theme::{self, Theme},
    ui::{self, ButtonVariant},
};
use gpui::{AnyElement, ClickEvent, Context, Div, Stateful, div, prelude::*, px, rgb};
use hisyocode_core::agent::PromptPart;
use std::{
    cmp::Reverse,
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::Arc,
};

mod approval;
mod queue_stop;
mod view;

#[derive(Default)]
pub(in crate::root) struct ChildControlsUi {
    expanded_parents: BTreeMap<ThreadKey, bool>,
    followup_target: Option<ChildFollowUpTarget>,
    pub(in crate::root) followup_draft: String,
    failed_followup_drafts: BTreeMap<ThreadKey, String>,
    pub(in crate::root) answer_draft: String,
    returned_to_list: bool,
    active_approval: Option<(ThreadKey, String)>,
    answer_target: Option<(ThreadKey, String)>,
    remote_queue_send: Option<ChildQueueSend>,
    resumed_queue_sends: Vec<ChildQueueSend>,
    followup_sends: Vec<ChildFollowUpSend>,
    followup_revision: u64,
    delegation_native_ids: BTreeMap<String, String>,
    pending_remote_stops: BTreeMap<(String, String), PendingRemoteStop>,
}

const CHILD_STOP_DEFERRED: &str = "接続先 PC が未接続のため一部の子スレッドは再接続時に停止します";

struct PendingRemoteStop {
    parent: ThreadKey,
    job: Option<ThreadJob<bool>>,
    last_attempt: Option<u64>,
}

fn remote_stop_job(client: crate::remote::RemoteAgent, id: ThreadId) -> Result<ThreadJob<bool>, String> {
    ThreadJob::spawn("delegate.stop_child", move || {
        let started = std::time::Instant::now();
        let result = client.stop_delegated_child(&id);
        let outcome = match &result {
            Ok(true) => "accepted",
            Ok(false) => "disconnected",
            Err(_) => "failed",
        };
        hisyocode_core::dlog::kv("delegate.stop_child", &[
            ("child", &id.0), ("outcome", outcome),
            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
        ]);
        result
    })
}

struct ChildQueueSend {
    item: super::QueueItem,
    source: Option<crate::remote::RemoteThread>,
    parent: ThreadKey,
    requested_from: Option<ThreadKey>,
    job: ThreadJob<super::QueueDelivery>,
}

struct ChildFollowUpSend {
    target: ChildFollowUpTarget,
    draft: String,
    revision: u64,
    job: ThreadJob<()>,
}

fn poll_child_job<T>(job: &ThreadJob<T>) -> Option<Result<T, String>> {
    match job.0.try_recv() {
        Ok(result) => Some(result),
        Err(std::sync::mpsc::TryRecvError::Empty) => None,
        Err(std::sync::mpsc::TryRecvError::Disconnected) => Some(Err("送信結果を受け取れません".into())),
    }
}

#[derive(Clone, PartialEq, Eq)]
struct ChildTarget {
    remote_id: Option<String>,
    key: ThreadKey,
    thread: ThreadId,
}

#[derive(Clone)]
struct ChildFollowUpTarget {
    parent: ThreadKey,
    child: ChildTarget,
    title: String,
}

struct Child<'a> {
    target: ChildTarget,
    session: Option<&'a Session>,
    parent_thread: ThreadId,
    title: &'a str,
    provider: &'a str,
    location_label: Option<std::borrow::Cow<'a, str>>,
    cross_pc: bool,
    status: RowStatus,
    live_status: Option<SessionStatus>,
    updated_at: u64,
    approvals: Vec<&'a ApprovalRequest>,
}

impl Child<'_> {
    fn live(&self) -> bool {
        self.live_status.is_some_and(|status| !status.is_exited())
    }

    fn running(&self) -> bool {
        self.status == RowStatus::Running
    }

    fn needs_review(&self) -> bool {
        !self.approvals.is_empty()
    }
}

fn descendants<K: Clone + Ord>(parent: K, edges: &BTreeMap<K, BTreeSet<K>>) -> Vec<(K, K)> {
    let mut visited = BTreeSet::from([parent.clone()]);
    let mut queue = VecDeque::from([parent]);
    let mut children = Vec::new();
    while let Some(key) = queue.pop_front() {
        for child in edges.get(&key).into_iter().flatten() {
            if visited.insert(child.clone()) {
                queue.push_back(child.clone());
                children.push((key.clone(), child.clone()));
            }
        }
    }
    children
}

fn latest_activity(session: &Session) -> Option<String> {
    session
        .turns
        .iter()
        .rev()
        .flat_map(|turn| turn.items.iter().rev())
        .find_map(|item| {
            let line = match item {
                TurnItem::UserMessage { text }
                | TurnItem::AssistantMessage { text }
                | TurnItem::Notice { text }
                | TurnItem::Error { message: text, .. } => text,
                TurnItem::Command { command, .. } => command,
                TurnItem::FileChange { path, .. } => return Some(path.display().to_string()),
                TurnItem::McpCall { tool, .. } | TurnItem::OtherTool { name: tool } => tool,
                _ => return None,
            };
            line.lines()
                .find(|line| !line.trim().is_empty())
                .map(|line| RootView::one_line(line, 120))
        })
}

pub(in crate::root) fn saved_delegation_native_ids(
    home: &std::path::Path,
    links: &[hisyocode_core::agent::delegate::RemoteDelegation],
) -> BTreeMap<String, String> {
    let ids: BTreeSet<_> = links.iter().flat_map(|link| [
        link.parent_remote.is_none().then_some(&link.parent_thread),
        link.child_remote.is_none().then_some(&link.child_thread),
    ].into_iter().flatten()).map(|thread| &thread.0).collect();
    ids.into_iter().filter_map(|thread| {
        hisyocode_core::event_replay::native_session_id(home, thread).map(|id| (thread.clone(), id))
    }).collect()
}

impl RootView {
    fn child_parent_key(&self) -> Option<ThreadKey> {
        if self.displaying_hermes() {
            return None;
        }
        self.displayed_key()
    }

    fn children(&self) -> Vec<Child<'_>> {
        let Some(parent) = self.child_parent_key() else {
            return Vec::new();
        };
        let mut children = self.children_of(parent, self.selected_remote());
        children.sort_by_key(|child| (!child.needs_review(), !child.running(), Reverse(child.updated_at)));
        children
    }

    fn children_of<'a>(
        &'a self,
        parent: ThreadKey,
        remote: Option<(&'a crate::remote::RemotePanel, &ThreadId)>,
    ) -> Vec<Child<'a>> {
        let mut children = self.same_pc_children(parent.clone(), remote);
        if !self.remote_delegations.is_empty() {
            let mut seen = BTreeSet::from([parent.clone()]);
            children.retain(|child| seen.insert(child.target.key.clone()));
            let mut by_parent = BTreeMap::<_, Vec<_>>::new();
            for link in &self.remote_delegations {
                let parent_key = if link.parent_remote.is_none() {
                    self.thread_anchor(&self.local_delegation_key(&link.parent_key, &link.parent_thread))
                } else {
                    link.parent_key.clone()
                };
                if !self.child_deleted(&link.parent_key) && !self.child_deleted(&parent_key) {
                    by_parent.entry(parent_key).or_default().push(link);
                }
            }
            let mut pending = VecDeque::from([self.thread_anchor(&parent)]);
            pending.extend(children.iter().map(|child| child.target.key.clone()));
            while let Some(parent) = pending.pop_front() {
                for link in by_parent.remove(&parent).into_iter().flatten() {
                    if self.child_deleted(&link.child_key) {
                        continue;
                    }
                    let child_key = if link.child_remote.is_none() {
                        self.local_delegation_key(&link.child_key, &link.child_thread)
                    } else {
                        link.child_key.clone()
                    };
                    if self.child_deleted(&child_key) || !seen.insert(child_key.clone())
                    {
                        continue;
                    }
                    let remote = link.child_remote.as_ref().and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id));
                    let child = self.cross_pc_child(link, remote, child_key.clone());
                    pending.push_back(child.target.key.clone());
                    children.push(child);
                    if link.child_remote.is_none() || remote.is_some() {
                        for child in self.same_pc_children(child_key, remote.map(|panel| (panel, &link.child_thread))) {
                            if seen.insert(child.target.key.clone()) {
                                pending.push_back(child.target.key.clone());
                                children.push(child);
                            }
                        }
                    }
                }
            }
        }
        children
    }

    pub(in crate::root) fn local_delegation_key(&self, saved: &ThreadKey, thread: &ThreadId) -> ThreadKey {
        self.local_delegation_native_key(saved, thread)
            .filter(|key| self.sidebar_session(key).is_some() || self.child_deleted(key))
            .unwrap_or_else(|| saved.clone())
    }

    fn local_delegation_native_key(&self, saved: &ThreadKey, thread: &ThreadId) -> Option<ThreadKey> {
        let (agent, _) = saved.0.split_once('/')?;
        let native = self.live.thread_info(&thread.0).and_then(|info| info.native_session_id.as_deref())
            .or_else(|| self.child_controls.delegation_native_ids.get(&thread.0).map(String::as_str))?;
        Some(ThreadKey(format!("{agent}/{native}")))
    }

    pub(in crate::root) fn load_delegation_links(&mut self, links: Vec<hisyocode_core::agent::delegate::RemoteDelegation>, native_ids: BTreeMap<String, String>) {
        self.remote_delegations = links;
        self.child_controls.delegation_native_ids = native_ids;
    }

    pub(in crate::root) fn restore_work_split_delegation(&mut self, link: hisyocode_core::agent::delegate::RemoteDelegation, native_ids: BTreeMap<String, String>) {
        if !self.remote_delegations.iter().any(|existing| existing.child_key == link.child_key) {
            self.remote_delegations.push(link);
        }
        self.child_controls.delegation_native_ids.extend(native_ids);
    }

    pub(in crate::root) fn remember_live_delegation_ids(&mut self) {
        for link in &self.remote_delegations {
            for thread in [
                link.parent_remote.is_none().then_some(&link.parent_thread),
                link.child_remote.is_none().then_some(&link.child_thread),
            ].into_iter().flatten() {
                if let Some(native) = self.live.thread_info(&thread.0).and_then(|info| info.native_session_id.as_ref()) {
                    self.child_controls.delegation_native_ids.insert(thread.0.clone(), native.clone());
                }
            }
        }
    }

    fn cross_pc_parent_key(&self, target: &ChildTarget) -> Option<ThreadKey> {
        self.remote_delegations.iter()
            .find(|link| link.child_thread == target.thread && link.child_remote == target.remote_id)
            .map(|link| if link.parent_remote.is_none() {
                self.local_delegation_key(&link.parent_key, &link.parent_thread)
            } else {
                link.parent_key.clone()
            })
    }

    fn child_deleted(&self, key: &ThreadKey) -> bool {
        hisyocode_core::threads::is_deleted(self.sidebar.store.threads.get(key))
    }

    fn cross_pc_child<'a>(
        &'a self,
        link: &'a hisyocode_core::agent::delegate::RemoteDelegation,
        remote: Option<&'a crate::remote::RemotePanel>,
        key: ThreadKey,
    ) -> Child<'a> {
        let thread = &link.child_thread;
        let local = link.child_remote.is_none();
        let (session, info, live_status, pending) = if let Some(panel) = remote {
            let info = panel.panel.thread_info(&thread.0);
            (panel.session(thread), info, info.filter(|_| panel.connected()).map(|info| info.status), panel.panel.pending.as_slice())
        } else if local {
            let session = self.sidebar_session(&key);
            let info = self.live.thread_info(&thread.0);
            let status = self.live.supervisor_handle().and_then(|supervisor| supervisor.status(thread))
                .or_else(|| info.map(|info| info.status));
            (session, info, status, self.live.pending.as_slice())
        } else {
            (None, None, None, &[][..])
        };
        let target = ChildTarget {
            remote_id: link.child_remote.clone(), key, thread: thread.clone(),
        };
        let approval_key = Self::child_approval_key(&target);
        let approvals = pending.iter().filter_map(|(owner, request)| {
            (owner == thread && !self.approval_hidden(&approval_key, &request.id)).then_some(request)
        }).collect();
        let status = if let Some(panel) = remote {
            panel.thread_status(thread)
        } else if let Some(session) = session {
            self.local_row_status(session)
        } else {
            match live_status {
                Some(SessionStatus::Running) => RowStatus::Running,
                _ => RowStatus::Completed,
            }
        };
        Child {
            target, session, parent_thread: link.parent_thread.clone(),
            title: session.map(|session| self.presented_title(session))
                .or_else(|| info.and_then(|info| info.prompt_title.as_deref())).unwrap_or("子スレッド"),
            provider: &link.provider.0, location_label: Some(link.launch_label(self.fill.prefs.language)), cross_pc: true,
            status, live_status, updated_at: session.and_then(|session| session.updated_at).unwrap_or(link.created_at),
            approvals,
        }
    }

    pub(in crate::root) fn has_working_children(&self, parent: &ThreadKey) -> bool {
        let busy = |status| matches!(status,
            RowStatus::Running | RowStatus::Attention(super::session_list::AttentionReason::Pending { .. }));
        let listed_busy = |session: &Session| busy(super::session_list::row_status(session));
        self.children_of(parent.clone(), None).iter().any(|child| {
            let listed = self.list.index_of(&child.target.key).and_then(|index| self.list.sessions.get(index));
            child.target.remote_id.as_ref().is_some_and(|id| self.remotes.iter()
                .find(|panel| &panel.remote.id == id).is_some_and(|panel| !panel.connected()))
                || listed.is_some_and(listed_busy) || child.session.is_some_and(listed_busy)
                || busy(child.status) || !child.approvals.is_empty()
                || matches!(child.live_status, Some(SessionStatus::Running | SessionStatus::WaitingApproval))
        })
    }

    fn same_pc_children<'a>(
        &'a self,
        parent: ThreadKey,
        remote: Option<(&'a crate::remote::RemotePanel, &ThreadId)>,
    ) -> Vec<Child<'a>> {
        if let Some((remote, thread)) = remote {
            let native = remote.panel.threads.iter().find(|info| &info.thread_id == thread)
                .and_then(|info| info.native_session_id.as_deref());
            let session = remote.session(thread);
            if !remote
                .panel
                .threads
                .iter()
                .any(|info| info.delegated && info.parent.as_ref().is_some_and(|parent| {
                    parent == thread || Some(parent.0.as_str()) == native
                        || session.is_some_and(|session| parent.0 == session.id.0)
                }))
            {
                return Vec::new();
            }
            let threads: BTreeMap<_, _> = remote
                .panel
                .threads
                .iter()
                .map(|info| (info.thread_id.0.as_str(), info))
                .collect();
            let mut aliases = BTreeMap::new();
            for (id, info) in &threads {
                if let Some(native) = &info.native_session_id {
                    aliases.insert(native.as_str(), *id);
                }
                if let Some(session) = remote.session(&info.thread_id) {
                    aliases.insert(session.id.0.as_str(), *id);
                }
            }
            let mut edges = BTreeMap::<_, BTreeSet<_>>::new();
            for (&id, info) in &threads {
                if let Some(parent) = info.parent.as_ref().filter(|_| info.delegated) {
                    let parent = if threads.contains_key(parent.0.as_str()) {
                        parent.0.as_str()
                    } else {
                        aliases.get(parent.0.as_str()).copied().unwrap_or(&parent.0)
                    };
                    edges.entry(parent).or_default().insert(id);
                }
            }
            descendants(thread.0.as_str(), &edges)
                .into_iter()
                .filter_map(|(parent, id)| {
                    let info = threads.get(id)?;
                    let thread = info.thread_id.clone();
                    let session = remote.session(&thread);
                    let key = remote.key(&thread);
                    if hisyocode_core::threads::is_deleted(self.sidebar.store.threads.get(&key)) {
                        return None;
                    }
                    let approvals = remote
                        .panel
                        .pending
                        .iter()
                        .filter_map(|(owner, request)| {
                            (owner == &thread && !self.approval_hidden(&key, &request.id))
                                .then_some(request)
                        })
                        .collect();
                    let location_label = match self.remote_launch_route(&key) {
                        Some(route) => format!("{} · {}", remote.remote.name, route.display(self.fill.prefs.language)).into(),
                        None => remote.remote.name.as_str().into(),
                    };
                    Some(Child {
                        target: ChildTarget {
                            remote_id: Some(remote.remote.id.clone()),
                            key,
                            thread: thread.clone(),
                        },
                        parent_thread: ThreadId(parent.to_owned()),
                        title: session
                            .map(|session| self.presented_title(session))
                            .or(info.prompt_title.as_deref())
                            .unwrap_or("子スレッド"),
                        provider: &info.provider.0,
                        location_label: Some(location_label),
                        cross_pc: false,
                        status: remote.thread_status(&thread),
                        live_status: remote.connected().then_some(info.status),
                        updated_at: session
                            .and_then(|session| session.updated_at)
                            .unwrap_or(info.started_at_ms),
                        session,
                        approvals,
                    })
                })
                .collect::<Vec<_>>()
        } else {
            if !self.has_local_child_link(&parent) {
                return Vec::new();
            }
            let store = &self.sidebar.store;
            let supervisor = self.live.supervisor_handle();
            let switches = &self.provider_switch.store;
            let hidden = switches.hidden_segments();
            let sessions: BTreeMap<_, _> = self
                .list
                .sessions
                .iter()
                .map(|session| (ThreadKey::of(session), session))
                .collect();
            let mut aliases = BTreeMap::new();
            for (key, session) in &sessions {
                aliases.insert(session.id.0.as_str(), key);
                if let Some(info) = self.live.thread_info(&session.id.0) {
                    aliases.insert(info.thread_id.0.as_str(), key);
                    if let Some(native) = &info.native_session_id {
                        aliases.insert(native.as_str(), key);
                    }
                }
            }
            let linked_key = |id: &str| {
                let raw = ThreadKey(id.to_owned());
                if sessions.contains_key(&raw) {
                    raw
                } else {
                    aliases.get(id).map_or(raw, |key| (*key).clone())
                }
            };
            let mut edges = BTreeMap::<_, BTreeSet<_>>::new();
            let mut link = |parent: &ThreadKey, child: &ThreadKey| {
                let parent = switches.resolve_anchor(parent);
                let Some(session) = sessions.get(child) else {
                    return;
                };
                let info = self.live.thread_info(self.active_switch_thread_id(session));
                let meta = store.threads.get(child);
                let exited = info.is_none_or(|info| {
                    supervisor
                        .as_ref()
                        .and_then(|supervisor| supervisor.status(&info.thread_id))
                        .unwrap_or(info.status)
                        .is_exited()
                });
                let delegated_child = if exited {
                    meta.and_then(|meta| meta.parent.as_ref()).is_none()
                        && info.is_none_or(|info| info.delegated || info.parent.is_none())
                } else {
                    info.is_some_and(|info| info.delegated)
                };
                if delegated_child && sessions.contains_key(&parent) && !hidden.contains(child) {
                    edges.entry(parent).or_default().insert(child.clone());
                }
            };
            for (key, session) in &sessions {
                let info = self.live.thread_info(self.active_switch_thread_id(session));
                if let Some(parent) = info
                    .and_then(|info| info.parent.as_ref())
                    .map(|parent| parent.0.as_str())
                    .or_else(|| session.parent.as_ref().map(|parent| parent.0.as_str()))
                {
                    link(&linked_key(parent), key);
                }
                let history = self
                    .list
                    .selected_session()
                    .filter(|selected| selected.id == session.id && selected.agent == session.agent)
                    .unwrap_or(session);
                for item in history.turns.iter().flat_map(|turn| &turn.items) {
                    if let TurnItem::Subagent { child } = item {
                        link(key, &linked_key(&child.0));
                    }
                }
            }
            descendants(parent, &edges)
                .into_iter()
                .filter(|(_, key)| !hisyocode_core::threads::is_deleted(store.threads.get(key)))
                .filter_map(|(parent, key)| {
                    let session = *sessions.get(&key)?;
                    let parent_session = sessions.get(&parent)?;
                    let parent_id = self.active_switch_thread_id(parent_session);
                    let parent_thread = self.live.thread_info(parent_id).map_or_else(
                        || ThreadId(parent_id.to_owned()),
                        |info| info.thread_id.clone(),
                    );
                    let active = self.active_switch_session(session);
                    let info = self.live.thread_info(self.active_switch_thread_id(session));
                    let thread = info.map_or_else(
                        || ThreadId(active.id.0.clone()),
                        |info| info.thread_id.clone(),
                    );
                    let approvals = self
                        .live
                        .pending
                        .iter()
                        .filter_map(|(owner, request)| {
                            (owner == &thread
                                && !self.approval_hidden(&ThreadKey(owner.0.clone()), &request.id))
                            .then_some(request)
                        })
                        .collect();
                    let live_status = supervisor
                        .as_ref()
                        .and_then(|supervisor| supervisor.status(&thread))
                        .or_else(|| info.map(|info| info.status));
                    Some(Child {
                        parent_thread,
                        title: self.presented_title(session),
                        provider: active.agent.runtime_name(),
                        location_label: None,
                        cross_pc: false,
                        status: self.local_row_status(session),
                        live_status,
                        updated_at: active.updated_at.or(active.started_at).unwrap_or_default(),
                        session: Some(active),
                        approvals,
                        target: ChildTarget {
                            remote_id: None,
                            key,
                            thread,
                        },
                    })
                })
                .collect()
        }
    }

    fn has_local_child_link(&self, parent: &ThreadKey) -> bool {
        let segments = self.provider_switch.store.chains.get(parent)
            .into_iter().flat_map(|chain| &chain.segments);
        let keys = std::iter::once(parent).chain(segments.map(|segment| &segment.key));
        let mut parent_ids = Vec::new();
        for key in keys {
            parent_ids.push(key.0.as_str());
            if let Some((_, id)) = key.0.split_once('/') {
                parent_ids.push(id);
                if let Some(info) = self.live.thread_info(id) {
                    parent_ids.push(&info.thread_id.0);
                    parent_ids.extend(info.native_session_id.as_deref());
                }
            }
        }
        let has_subagent = |session: &Session| {
            session.turns.iter().flat_map(|turn| &turn.items)
                .any(|item| matches!(item, TurnItem::Subagent { .. }))
        };
        self.live.threads.iter().any(|info| {
            info.delegated && info.parent.as_ref()
                .is_some_and(|parent| parent_ids.contains(&parent.0.as_str()))
        }) || self.list.selected_session().is_some_and(has_subagent)
            || self.list.sessions.iter().any(|session| {
                if parent_ids.contains(&session.id.0.as_str()) {
                    has_subagent(session)
                } else {
                    session.parent.as_ref().is_some_and(|parent| parent_ids.contains(&parent.0.as_str()))
                }
            })
    }

    fn child_client(&self, target: &ChildTarget) -> Result<Arc<dyn AgentClient>, String> {
        match &target.remote_id {
            Some(id) => self
                .remotes
                .iter()
                .find(|remote| &remote.remote.id == id)
                .map(|remote| Arc::new(remote.agent()) as Arc<dyn AgentClient>)
                .ok_or_else(|| "接続先が見つかりません".into()),
            None => Ok(self.live.client()),
        }
    }

    fn open_child(&mut self, target: &ChildTarget) {
        if let Some(remote) = &target.remote_id {
            self.select_remote(remote.clone(), target.thread.clone());
        } else {
            self.select_key(&target.key);
        }
    }

    fn children_expanded(&self, parent: &ThreadKey, children: &[Child<'_>]) -> bool {
        self.child_controls
            .expanded_parents
            .get(parent)
            .copied()
            .unwrap_or_else(|| {
                children
                    .iter()
                    .any(|child| child.running() || child.needs_review()
                        || self.queue.threads.get(&child.target.key).is_some_and(|queue| !queue.items.is_empty()))
            })
    }

    pub(in crate::root) fn toggle_child_controls(&mut self) -> Result<(), String> {
        let parent = self.child_parent_key().ok_or("子スレッドはありません")?;
        let children = self.children();
        if children.is_empty() {
            return Err("子スレッドはありません".into());
        }
        let expanded = !self.children_expanded(&parent, &children);
        self.child_controls
            .expanded_parents
            .insert(parent, expanded);
        if !expanded {
            self.close_child_followup();
        }
        Ok(())
    }

    pub(in crate::root) fn reset_child_controls_input(&mut self) {
        if matches!(self.focus, Focus::ChildFollowUp | Focus::ChildApprovalAnswer)
            || self.child_input_returned_to_list()
        {
            self.focus_composer();
        }
        self.child_controls.returned_to_list = false;
        self.close_child_followup();
        self.child_controls.active_approval = None;
        self.child_controls.answer_target = None;
        self.clear_child_answer();
    }

    fn close_child_followup(&mut self) {
        self.child_controls.followup_target = None;
        self.child_controls.followup_draft.clear();
        self.child_controls.followup_revision += 1;
        self.reset_child_text_input(InputField::ChildFollowUp);
        if self.focus == Focus::ChildFollowUp {
            self.focus_composer();
        }
    }

    fn clear_child_answer(&mut self) {
        self.child_controls.answer_draft.clear();
        self.reset_child_text_input(InputField::ChildApprovalAnswer);
    }

    pub(in crate::root) fn child_followup_open(&self) -> bool {
        self.child_controls
            .followup_target
            .as_ref()
            .is_some_and(|target| self.child_parent_key().as_ref() == Some(&target.parent))
    }

}

#[cfg(test)]
mod tests;
