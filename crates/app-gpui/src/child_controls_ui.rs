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

#[derive(Default)]
pub(super) struct ChildControlsUi {
    expanded_parents: BTreeMap<ThreadKey, bool>,
    followup_target: Option<ChildFollowUpTarget>,
    pub(super) followup_draft: String,
    failed_followup_drafts: BTreeMap<ThreadKey, String>,
    pub(super) answer_draft: String,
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

pub(super) fn saved_delegation_native_ids(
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

    pub(super) fn local_delegation_key(&self, saved: &ThreadKey, thread: &ThreadId) -> ThreadKey {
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

    pub(super) fn load_delegation_links(&mut self, links: Vec<hisyocode_core::agent::delegate::RemoteDelegation>, native_ids: BTreeMap<String, String>) {
        self.remote_delegations = links;
        self.child_controls.delegation_native_ids = native_ids;
    }

    pub(super) fn restore_work_split_delegation(&mut self, link: hisyocode_core::agent::delegate::RemoteDelegation, native_ids: BTreeMap<String, String>) {
        if !self.remote_delegations.iter().any(|existing| existing.child_key == link.child_key) {
            self.remote_delegations.push(link);
        }
        self.child_controls.delegation_native_ids.extend(native_ids);
    }

    pub(super) fn remember_live_delegation_ids(&mut self) {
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

    pub(super) fn has_working_children(&self, parent: &ThreadKey) -> bool {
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

    pub(super) fn toggle_child_controls(&mut self) -> Result<(), String> {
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

    pub(super) fn reset_child_controls_input(&mut self) {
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

    pub(super) fn child_followup_open(&self) -> bool {
        self.child_controls
            .followup_target
            .as_ref()
            .is_some_and(|target| self.child_parent_key().as_ref() == Some(&target.parent))
    }

    fn send_child_followup(&mut self) -> Result<(), String> {
        let target = self
            .child_controls
            .followup_target
            .clone()
            .filter(|target| self.child_parent_key().as_ref() == Some(&target.parent))
            .ok_or("追記する子スレッドが見つかりません")?;
        let text = self.child_controls.followup_draft.trim().to_owned();
        if text.is_empty() {
            return Err("追記する内容がありません".into());
        }
        let children = self.children();
        let child = children
            .iter()
            .find(|child| child.target.key == target.child.key)
            .ok_or("追記する子スレッドが見つかりません")?;
        let supervisor = self.live.supervisor_handle().filter(|_| child.target.remote_id.is_none());
        let thread = &child.target.thread;
        let caps = if let Some(supervisor) = &supervisor {
            supervisor.thread_capabilities(thread)
        } else {
            child.target.remote_id.as_ref().and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id)).and_then(|remote| {
                remote
                    .panel
                    .providers
                    .iter()
                    .find(|provider| provider.id.0 == child.provider)
                    .map(|provider| provider.capabilities)
            })
        };
        let busy = supervisor
            .as_ref()
            .and_then(|supervisor| supervisor.status(thread))
            .or(child.live_status)
            .is_some_and(super::queue_thread_busy);
        let can_steer = caps.is_some_and(|caps| caps.steer);
        let can_send_during_turn = caps.is_some_and(|caps| caps.mid_turn_prompt);
        if busy && !(can_steer || can_send_during_turn) {
            let key = child.target.key.clone();
            let now = self.sidebar.now_ms;
            self.enqueue_queue_prompt(key, &text, Vec::new(), now)?;
            self.close_child_followup();
            self.fill.note("実行中のためキューに入れました");
            return Ok(());
        }
        let send = self.child_prompt_sender(child, busy && can_steer)?;
        let draft = std::mem::take(&mut self.child_controls.followup_draft);
        self.close_child_followup();
        let revision = self.child_controls.followup_revision;
        match ThreadJob::spawn("thread.childFollowUp", move || {
            let _span = hisyocode_core::dlog::slow("thread.childFollowUp");
            send(&LivePanel::prompt_parts(&text, &[]))
        }) {
            Ok(job) => self.child_controls.followup_sends.push(ChildFollowUpSend {
                target, draft, revision, job,
            }),
            Err(error) => self.finish_child_followup(target, draft, revision, Err(error)),
        }
        Ok(())
    }

    fn child_prompt_sender(
        &self,
        child: &Child<'_>,
        steer: bool,
    ) -> Result<impl FnOnce(&[PromptPart]) -> Result<(), String> + use<>, String> {
        let client = self.child_client(&child.target)?;
        let thread = child.target.thread.clone();
        let remote = child.target.remote_id.as_ref().and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id)).map(|panel| panel.agent());
        let cross_pc = child.cross_pc;
        let live = child.live();
        let supervisor = client.supervisor_handle();
        let options = self.thread_turn_options(&child.target.key);
        let resume = child.session.filter(|_| remote.is_none()).map(|session| {
            (
                self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir),
                crate::session_list::session_metadata(session),
                self.session_permission(session),
                child.parent_thread.clone(),
            )
        });
        Ok(move |parts: &[PromptPart]| {
            if let Some(remote) = remote {
                return if steer {
                    remote.steer_thread(&thread, parts)
                } else if live && !cross_pc {
                    remote.send_prompt_with_options(&thread, parts, &options)
                } else {
                    remote.resume_child_and_send(&thread, parts, &options)
                };
            }
            let status = match &supervisor {
                Some(supervisor) => supervisor.status_current(&thread).map_err(|error| error.to_string())?,
                None => None,
            };
            if let Some(supervisor) = &supervisor {
                if steer && status.is_some_and(super::queue_thread_busy) {
                    return supervisor.steer_prompt(&thread, parts).map_err(|error| error.to_string());
                }
            }
            if cross_pc {
                let supervisor = supervisor.ok_or("この子スレッドは再開できません")?;
                if status.is_none() {
                    let (home, session, permission, _) = resume.ok_or("この子スレッドは再開できません")?;
                    supervisor.resume_saved(&home, thread.clone(), &session, permission, &options).map_err(|error| error.to_string())?;
                }
                return supervisor.send_prompt_resuming_delegated(&thread, parts, &options)
                    .map_err(|error| error.to_string());
            }
            let thread = if status.is_some_and(|status| !status.is_exited()) {
                thread
            } else {
                let (home, session, permission, parent) = resume.ok_or("この子スレッドは再開できません")?;
                let supervisor = supervisor.ok_or("この子スレッドは再開できません")?;
                let _span = hisyocode_core::dlog::slow("thread.childFollowUp.resume");
                supervisor.resume_saved_child(&home, &session, parent, permission, &options).map_err(|error| error.to_string())?
            };
            client.send_prompt_with_options(&thread, parts, &options)
        })
    }

    fn finish_child_followup(
        &mut self,
        target: ChildFollowUpTarget,
        draft: String,
        revision: u64,
        result: Result<(), String>,
    ) {
        let same_parent = self.child_parent_key().as_ref() == Some(&target.parent);
        match result {
            Ok(()) if same_parent => {
                self.child_controls.failed_followup_drafts.remove(&target.child.key);
                self.fill.note(format!("「{}」に追記しました", target.title));
            }
            Ok(()) => {
                self.child_controls.failed_followup_drafts.remove(&target.child.key);
            }
            Err(error) => {
                let error = format!("「{}」に追記できませんでした\n{error}", target.title);
                let parent = target.parent.clone();
                let restored = same_parent
                    && self.child_controls.followup_revision == revision
                    && self.child_controls.followup_target.is_none();
                if restored {
                    self.child_controls.followup_target = Some(target);
                    self.child_controls.followup_draft = draft;
                    self.reset_child_text_input(InputField::ChildFollowUp);
                    if self.focus == Focus::Composer {
                        self.focus = Focus::ChildFollowUp;
                    }
                } else {
                    self.child_controls
                        .failed_followup_drafts
                        .insert(target.child.key.clone(), draft);
                }
                let _ = self.thread_failed(Some(parent), error);
            }
        }
    }

    pub(super) fn poll_child_prompt_jobs(&mut self) -> bool {
        let mut changed = false;
        let mut index = 0;
        while index < self.child_controls.followup_sends.len() {
            if let Some(result) = poll_child_job(&self.child_controls.followup_sends[index].job) {
                let ChildFollowUpSend { target, draft, revision, .. } =
                    self.child_controls.followup_sends.remove(index);
                self.finish_child_followup(target, draft, revision, result);
                changed = true;
            } else {
                index += 1;
            }
        }
        index = 0;
        while index < self.child_controls.resumed_queue_sends.len() {
            if let Some(result) = poll_child_job(&self.child_controls.resumed_queue_sends[index].job) {
                let send = self.child_controls.resumed_queue_sends.remove(index);
                self.finish_child_queue_send(send, result);
                changed = true;
            } else {
                index += 1;
            }
        }
        changed
    }

    pub(super) fn child_queue_resume_pending(&self, key: &ThreadKey) -> bool {
        self.child_controls.resumed_queue_sends.iter().any(|send| &send.item.thread == key)
    }

    fn resume_child_queue(&mut self, key: &ThreadKey) -> Result<(), String> {
        let Some(item) = self.queue.threads.get(key).and_then(|queue| queue.items.first()).cloned() else {
            return Ok(());
        };
        if self.child_queue_sending(&item) {
            return Ok(());
        }
        let children = self.children();
        let child = children.iter().find(|child| &child.target.key == key)
            .ok_or("子スレッドが見つかりません")?;
        if child.live() {
            return self.resume_queue(key).map_err(str::to_owned);
        }

        let send = self.child_prompt_sender(child, false)?;
        let requested_from = self.child_parent_key();
        let remote = child.target.remote_id.as_ref().and_then(|id| self.remotes.iter().find(|panel| &panel.remote.id == id));
        let source = remote.map(|panel| panel.thread_source(&child.target.thread));
        let parent = self.cross_pc_parent_key(&child.target)
            .or_else(|| remote.map(|panel| panel.key(&child.parent_thread)))
            .or_else(|| requested_from.clone()).unwrap_or_else(|| key.clone());
        let parts = LivePanel::prompt_parts(&item.text, &item.images);
        self.resume_queue(key)?;
        match ThreadJob::spawn("queue.resumeChild", move || {
            let _span = hisyocode_core::dlog::slow("queue.resumeChild");
            send(&parts).map(|()| super::QueueDelivery::Sent(None))
        }) {
            Ok(job) => {
                self.child_controls.resumed_queue_sends.push(ChildQueueSend {
                    item, source, parent, requested_from, job,
                });
            }
            Err(error) => self.finish_child_queue_delivery(item, parent, requested_from, Err(error)),
        }
        Ok(())
    }

    fn child_queue_sending(&self, item: &super::QueueItem) -> bool {
        self.refresh.queue_item_sending(&item.id)
            || self.child_controls.remote_queue_send.as_ref().is_some_and(|send| send.item.id == item.id)
            || self.child_queue_resume_pending(&item.thread)
    }

    fn finish_child_queue_delivery(
        &mut self,
        item: super::QueueItem,
        parent: ThreadKey,
        requested_from: Option<ThreadKey>,
        result: Result<super::QueueDelivery, String>,
    ) {
        let displayed_parent = self.child_parent_key()
            .filter(|_| self.children().iter().any(|child| child.target.key == item.thread));
        if result.is_ok() {
            self.thread_errors.remove(&parent);
            for key in displayed_parent.iter().chain(requested_from.iter()) {
                self.thread_errors.remove(key);
            }
        }
        self.finish_queue_delivery_for(item, result, displayed_parent.or(Some(parent)));
    }

    fn finish_child_queue_send(&mut self, send: ChildQueueSend, result: Result<super::QueueDelivery, String>) {
        let ChildQueueSend { item, source, parent, requested_from, .. } = send;
        if result.is_ok() {
            if let Some(source) = source {
                if let Some(remote) = self.remotes.iter_mut().find(|remote| remote.owns(&source)) {
                    remote.wait_for_child_queue_poll(source.thread);
                }
            }
        }
        self.finish_child_queue_delivery(item, parent, requested_from, result);
    }

    pub(super) fn flush_remote_child_queue(&mut self) -> bool {
        if let Some(send) = &self.child_controls.remote_queue_send {
            let Some(result) = poll_child_job(&send.job) else { return false };
            let send = self.child_controls.remote_queue_send.take().unwrap();
            self.finish_child_queue_send(send, result);
            return true;
        }
        if !self.queue.threads.keys().any(|key| key.0.starts_with('@')) {
            return false;
        }
        for remote in self.remotes.iter().filter(|remote| remote.connected()) {
            for info in remote
                .panel
                .threads
                .iter()
                .filter(|info| info.status == SessionStatus::Idle)
            {
                let key = remote.key(&info.thread_id);
                if remote.child_queue_waits_for_poll(&info.thread_id)
                    || self.thread_controls.contains_key(&(key.0.clone(), true))
                    || hisyocode_core::threads::is_deleted(self.sidebar.store.threads.get(&key))
                {
                    continue;
                }
                let Some(item) = self.next_queued_prompt(&key, super::ThreadState::Idle) else {
                    continue;
                };
                let client = remote.agent();
                let thread = info.thread_id.clone();
                let source = remote.thread_source(&thread);
                let parent = self.cross_pc_parent_key(&ChildTarget {
                    remote_id: Some(remote.remote.id.clone()), key: key.clone(), thread: thread.clone(),
                })
                    .or_else(|| info.parent.as_ref().map(|parent| {
                        let resolved = remote.panel.thread_info(&parent.0).map_or(parent, |info| &info.thread_id);
                        remote.key(resolved)
                    })).unwrap_or_else(|| key.clone());
                let options = self.thread_turn_options(&key);
                let parts = LivePanel::prompt_parts(&item.text, &item.images);
                match super::refresh::ThreadJob::spawn("queue.remoteChild", move || {
                    client
                        .send_prompt_with_options(&thread, &parts, &options)
                        .map(|()| super::QueueDelivery::Sent(None))
                }) {
                    Ok(job) => {
                        self.queue_send_now_item.remove(&key);
                        self.queue_interrupt_item.remove(&key);
                        self.child_controls.remote_queue_send = Some(ChildQueueSend {
                            item, source: Some(source), parent, requested_from: None, job,
                        });
                    }
                    Err(error) => self.finish_child_queue_delivery(item, parent, None, Err(error)),
                }
                return true;
            }
        }
        false
    }

    pub(super) fn stop_launched_child(&mut self, remote: Option<String>, thread: ThreadId, parent: ThreadKey) {
        if let Some(id) = remote {
            let key = (id.clone(), thread.0.clone());
            if !self.child_controls.pending_remote_stops.contains_key(&key) {
                if let Some(panel) = self.remotes.iter().find(|panel| panel.remote.id == id && panel.connected()) {
                    if let Ok(job) = remote_stop_job(panel.agent(), thread) {
                        self.child_controls.pending_remote_stops.insert(key, PendingRemoteStop {
                            parent, job: Some(job), last_attempt: Some(panel.polls_finished),
                        });
                        return;
                    }
                }
                self.child_controls.pending_remote_stops.insert(key, PendingRemoteStop { parent, job: None, last_attempt: None });
            }
        } else {
            let client = self.live.client();
            if let Err(error) = self.start_thread_control(thread.0.clone(), thread, client, true, Some(parent.clone())) {
                let _ = self.thread_failed(Some(parent), error);
            }
        }
    }

    fn stop_child(&mut self, target: &ChildTarget) -> Result<(), String> {
        let parent = self.child_parent_key().ok_or("子スレッドが見つかりません")?;
        let resolved_key = if target.remote_id.is_none() { target.key.clone() } else { Self::child_approval_key(target) };
        for key in [target.key.clone(), resolved_key] {
            let revision = self.delegation_stop_revisions.entry(key.clone()).or_default();
            *revision = revision.wrapping_add(1);
            if let Some(jobs) = self.delegation_cancellations.get(&key) {
                for cancellation in jobs { cancellation.store(true, std::sync::atomic::Ordering::Release); }
            }
        }
        let _ = self.suppress_delegation_replies(&BTreeSet::from([(
            target.remote_id.clone(), target.thread.0.clone(),
        )]));
        if let Some(id) = &target.remote_id {
            let panel = self.remotes.iter().find(|panel| panel.remote.id == *id && panel.connected())
                .ok_or("子スレッドの PC に接続できませんでした")?;
            let key = (id.clone(), target.thread.0.clone());
            if !self.child_controls.pending_remote_stops.contains_key(&key) {
                let job = remote_stop_job(panel.agent(), target.thread.clone())?;
                self.child_controls.pending_remote_stops.insert(key, PendingRemoteStop {
                    parent,
                    job: Some(job),
                    last_attempt: Some(panel.polls_finished),
                });
            }
            self.mark_work_split_child_stopping(target.remote_id.as_deref(), &target.thread);
            return Ok(());
        }
        let client = self.child_client(target)?;
        let thread = target.thread.clone();
        let key = Self::child_approval_key(target).0;
        self.start_thread_control(key, thread, client, true, Some(parent))?;
        self.mark_work_split_child_stopping(None, &target.thread);
        Ok(())
    }

    fn child_stop_deferred(&self, child: &Child<'_>) -> bool {
        child.target.remote_id.as_ref().is_some_and(|id| {
            self.remotes.iter().find(|panel| panel.remote.id == *id).is_some_and(|panel| {
                !panel.connected() && !panel.panel.thread_info(&child.target.thread.0)
                    .is_some_and(|info| info.status.is_exited())
            })
        })
    }

    fn live_child_targets(&self) -> Vec<ChildTarget> {
        self.children()
            .into_iter()
            .filter(|child| child.live() || self.child_stop_deferred(child))
            .map(|child| child.target)
            .collect()
    }

    pub(super) fn stop_all_children(&mut self) -> Result<(), String> {
        let children = self.live_child_targets();
        if children.is_empty() {
            return Err("実行中の子スレッドはありません".into());
        }
        self.stop_child_group(children)
    }

    fn stop_child_group(&mut self, children: Vec<ChildTarget>) -> Result<(), String> {
        let parent = self.child_parent_key().ok_or("子スレッドが見つかりません")?;
        let targets: BTreeSet<_> = children.iter().map(|target| (target.remote_id.clone(), target.thread.0.clone())).collect();
        let _ = self.suppress_delegation_replies(&targets);
        for target in &children {
            let key = if target.remote_id.is_none() { target.key.clone() } else { Self::child_approval_key(target) };
            let revision = self.delegation_stop_revisions.entry(key.clone()).or_default();
            *revision = revision.wrapping_add(1);
            if let Some(jobs) = self.delegation_cancellations.get(&key) {
                for cancellation in jobs { cancellation.store(true, std::sync::atomic::Ordering::Release); }
            }
        }
        let mut failures = Vec::new();
        let mut deferred = false;
        for target in children {
            if let Some(id) = &target.remote_id {
                if self.remotes.iter().any(|panel| panel.remote.id == *id && !panel.connected()) {
                    self.child_controls.pending_remote_stops.entry((id.clone(), target.thread.0))
                        .or_insert_with(|| PendingRemoteStop { parent: parent.clone(), job: None, last_attempt: None });
                    deferred = true;
                    continue;
                }
            }
            if let Err(error) = self.stop_child(&target) {
                failures.push(error);
            }
        }
        if deferred {
            failures.insert(0, CHILD_STOP_DEFERRED.into());
            return self.thread_failed(Some(parent), failures.join("\n"));
        }
        if failures.is_empty() { Ok(()) } else { Err(failures.join("\n")) }
    }

    #[cfg(test)]
    pub(super) fn pending_remote_stop_ids(&self) -> BTreeSet<(String, String)> {
        self.child_controls.pending_remote_stops.keys().cloned().collect()
    }

    pub(super) fn remote_stop_connection_changed(&mut self, id: &str) {
        for ((remote, _), pending) in &mut self.child_controls.pending_remote_stops {
            if remote == id {
                pending.last_attempt = None;
            }
        }
    }

    pub(super) fn confirm_remote_child_stopped(&mut self, remote: String, thread: ThreadId) {
        if let Some(pending) = self.child_controls.pending_remote_stops.remove(&(remote, thread.0)) {
            self.clear_deferred_stop_notices(BTreeSet::from([pending.parent]));
        }
    }

    pub(super) fn clear_pending_stops_for_removed_remotes(&mut self) {
        let mut parents = BTreeSet::new();
        self.child_controls.pending_remote_stops.retain(|(id, _), pending| {
            let exists = self.remotes.iter().any(|panel| &panel.remote.id == id);
            if !exists {
                parents.insert(pending.parent.clone());
            }
            exists
        });
        self.clear_deferred_stop_notices(parents);
    }

    fn clear_deferred_stop_notices(&mut self, parents: BTreeSet<ThreadKey>) {
        for parent in parents {
            if self.thread_errors.get(&parent).is_some_and(|error| error == CHILD_STOP_DEFERRED)
                && self.child_controls.pending_remote_stops.values().all(|pending| pending.parent != parent)
            {
                self.thread_errors.remove(&parent);
            }
        }
    }

    pub(super) fn drive_pending_remote_stops(&mut self) -> bool {
        let mut completed = BTreeSet::new();
        let mut failures = Vec::new();
        let mut deferred = BTreeSet::new();
        self.child_controls.pending_remote_stops.retain(|(id, thread), pending| {
            let panel = self.remotes.iter().find(|panel| panel.remote.id == *id && panel.connected() && panel.has_history);
            if let Some(job) = &pending.job {
                match job.poll() {
                    None => return true,
                    Some(Ok(true)) => {
                        completed.insert(pending.parent.clone());
                        return false;
                    }
                    Some(Err(error)) => {
                        failures.push((pending.parent.clone(), error));
                        return false;
                    }
                    Some(Ok(false)) => {
                        pending.job = None;
                        deferred.insert(pending.parent.clone());
                    }
                }
            }
            let Some(panel) = panel else { return true };
            if pending.last_attempt == Some(panel.polls_finished) {
                return true;
            }
            let id = ThreadId(thread.clone());
            if panel.panel.threads.iter().all(|info| info.thread_id != id || info.status.is_exited()) {
                completed.insert(pending.parent.clone());
                return false;
            }
            match remote_stop_job(panel.agent(), id) {
                Ok(job) => {
                    pending.last_attempt = Some(panel.polls_finished);
                    pending.job = Some(job);
                }

                Err(error) => {
                    failures.push((pending.parent.clone(), error));
                    return false;
                }
            }
            true
        });
        let changed = !completed.is_empty() || !failures.is_empty() || !deferred.is_empty();
        for parent in deferred {
            let _ = self.thread_failed(Some(parent), CHILD_STOP_DEFERRED.into());
        }
        self.clear_deferred_stop_notices(completed);
        for (parent, error) in failures {
            let _ = self.thread_failed(Some(parent), format!("子スレッドを停止できませんでした（{error}）"));
        }
        changed
    }

    pub(super) fn control_thread_with_children(&mut self, stop: bool) -> Result<(), String> {
        if !stop {
            return self.control_thread_only(false);
        }
        let plan_stop = self.child_parent_key().map_or(Ok(()), |parent| self.stop_work_splits_for_parent(&parent));
        let child_list = self.children();
        let mut targets: BTreeSet<_> = child_list.iter()
            .map(|child| (child.target.remote_id.clone(), child.target.thread.0.clone())).collect();
        if let Some((remote, thread)) = self.selected_remote() {
            targets.insert((Some(remote.remote.id.clone()), thread.0.clone()));
        } else if let Some((thread, _)) = self.local_thread_state(self.list.selected_session()) {
            targets.insert((None, thread.0));
        }
        if let Some(parent) = self.child_parent_key() {
            let stopped_keys = std::iter::once(parent.clone())
                .chain(child_list.iter().map(|child| child.target.key.clone()))
                .chain(self.child_controls.pending_remote_stops.iter().filter(|(_, pending)| pending.parent == parent).map(|((remote, thread), _)| {
                    ThreadKey(format!("@{remote}:{thread}"))
                })).collect::<BTreeSet<_>>();
            for key in stopped_keys {
                let revision = self.delegation_stop_revisions.entry(key.clone()).or_default();
                *revision = revision.wrapping_add(1);
                if let Some(jobs) = self.delegation_cancellations.get(&key) {
                    for cancellation in jobs { cancellation.store(true, std::sync::atomic::Ordering::Release); }
                }
            }
        }
        if let Some(parent) = self.child_parent_key() {
            targets.extend(self.child_controls.pending_remote_stops.iter()
                .filter(|(_, pending)| pending.parent == parent)
                .map(|((remote, thread), _)| (Some(remote.clone()), thread.clone())));
        }
        let suppressed = self.suppress_delegation_replies(&targets);
        let children = self.live_child_targets();
        if children.is_empty() {
            return self.control_thread_only(true).and(suppressed).and(plan_stop);
        }
        let parent_live = if let Some((remote, parent)) = self.selected_remote() {
            remote
                .panel
                .threads
                .iter()
                .any(|info| &info.thread_id == parent && !info.status.is_exited())
        } else {
            self.local_thread_state(self.list.selected_session())
                .is_some_and(|(_, status)| !status.is_exited())
        };
        let parent_result = if parent_live {
            self.control_thread_only(true)
        } else {
            Ok(())
        };
        self.stop_child_group(children).and(parent_result).and(suppressed).and(plan_stop)
    }

    fn displayed_child_approval<'a, 'b>(
        &self,
        children: &'b [Child<'a>],
    ) -> Option<(&'b Child<'a>, &'a ApprovalRequest)> {
        let pending = children
            .iter()
            .flat_map(|child| child.approvals.iter().map(move |request| (child, *request)));
        self.child_controls
            .active_approval
            .as_ref()
            .and_then(|(key, id)| {
                pending.clone().find(|(child, request)| {
                    &Self::child_approval_key(&child.target) == key && &request.id == id
                })
            })
            .or_else(|| pending.into_iter().next())
    }

    fn child_request(&self, target: &ChildTarget, id: &str) -> Result<ApprovalRequest, String> {
        self.children()
            .into_iter()
            .find(|child| &child.target == target)
            .and_then(|child| child.approvals.into_iter().find(|request| request.id == id))
            .cloned()
            .ok_or_else(|| "子スレッドの確認はありません".into())
    }

    fn child_approval_key(target: &ChildTarget) -> ThreadKey {
        if target.remote_id.is_some() {
            target.key.clone()
        } else {
            ThreadKey(target.thread.0.clone())
        }
    }

    fn decide_child_approval(
        &mut self,
        target: &ChildTarget,
        id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        let request = self.child_request(target, id)?;
        let client = self.child_client(target)?;
        let thread = target.thread.clone();
        let end_plan = (matches!(
            decision,
            ApprovalDecision::Accept | ApprovalDecision::AcceptForSession
        ) && hisyocode_core::plan_doc::is_exit_plan(&request))
        .then(|| target.key.clone());
        self.submit_approval(
            Self::child_approval_key(target),
            request.id,
            None,
            end_plan,
            self.child_parent_key(),
            move |id| client.approve(&thread, id, decision),
        )?;
        if self.focus == Focus::ChildApprovalAnswer {
            self.focus_composer();
        }
        self.sync_child_answer_target();
        Ok(())
    }

    fn choose_child_answer(
        &mut self,
        target: &ChildTarget,
        id: &str,
        index: usize,
        option: usize,
    ) -> Result<(), String> {
        let request = self.child_request(target, id)?;
        let key = (Self::child_approval_key(target), request.id);
        let ApprovalKind::UserInput { questions, .. } = request.kind else {
            return Err("質問はありません".into());
        };
        if self.input_answers.get(&key).map_or(0, BTreeMap::len) != index {
            return Err("質問が変わりました".into());
        }
        let question = questions.get(index).ok_or("質問はありません")?;
        let label = question
            .options
            .get(option)
            .ok_or("選択肢はありません")?
            .label
            .clone();
        if !question.multi_select {
            return self.answer_child(target, id, Some(vec![label]));
        }
        let choices = self.input_choices.entry(key).or_default();
        if choices.0 != index {
            *choices = (index, BTreeSet::new());
        }
        if !choices.1.remove(&option) {
            choices.1.insert(option);
        }
        Ok(())
    }

    fn answer_child(
        &mut self,
        target: &ChildTarget,
        id: &str,
        picked: Option<Vec<String>>,
    ) -> Result<(), String> {
        let request = self.child_request(target, id)?;
        let ApprovalKind::UserInput { questions, .. } = request.kind else {
            return Err("質問はありません".into());
        };
        let key = (Self::child_approval_key(target), request.id.clone());
        let index = self.input_answers.get(&key).map_or(0, BTreeMap::len);
        let values = picked.unwrap_or_else(|| {
            let options = questions
                .get(index)
                .map_or(&[][..], |question| &question.options[..]);
            let typed = self.child_controls.answer_draft.trim();
            self.input_choices
                .get(&key)
                .filter(|(at, _)| *at == index)
                .into_iter()
                .flat_map(|(_, choice)| choice)
                .filter_map(|option| options.get(*option))
                .map(|option| option.label.clone())
                .chain(
                    (self.child_controls.answer_target.as_ref() == Some(&key) && !typed.is_empty())
                        .then(|| typed.to_owned()),
                )
                .collect()
        });
        if values.is_empty() {
            return Err("回答を入力してください".into());
        }
        let saved = self.input_answers.entry(key.clone()).or_default();
        let Some(answers) = collect_input_answer(saved, &questions, values)? else {
            self.input_choices.remove(&key);
            self.child_controls.answer_draft.clear();
            self.reset_child_text_input(InputField::ChildApprovalAnswer);
            return Ok(());
        };
        let client = self.child_client(target)?;
        let thread = target.thread.clone();
        self.submit_approval(
            Self::child_approval_key(target),
            request.id,
            None,
            None,
            self.child_parent_key(),
            move |id| client.answer_input(&thread, id, &answers),
        )?;
        if self.focus == Focus::ChildApprovalAnswer {
            self.focus_composer();
        }
        self.sync_child_answer_target();
        Ok(())
    }

    fn current_child_question(&self) -> Option<(ChildTarget, &ApprovalRequest)> {
        let children = self.children();
        let (child, request) = self.displayed_child_approval(&children)?;
        matches!(request.kind, ApprovalKind::UserInput { .. })
            .then(|| (child.target.clone(), request))
    }

    pub(super) fn sync_child_answer_target(&mut self) {
        let (active, next) = self.displayed_child_approval(&self.children()).map_or(
            (None, None),
            |(child, request)| {
                let active = (Self::child_approval_key(&child.target), request.id.clone());
                let next =
                    matches!(request.kind, ApprovalKind::UserInput { .. }).then(|| active.clone());
                (Some(active), next)
            },
        );
        self.child_controls.active_approval = active;
        if self.child_controls.answer_target != next {
            self.clear_child_answer();
            self.child_controls.answer_target = next;
            if self.focus == Focus::ChildApprovalAnswer {
                self.child_controls.returned_to_list = true;
                self.focus = Focus::List;
            }
        }
    }

    pub(super) fn child_answer_open(&self) -> bool {
        self.child_controls.answer_target.is_some() && self.child_parent_key().is_some()
    }

    pub(super) fn child_answer_secret(&self) -> bool {
        let Some((target, request)) = self.current_child_question() else {
            return self.child_controls.answer_target.is_some();
        };
        let key = (Self::child_approval_key(&target), request.id.clone());
        if self.child_controls.answer_target.as_ref() != Some(&key) {
            return self.child_controls.answer_target.is_some();
        }
        let ApprovalKind::UserInput { questions, .. } = &request.kind else {
            return false;
        };
        let index = self.input_answers.get(&key).map_or(0, BTreeMap::len);
        questions
            .get(index)
            .is_some_and(|question| question.is_secret)
    }

    pub(super) fn child_input_returned_to_list(&self) -> bool {
        self.focus == Focus::List && self.child_controls.returned_to_list
    }

    pub(super) fn clear_child_input_list_focus(&mut self) {
        self.child_controls.returned_to_list = false;
    }

    pub(super) fn block_parent_composer_command(&self, command: &str) -> bool {
        matches!(
            self.focus,
            Focus::ChildFollowUp | Focus::ChildApprovalAnswer
        ) && self.is_parent_composer_command(command)
    }

    pub(super) fn is_parent_composer_command(&self, command: &str) -> bool {
        command.starts_with("composer.")
            || (command == "confirm" && self.pending_confirm.is_none() && !self.palette.open)
    }

    pub(super) fn child_input_key(&mut self, stroke: &str) -> Option<Result<(), String>> {
        let field = match self.input_target() {
            Some(InputField::ChildFollowUp) => InputField::ChildFollowUp,
            Some(InputField::ChildApprovalAnswer) => InputField::ChildApprovalAnswer,
            _ if matches!(
                self.focus,
                Focus::ChildFollowUp | Focus::ChildApprovalAnswer
            ) && matches!(
                stroke,
                "enter" | "ctrl-enter" | "cmd-enter" | "shift-enter" | "backspace"
            ) =>
            {
                return Some(Ok(()));
            }
            _ => return None,
        };
        Some(match stroke {
            "escape" => {
                if field == InputField::ChildFollowUp {
                    self.close_child_followup();
                } else {
                    self.clear_child_answer();
                    self.focus_composer();
                }
                Ok(())
            }
            "shift-enter" => {
                self.insert_input(field, "\n");
                Ok(())
            }
            "enter" | "ctrl-enter" | "cmd-enter" if field == InputField::ChildFollowUp => {
                self.send_child_followup()
            }
            "enter" | "ctrl-enter" | "cmd-enter" => {
                self.sync_child_answer_target();
                if self.focus != Focus::ChildApprovalAnswer {
                    return Some(Ok(()));
                }
                let Some((target, request)) = self.current_child_question() else {
                    return Some(Err("質問はありません".into()));
                };
                let id = request.id.clone();
                self.answer_child(&target, &id, None)
            }
            _ => return None,
        })
    }

    pub(super) fn render_child_controls_bar(
        &self,
        max_height: gpui::Pixels,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let parent = self.child_parent_key()?;
        let children = self.children();
        if children.is_empty() {
            return None;
        }
        let expanded = self.children_expanded(&parent, &children);
        let running = children.iter().filter(|child| child.running()).count();
        let review = children.iter().filter(|child| child.needs_review()).count();
        let mut summary = format!("子スレッド {} 件", children.len());
        if running > 0 {
            summary.push_str(&format!(" · 実行中 {running} 件"));
        }
        if review > 0 {
            summary.push_str(&format!(" · 要確認 {review} 件"));
        }
        let theme = Theme::current();
        let count = children.iter().map(|child| child.approvals.len()).sum();
        let card = self
            .displayed_child_approval(&children)
            .map(|(child, request)| self.render_child_approval(child, request, count, theme, cx));
        Some(
            div()
                .id("child-controls")
                .max_h(max_height)
                .overflow_y_scroll()
                .flex()
                .flex_col()
                .gap_1()
                .px(theme::SP_4)
                .pb(theme::SP_1)
                .min_w_0()
                .flex_shrink_0()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .text_size(theme::TEXT_XS)
                                .text_color(rgb(theme.fg[1]))
                                .child(summary),
                        )
                        .when(
                            running > 0 || review > 0 || children.iter().any(|child| child.live() || self.child_stop_deferred(child)),
                            |row| {
                                row.child(
                                    child_button(
                                        "child-stop-all",
                                        "すべて止める",
                                        ButtonVariant::Ghost,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            let _ = root.dispatch("thread.stopChildren");
                                            cx.notify();
                                        },
                                    )),
                                )
                            },
                        )
                        .child(
                            child_button(
                                "child-toggle",
                                if expanded {
                                    "閉じる"
                                } else {
                                    "一覧を開く"
                                },
                                ButtonVariant::Ghost,
                                theme,
                            )
                            .on_click(cx.listener(
                                |root, _: &ClickEvent, _, cx| {
                                    let _ = root.dispatch("thread.toggleChildControls");
                                    cx.notify();
                                },
                            )),
                        ),
                )
                .children(card)
                .when(expanded, |bar| {
                    bar.child(
                        div().id("child-list").flex().flex_col().gap_1().children(
                            children
                                .iter()
                                .map(|child| self.render_child_row(&parent, child, theme, cx)),
                        ),
                    )
                })
                .into_any_element(),
        )
    }

    fn render_child_row(
        &self,
        parent: &ThreadKey,
        child: &Child<'_>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let target = &child.target;
        let open = target.clone();
        let stop = target.clone();
        let editing = self
            .child_controls
            .followup_target
            .as_ref()
            .is_some_and(|draft| &draft.parent == parent && draft.child.key == target.key);
        let followup = ChildFollowUpTarget {
            parent: parent.clone(),
            child: target.clone(),
            title: child.title.to_owned(),
        };
        let activity = child.session.and_then(latest_activity);
        div()
            .id(gpui::SharedString::from(format!(
                "child-row-{}",
                target.key.0
            )))
            .flex()
            .flex_col()
            .min_w_0()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(
                        ui::compact_button(
                            "child-title",
                            child.title.to_owned(),
                            ButtonVariant::Ghost,
                            false,
                            true,
                            theme,
                        )
                        .on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                root.open_child(&open);
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        div()
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .child(child.location_label.as_deref().map_or_else(|| provider_label(child.provider).to_owned(),
                                |pc| format!("{pc} · {}", provider_label(child.provider)))),
                    )
                    .child(
                        div()
                            .px(theme::SP_1)
                            .rounded(theme::R_SM)
                            .bg(rgb(theme.bg[2]))
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.status_bar(child.status.tone())))
                            .child(child.status.text()),
                    )
                    .child(
                        child_button("child-followup", "追記", ButtonVariant::Ghost, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                                if !editing {
                                    root.close_child_followup();
                                    root.child_controls
                                        .expanded_parents
                                        .insert(followup.parent.clone(), true);
                                    root.child_controls.followup_target = Some(followup.clone());
                                    if let Some(draft) = root
                                        .child_controls
                                        .failed_followup_drafts
                                        .remove(&followup.child.key)
                                    {
                                        root.child_controls.followup_draft = draft;
                                    }
                                }
                                root.clear_readonly_selection();
                                root.focus = Focus::ChildFollowUp;
                                root.ensure_focus(cx).focus(window);
                                cx.notify();
                            })),
                    )
                    .when(
                        child.running() || child.needs_review() || child.live(),
                        |row| {
                            row.child(
                                child_button("child-stop", "止める", ButtonVariant::Ghost, theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error = root.stop_child(&stop).err();
                                        cx.notify();
                                    })),
                            )
                        },
                    ),
            )
            .when_some(activity, |row, activity| {
                row.child(
                    div()
                        .truncate()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(activity),
                )
            })
            .children(self.render_child_queue(child, theme, cx))
            .when(editing, |row| {
                row.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            ui::input_shell(
                                "child-followup-shell",
                                self.focus == Focus::ChildFollowUp,
                                true,
                                theme,
                            )
                            .child(text_input::input_field(
                                &self.text_input,
                                InputField::ChildFollowUp,
                                &self.child_controls.followup_draft,
                                "子スレッドへの追記",
                                cx,
                            )),
                        )
                        .child(
                            div()
                                .flex()
                                .justify_end()
                                .gap_1()
                                .child(
                                    child_button(
                                        "child-followup-send",
                                        "送る",
                                        ButtonVariant::Primary,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            root.last_error = root.send_child_followup().err();
                                            cx.notify();
                                        },
                                    )),
                                )
                                .child(
                                    child_button(
                                        "child-followup-close",
                                        "閉じる",
                                        ButtonVariant::Ghost,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        |root, _: &ClickEvent, _, cx| {
                                            root.close_child_followup();
                                            cx.notify();
                                        },
                                    )),
                                ),
                        ),
                )
            })
    }

    fn render_child_queue(
        &self,
        child: &Child<'_>,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<Div> {
        let key = &child.target.key;
        let queue = self.queue.threads.get(key)?;
        let first = queue.items.first()?;
        let resume_key = key.clone();
        let delete_id = first.id.clone();
        let sending = self.child_queue_sending(first);
        Some(div()
            .flex()
            .items_center()
            .gap_2()
            .child(div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[1]))
                .child(format!("キュー {} 件 · {}", queue.items.len(), first.text.lines().next().unwrap_or(""))))
            .when(!sending && (queue.held || !child.live()), |row| {
                row.child(child_button("child-queue-resume", "再開", ButtonVariant::Ghost, theme)
                    .on_click(cx.listener(move |root, _, _, cx| {
                        root.last_error = root.resume_child_queue(&resume_key).err();
                        cx.notify();
                    })))
            })
            .when(!sending, |row| {
                row.child(child_button("child-queue-delete", "削除", ButtonVariant::Ghost, theme)
                    .on_click(cx.listener(move |root, _, _, cx| {
                        root.last_error = root.remove_queue_item(&delete_id).err();
                        cx.notify();
                    })))
            }))
    }

    fn render_child_approval(
        &self,
        child: &Child<'_>,
        request: &ApprovalRequest,
        count: usize,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let target = &child.target;
        let open = target.clone();
        let key = (Self::child_approval_key(target), request.id.clone());
        let index = self.input_answers.get(&key).map_or(0, BTreeMap::len);
        let is_input = matches!(request.kind, ApprovalKind::UserInput { .. });
        let mut question = None;
        let body = match &request.kind {
            ApprovalKind::Command { command, .. } => {
                format!("コマンド  {}", super::approval_command_label(command))
            }
            ApprovalKind::FileChange { summary, .. } => format!("ファイル  {summary}"),
            ApprovalKind::Permissions { summary } => format!("権限  {summary}"),
            ApprovalKind::Other { summary } => summary.clone(),
            ApprovalKind::UserInput { prompt, questions } => {
                question = questions.get(index);
                question.map_or_else(
                    || prompt.clone(),
                    |question| {
                        let step = if questions.len() > 1 {
                            format!("{}/{}  ", index + 1, questions.len())
                        } else {
                            String::new()
                        };
                        format!("{step}{}  {}", question.header, question.question)
                    },
                )
            }
        };
        let heading = format!(
            "子「{}」の{}",
            child.title,
            if is_input { "質問" } else { "確認" }
        );
        let mut card = div()
            .id("child-approval")
            .flex()
            .px(theme::SP_3)
            .py(theme::SP_3)
            .rounded(theme::R_LG)
            .bg(rgb(theme.card))
            .border_1()
            .border_color(rgb(theme.warn))
            .debug_selector(|| "child-approval".into())
            .flex_col()
            .items_start()
            .gap_2()
            .w_full()
            .min_w_0()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .w_full()
                    .min_w_0()
                    .child(ui::icon(ui::Icon::ShieldAlert, theme::SP_4, theme.warn))
                    .child(
                        div()
                            .flex_1()
                            .truncate()
                            .text_color(rgb(theme.fg[0]))
                            .child(heading),
                    )
                    .when(count > 1, |row| row.child(format!("ほか {} 件", count - 1)))
                    .child(
                        child_button("child-approval-open", "開く", ButtonVariant::Ghost, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.open_child(&open);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .id("child-approval-body")
                    .max_h(px(88.))
                    .overflow_y_scroll()
                    .w_full()
                    .min_w_0()
                    .px(theme::SP_2)
                    .py(theme::SP_1)
                    .rounded(theme::R_SM)
                    .bg(rgb(theme.log))
                    .text_color(rgb(theme.fg[0]))
                    .text_size(theme::TEXT_XS)
                    .font_family(theme::font_mono())
                    .when_some(
                        match &request.kind {
                            ApprovalKind::Command { command, .. } => Some(command.clone()),
                            _ => None,
                        },
                        |body, command| body.tooltip(theme::tooltip(command)),
                    )
                    .child(crate::session_list::stacked_text(&body, theme, None)),
            )
            .when_some(request.reason.clone(), |card, reason| {
                card.child(
                    div()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .child(reason),
                )
            })
            .when_some(request.diff.as_deref(), |card, diff| {
                card.child(
                    div()
                        .id("child-approval-diff")
                        .max_h(px(220.))
                        .overflow_y_scroll()
                        .w_full()
                        .min_w_0()
                        .rounded(theme::R_SM)
                        .bg(rgb(theme.log))
                        .text_color(rgb(theme.fg[0]))
                        .font_family(theme::font_mono())
                        .text_size(theme::TEXT_XS)
                        .child(ui::HorizontalScroll::new("child-approval-diff-lines", theme).content(
                            div().flex().flex_col().children(diff.lines().map(|line| {
                            div()
                                .px(theme::SP_2)
                                .whitespace_nowrap()
                                .when(line.starts_with('+'), |row| {
                                    row.bg(Theme::mix(theme.success, theme.card, 13))
                                })
                                .when(line.starts_with('-'), |row| {
                                    row.bg(Theme::mix(theme.danger, theme.card, 13))
                                })
                                .when(line.starts_with("@@"), |row| {
                                    row.text_color(rgb(theme.fg[1]))
                                })
                                .child(line.to_owned())
                            })),
                        )),
                )
            });
        let mut actions = div().flex().w_full().flex_wrap().justify_end().gap_1();
        if is_input {
            if let Some(question) = question {
                let selected = self.input_choices.get(&key).filter(|(at, _)| *at == index);
                card = card.children(question.options.iter().enumerate().map(|(option, value)| {
                    let id = request.id.clone();
                    let target = target.clone();
                    ui::choice_row(
                        ("child-question-option", option),
                        value.label.clone(),
                        value.description.clone(),
                        selected.is_some_and(|(_, chosen)| chosen.contains(&option)),
                        theme,
                    )
                    .on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            root.last_error =
                                root.choose_child_answer(&target, &id, index, option).err();
                            cx.notify();
                        },
                    ))
                }));
            }
            let target_matches = self.child_controls.answer_target.as_ref() == Some(&key);
            let draft = if target_matches {
                self.child_controls.answer_draft.as_str()
            } else {
                ""
            };
            card = card.child(
                ui::input_shell(
                    "child-answer-shell",
                    target_matches && self.focus == Focus::ChildApprovalAnswer,
                    true,
                    theme,
                )
                .w_full()
                .child(text_input::child_answer_field(
                    &self.text_input,
                    draft,
                    question.is_some_and(|question| question.is_secret),
                    cx,
                )),
            );
            let target = target.clone();
            let id = request.id.clone();
            actions = actions.child(
                child_button(
                    "child-answer-send",
                    "回答を送る",
                    ButtonVariant::Primary,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    root.last_error = root.answer_child(&target, &id, None).err();
                    cx.notify();
                })),
            );
        }
        let decisions = if is_input {
            &[(
                ApprovalDecision::Decline,
                "child-answer-skip",
                "スキップ",
                ButtonVariant::Ghost,
            )][..]
        } else {
            &[
                (
                    ApprovalDecision::Decline,
                    "child-approval-deny",
                    "拒否",
                    ButtonVariant::Danger,
                ),
                (
                    ApprovalDecision::AcceptForSession,
                    "child-approval-always",
                    "常に許可",
                    ButtonVariant::Ghost,
                ),
                (
                    ApprovalDecision::Accept,
                    "child-approval-allow",
                    "今回だけ許可",
                    ButtonVariant::Primary,
                ),
            ]
        };
        card.child(
            actions.children(
                decisions
                    .iter()
                    .map(|&(decision, button_id, label, variant)| {
                        let target = child.target.clone();
                        let id = request.id.clone();
                        child_button(button_id, label, variant, theme).on_click(cx.listener(
                            move |root, _: &ClickEvent, _, cx| {
                                root.last_error =
                                    root.decide_child_approval(&target, &id, decision).err();
                                cx.notify();
                            },
                        ))
                    }),
            ),
        )
    }
}

fn child_button(
    id: &'static str,
    label: &'static str,
    variant: ButtonVariant,
    theme: Theme,
) -> Stateful<Div> {
    ui::compact_button(id, label, variant, false, true, theme).debug_selector(move || id.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::root::tests::session;
    use hisyocode_core::{
        agent::{
            AgentEvent, FakeRule, FakeScript, InputOption, InputQuestion, ThreadEvent, TurnOutcome,
        },
        event_replay,
        session::{SessionId, TurnStatus},
    };
    use std::{
        sync::mpsc::{self, Receiver},
        time::Duration,
    };

    #[test]
    fn a_launched_thread_is_not_a_controlled_child() {
        let parent = session("parent", "親", TurnStatus::Running);
        let launched = session("launched", "始めたスレッド", TurnStatus::WaitingApproval);
        let mut delegated = session("delegated", "委譲", TurnStatus::Running);
        delegated.parent = Some(parent.id.clone());
        let [parent_key, launched_key, delegated_key] = [&parent, &launched, &delegated].map(ThreadKey::of);
        let mut root = RootView::with_sessions(vec![parent, launched, delegated]);
        root.sidebar.store.set_launched_by(launched_key.clone(), Some(parent_key.clone()), 1);

        assert_eq!(root.compute_sidebar_index().layout.2[&parent_key].len(), 2);
        let controlled: Vec<_> = root.children_of(parent_key, None).into_iter().map(|child| child.target.key).collect();
        assert!(controlled.contains(&delegated_key) && !controlled.contains(&launched_key), "{controlled:?}");
    }

    #[gpui::test]
    fn delegate_restarted_local_child_resolves_native_key(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::{agent::{delegate::{RemoteDelegation, save_remote_delegation}, ProviderId}, links::Remote};

        let home = tempfile::tempdir().unwrap();
        let thread = ThreadId("h-0000000000000045".into());
        let native = ThreadKey("codex/native-child".into());
        let parent = ThreadKey("@peer:parent".into());
        let grandchild = ThreadKey("@peer:grandchild".into());
        event_replay::save_meta(home.path(), &event_replay::ThreadMeta {
            side_session: false, account_profile: None, thread_id: thread.0.clone(), agent: "codex".into(),
            cwd: None, location: None, title: None, native_session_id: Some("native-child".into()),
            model: None, parent: None,
        }).unwrap();
        let child_link = RemoteDelegation {
            parent_key: parent, parent_remote: Some("peer".into()), parent_thread: ThreadId("parent".into()),
            child_key: ThreadKey(format!("codex/{}", thread.0)), child_remote: None, child_thread: thread.clone(),
            target_label: "手元".into(), launch_route: None, provider: ProviderId("codex".into()), model: None,
            cwd: home.path().to_path_buf(), branch: None, created_at: 0, delivered: true, work_split_attempt: None,
        };
        let grandchild_link = RemoteDelegation {
            parent_key: child_link.child_key.clone(), parent_remote: None, parent_thread: thread.clone(),
            child_key: grandchild.clone(), child_remote: Some("peer".into()), child_thread: ThreadId("grandchild".into()),
            ..child_link.clone()
        };
        save_remote_delegation(home.path(), child_link, &BTreeSet::new()).unwrap();
        let links = save_remote_delegation(home.path(), grandchild_link, &BTreeSet::new()).unwrap();
        let ids = saved_delegation_native_ids(home.path(), &links);
        // Reload the same cache used at startup, then remove the source to catch disk reads in rendering.
        std::fs::remove_file(event_replay::meta_path(home.path(), &thread.0).unwrap()).unwrap();
        let entity = cx.new(|_| {
            let mut root = RootView::with_sessions(vec![session("native-child", "子", TurnStatus::Completed)]);
            root.term_base = Some(home.path().to_path_buf());
            root.set_remotes(vec![Remote { id: "peer".into(), name: "PC".into(), origin: "http://127.0.0.1".into(), token: "test".into(), routes: Vec::new() }]);
            root.remote_selected = Some(("peer".into(), ThreadId("parent".into())));
            root.load_delegation_links(links, ids);
            root
        });
        entity.update(cx, |root, cx| {
            assert!(root.live.thread_info(&thread.0).is_none());
            let children = root.children();
            let child = children.iter().find(|child| child.target.key == native).unwrap();
            assert_eq!(child.session.unwrap().id.0, "native-child");
            assert!(children.iter().any(|child| child.target.key == grandchild));
            assert!(root.render_child_controls_bar(px(300.), cx).is_some());
            let target = child.target.clone();
            root.open_child(&target);
            assert_eq!(root.displayed_key(), Some(native.clone()));
            assert!(root.children().iter().any(|child| child.target.key == grandchild));
            root.remote_selected = Some(("peer".into(), ThreadId("parent".into())));
            root.sidebar.store.delete(native, 1);
            assert!(root.children().is_empty());
            assert!(root.render_child_controls_bar(px(300.), cx).is_none());
        });
    }

    fn fixture(
        script: FakeScript,
        parents: &[Option<usize>],
    ) -> (RootView, Vec<ThreadId>, Receiver<ThreadEvent>) {
        fixture_with_live(LivePanel::fake(script), parents)
    }

    fn fixture_with_live(
        mut live: LivePanel,
        parents: &[Option<usize>],
    ) -> (RootView, Vec<ThreadId>, Receiver<ThreadEvent>) {
        live.cwd = std::env::temp_dir().display().to_string();
        let (sent, received) = mpsc::channel();
        live.supervisor_handle()
            .unwrap()
            .subscribe(Arc::new(move |event| {
                let _ = sent.send(event.clone());
            }));
        let mut ids: Vec<ThreadId> = Vec::new();
        for parent in parents {
            let id = if let Some(index) = parent {
                let parent = ids[*index].clone();
                let provider = live
                    .supervisor_handle()
                    .unwrap()
                    .start_meta(&parent)
                    .unwrap()
                    .0;
                live.client()
                    .delegate(hisyocode_core::agent::delegate::DelegateRequest {
                        parent,
                        provider,
                        task: "委譲".into(),
                        model: None,
                        location: hisyocode_core::agent::location::Location::Native,
                        cwd: std::env::temp_dir(),
                        worktree: None,
                    })
                    .unwrap()
                    .child
            } else {
                live.start().unwrap()
            };
            ids.push(id);
        }
        live.refresh();
        let mut rows: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(index, id)| session(&id.0, &format!("スレッド {index}"), TurnStatus::Completed))
            .collect();
        for (row, parent) in rows.iter_mut().zip(parents) {
            row.parent = parent.map(|index| SessionId(ids[index].0.clone()));
            row.cwd = Some(std::env::temp_dir());
        }
        let key = ThreadKey::of(&rows[0]);
        let mut root = RootView::with_sessions(rows);
        root.live = live;
        root.select_key(&key);
        (root, ids, received)
    }

    #[test]
    fn archive_closed_pr_waits_for_a_delegated_child_on_another_pc() {
        use hisyocode_core::agent::{ProviderId, delegate::RemoteDelegation};
        use hisyocode_core::prlink::{LinkKind, PrLink, PrState};
        let row = session("parent", "親", TurnStatus::Completed);
        let key = ThreadKey::of(&row);
        let mut root = RootView::with_sessions(vec![row]);
        let (peer, ids, _) = fixture(FakeScript::new("remote-native"), &[None]);
        root.set_remotes(vec![hisyocode_core::links::Remote {
            id: "peer".into(), name: "Peer".into(), origin: "http://127.0.0.1:1".into(), token: "test".into(),
            routes: Vec::new(),
        }]);
        root.remotes[0].state = crate::remote::RemoteState::Unreachable {
            backoff: hisyocode_core::reconnect::Backoff::default(), next_try_ms: 0,
        };
        root.remotes[0].panel.threads = peer.live.threads.clone();
        root.fill.prefs.closed_pr_action = hisyocode_core::ui_prefs::ClosedPrAction::Settle;
        root.sidebar.store.link(key.clone(), PrLink {
            kind: LinkKind::Pr, state: PrState::Closed, number: 1, url: "https://example.org/pull/1".into(), title: None,
        }, root.sidebar.now_ms);
        root.remote_delegations.push(RemoteDelegation {
            parent_key: key.clone(), parent_remote: None, parent_thread: ThreadId("parent".into()),
            child_key: root.remotes[0].key(&ids[0]), child_remote: Some("peer".into()), child_thread: ids[0].clone(),
            target_label: "Peer".into(), launch_route: None, provider: ProviderId("fake".into()), model: None, cwd: std::env::temp_dir(),
            branch: None, created_at: 0, delivered: true, work_split_attempt: None,
        });

        root.remotes[0].panel.threads[0].status = SessionStatus::Running;
        root.apply_closed_pr_action();
        assert_eq!(root.sidebar.store.threads[&key].placement, hisyocode_core::threads::Placement::Active);
        root.remotes[0].state = crate::remote::RemoteState::Connected;
        root.remotes[0].panel.threads[0].status = SessionStatus::WaitingApproval;
        root.remotes[0].panel.threads[0].pending_approvals_count = 1;
        root.apply_closed_pr_action();
        assert_eq!(root.sidebar.store.threads[&key].placement, hisyocode_core::threads::Placement::Active);
        root.remotes[0].panel.threads[0].status = SessionStatus::Idle;
        root.remotes[0].panel.threads[0].pending_approvals_count = 0;
        root.apply_closed_pr_action();
        assert!(matches!(root.sidebar.store.threads[&key].placement, hisyocode_core::threads::Placement::Settled { .. }));
    }

    #[test]
    fn child_controls_follow_cross_pc_links_and_remote_grandchildren() {
        use hisyocode_core::agent::{ProviderId, delegate::RemoteDelegation};
        let (mut root, ids, _) = fixture(FakeScript::new("local-native"), &[None, None]);
        let (remote_fixture, remote_ids, _) = fixture(FakeScript::new("remote-native"), &[None, Some(0), None]);
        root.set_remotes(vec![hisyocode_core::links::Remote {
            id: "peer".into(), name: "Peer".into(), origin: "http://127.0.0.1:1".into(), token: "test".into(),
            routes: Vec::new(),
        }]);
        root.remotes[0].state = crate::remote::RemoteState::Connected;
        root.remotes[0].panel.threads = remote_fixture.live.threads.clone();
        let parent = root.displayed_key().unwrap();
        let child = root.remotes[0].key(&remote_ids[0]);
        let grandchild = root.remotes[0].key(&remote_ids[1]);
        let old_local_child = ThreadKey::of(&root.list.sessions[1]);
        let native = "native-local-child";
        root.list.sessions[1].id.0 = native.into();
        root.live.threads.iter_mut().find(|info| info.thread_id == ids[1]).unwrap().native_session_id = Some(native.into());
        let local_child = ThreadKey::of(&root.list.sessions[1]);
        let local_grandchild = root.remotes[0].key(&remote_ids[2]);
        root.remote_delegations = vec![
            RemoteDelegation {
                parent_key: parent.clone(), parent_remote: None, parent_thread: ids[0].clone(),
                child_key: child.clone(), child_remote: Some("peer".into()), child_thread: remote_ids[0].clone(),
                target_label: "Peer".into(), launch_route: None, provider: ProviderId("fake".into()), model: None,
                cwd: std::env::temp_dir(), branch: None, created_at: 10, delivered: false, work_split_attempt: None,
            },
            RemoteDelegation {
                parent_key: grandchild.clone(), parent_remote: Some("peer".into()), parent_thread: remote_ids[1].clone(),
                child_key: old_local_child.clone(), child_remote: None, child_thread: ids[1].clone(),
                target_label: "この PC".into(), launch_route: None, provider: ProviderId("fake".into()), model: None,
                cwd: std::env::temp_dir(), branch: None, created_at: 11, delivered: false, work_split_attempt: None,
            },
            RemoteDelegation {
                parent_key: old_local_child.clone(), parent_remote: None, parent_thread: ids[1].clone(),
                child_key: local_grandchild.clone(), child_remote: Some("peer".into()), child_thread: remote_ids[2].clone(),
                target_label: "Peer".into(), launch_route: None, provider: ProviderId("fake".into()), model: None,
                cwd: std::env::temp_dir(), branch: None, created_at: 12, delivered: false, work_split_attempt: None,
            },
        ];
        let displayed = root.children();
        assert_eq!(displayed.len(), 4);
        assert!(displayed.iter().any(|entry| entry.target.key == child && entry.location_label.as_deref() == Some("Peer")));
        assert_eq!(
            root.live_child_targets().into_iter().map(|target| target.key).collect::<BTreeSet<_>>(),
            BTreeSet::from([child, grandchild.clone(), local_child.clone(), local_grandchild.clone()]),
        );

        root.select_remote("peer".into(), remote_ids[1].clone());
        let targets = root.live_child_targets();
        assert_eq!(targets.len(), 2);
        let target = targets.iter().find(|target| target.remote_id.is_none()).unwrap();
        assert_eq!(target.key, local_child);
        assert_eq!(target.thread, ids[1]);
        assert!(root.children().iter().any(|child| child.target.key == local_child && child.session.is_some()));
        root.open_child(target);
        assert_eq!(root.displayed_key(), Some(local_child.clone()));
        assert!(root.children().iter().any(|child| child.target.key == local_grandchild));

        root.select_remote("peer".into(), remote_ids[1].clone());
        for deleted in [local_child, old_local_child] {
            root.sidebar.store.threads.entry(deleted.clone()).or_default().placement =
                hisyocode_core::threads::Placement::Deleted { at: 12 };
            assert!(root.children().is_empty());
            root.sidebar.store.threads.remove(&deleted);
        }
    }

    fn wait_for(
        events: &Receiver<ThreadEvent>,
        thread: &ThreadId,
        predicate: impl Fn(&AgentEvent) -> bool,
    ) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let event = events
                .recv_timeout(deadline.saturating_duration_since(std::time::Instant::now()))
                .unwrap();
            if &event.thread_id == thread && predicate(&event.event) {
                return;
            }
        }
    }

    fn wait_for_stops(root: &mut RootView) {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !root.thread_controls.is_empty() {
            root.finish_thread_controls();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn request(id: &str, kind: ApprovalKind) -> ApprovalRequest {
        ApprovalRequest {
            id: id.into(),
            turn_id: "turn".into(),
            item_id: None,
            kind,
            detail: None,
            reason: None,
            diff: None,
        }
    }

    fn prompted(request: ApprovalRequest) -> FakeScript {
        let mut script = FakeScript::new("child-approval-native");
        script.rules.push(FakeRule {
            text: "ask".into(),
            events: vec![
                AgentEvent::Approval { request },
                AgentEvent::TurnCompleted {
                    turn_id: "turn".into(),
                    outcome: TurnOutcome::Completed,
                },
            ],
        });
        script
    }

    fn process_approval(root: &mut RootView) {
        let (_, work) = root.local_jobs.pop().unwrap();
        work().unwrap()(root).unwrap();
    }

    fn wait_for_child_prompt_jobs(root: &mut RootView) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while !root.child_controls.followup_sends.is_empty()
            || !root.child_controls.resumed_queue_sends.is_empty()
        {
            root.poll_child_prompt_jobs();
            assert!(std::time::Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    fn edit_child(root: &mut RootView, target: ChildTarget, draft: &str) {
        let restored = root
            .child_controls
            .failed_followup_drafts
            .remove(&target.key);
        root.child_controls.followup_target = Some(ChildFollowUpTarget {
            parent: root.displayed_key().unwrap(),
            child: target,
            title: "子".into(),
        });
        root.child_controls.followup_draft = restored.unwrap_or_else(|| draft.into());
        root.focus = Focus::ChildFollowUp;
    }

    #[gpui::test]
    fn collapsed_local_card_answers_child_and_keeps_parent(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let mut plan = request("exit", ApprovalKind::Other { summary: "ExitPlanMode".into() });
        plan.diff = Some(format!("@@ -1 +1 @@\n-old\n+new {}", "x".repeat(400)));
        let (mut root, ids, events) = fixture(
            prompted(plan),
            &[None, Some(0)],
        );
        let child = ids[1].clone();
        root.term_base = Some(home.path().into());
        let parent = root.displayed_key().unwrap();
        let child_key = root.children()[0].target.key.clone();
        root.set_thread_plan_mode(&parent, true).unwrap();
        root.set_thread_plan_mode(&child_key, true).unwrap();
        root.live.client().send(&child, "ask").unwrap();
        wait_for(&events, &child, |event| {
            matches!(event, AgentEvent::Approval { .. })
        });
        root.live.refresh();
        root.dispatch("thread.toggleChildControls").unwrap();

        let (view, cx) = cx.add_window_view(move |_, _| root);
        cx.simulate_resize(gpui::size(px(1050.), px(360.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("composer").unwrap().bottom() <= px(360.));
        cx.simulate_resize(gpui::size(px(1050.), px(850.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("child-approval").is_some());
        crate::ui::scroll_tests::assert_scrolls_sideways(cx, "child-approval-diff-lines", 0);
        let deny = cx.debug_bounds("child-approval-deny").unwrap().center();
        cx.simulate_click(deny, gpui::Modifiers::default());
        view.update(cx, |root, cx| {
            process_approval(root);
            assert_eq!(root.displayed_key(), Some(parent.clone()));
            assert_eq!(root.thread_turn_options(&child_key).plan_mode, Some(true));
            cx.notify();
        });
        wait_for(&events, &child, |event| {
            matches!(event, AgentEvent::TurnCompleted { .. })
        });
        view.update(cx, |root, cx| {
            root.live.refresh();
            root.prune_approval_answers();
            root.live.client().send(&child, "ask").unwrap();
            wait_for(&events, &child, |event| {
                matches!(event, AgentEvent::Approval { .. })
            });
            root.live.refresh();
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let allow = cx.debug_bounds("child-approval-allow").unwrap().center();
        cx.simulate_click(allow, gpui::Modifiers::default());
        view.update(cx, |root, _| {
            process_approval(root);
            assert_eq!(root.displayed_key(), Some(parent.clone()));
            assert_eq!(root.thread_turn_options(&parent).plan_mode, Some(true));
            assert_eq!(root.thread_turn_options(&child_key).plan_mode, Some(false));
        });
        wait_for(&events, &child, |event| {
            matches!(event, AgentEvent::TurnCompleted { .. })
        });
    }

    type Answers = Arc<std::sync::Mutex<Vec<(String, BTreeMap<String, Vec<String>>)>>>;

    struct QuestionAdapter(ApprovalRequest, Answers);
    struct QuestionLive(Answers, mpsc::Sender<AgentEvent>);

    impl hisyocode_core::agent::Adapter for QuestionAdapter {
        fn id(&self) -> hisyocode_core::agent::ProviderId {
            hisyocode_core::agent::ProviderId("fake".into())
        }

        fn capabilities(&self) -> hisyocode_core::agent::Capabilities {
            hisyocode_core::agent::Capabilities::all()
        }

        fn probe(&self) -> hisyocode_core::agent::Availability {
            hisyocode_core::agent::Availability::Ready {
                version: "test".into(),
            }
        }

        fn start(
            &self,
            _: hisyocode_core::agent::StartParams,
            events: mpsc::Sender<AgentEvent>,
        ) -> Result<Box<dyn hisyocode_core::agent::Live>, hisyocode_core::agent::AgentError>
        {
            events
                .send(AgentEvent::Approval {
                    request: self.0.clone(),
                })
                .unwrap();
            Ok(Box::new(QuestionLive(self.1.clone(), events)))
        }
    }

    impl hisyocode_core::agent::Live for QuestionLive {
        fn native_session_id(&self) -> Option<String> {
            None
        }
        fn send(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> {
            unreachable!()
        }
        fn steer(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> {
            unreachable!()
        }
        fn interrupt(&self) -> Result<(), hisyocode_core::agent::AgentError> {
            unreachable!()
        }
        fn respond(
            &self,
            _: &str,
            _: ApprovalDecision,
        ) -> Result<(), hisyocode_core::agent::AgentError> {
            unreachable!()
        }
        fn stop(&self) -> Result<(), hisyocode_core::agent::AgentError> {
            let _ = self.1.send(AgentEvent::Exited { code: Some(0) });
            Ok(())
        }

        fn answer_input(
            &self,
            id: &str,
            answers: &BTreeMap<String, Vec<String>>,
        ) -> Result<(), hisyocode_core::agent::AgentError> {
            self.0.lock().unwrap().push((id.into(), answers.clone()));
            Ok(())
        }
    }

    #[gpui::test]
    fn child_question_accepts_single_multiple_and_freeform_answers(cx: &mut gpui::TestAppContext) {
        let question = |id: &str, multi_select| InputQuestion {
            id: id.into(),
            header: id.into(),
            question: "どれを選びますか？".into(),
            options: ["甲", "乙"]
                .into_iter()
                .map(|label| InputOption {
                    label: label.into(),
                    description: String::new(),
                })
                .collect(),
            is_other: true,
            is_secret: false,
            multi_select,
        };
        let recorded = Answers::default();
        let adapter = QuestionAdapter(
            request(
                "ask-child",
                ApprovalKind::UserInput {
                    prompt: "質問".into(),
                    questions: vec![question("one", false), question("two", true)],
                },
            ),
            recorded.clone(),
        );
        let live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(
            adapter,
        )])));
        let (root, _, _) = fixture_with_live(live, &[None, Some(0)]);
        let parent = root.displayed_key();
        let target = root.children()[0].target.clone();
        let (view, cx) = cx.add_window_view(move |_, _| root);
        cx.simulate_resize(gpui::size(px(1050.), px(900.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("child-approval").is_some());
        view.update(cx, |root, _| {
            root.choose_child_answer(&target, "ask-child", 0, 1)
                .unwrap();
            let key = (
                RootView::child_approval_key(&target),
                "ask-child".to_owned(),
            );
            assert_eq!(root.input_answers[&key]["one"], ["乙"]);
            root.choose_child_answer(&target, "ask-child", 1, 1)
                .unwrap();
            root.choose_child_answer(&target, "ask-child", 1, 0)
                .unwrap();
            root.choose_child_answer(&target, "ask-child", 1, 1)
                .unwrap();
            assert_eq!(root.input_choices[&key].1, BTreeSet::from([0]));
            root.sync_child_answer_target();
            root.focus = Focus::ChildApprovalAnswer;
            root.insert_input(InputField::ChildApprovalAnswer, "補足");
            root.handle_key("shift-enter").unwrap();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        use gpui::InputHandler;
        let mut input = gpui::ElementInputHandler::new(gpui::Bounds::default(), view.clone());
        cx.update(|window, cx| {
            input.replace_and_mark_text_in_range(None, "にほんご", None, window, cx);
            assert!(input.marked_text_range(window, cx).is_some());
            input.replace_text_in_range(None, "日本語", window, cx);
        });
        view.update(cx, |root, _| {
            let key = (
                RootView::child_approval_key(&target),
                "ask-child".to_owned(),
            );
            assert_eq!(root.child_controls.answer_draft, "補足\n日本語");
            root.handle_key("cmd-enter").unwrap();
            process_approval(root);
            assert_eq!(root.displayed_key(), parent);
            assert!(!root.input_choices.contains_key(&key));
            assert!(!root.input_answers.contains_key(&key));
        });
        assert_eq!(
            *recorded.lock().unwrap(),
            vec![(
                "ask-child".into(),
                BTreeMap::from([
                    ("one".into(), vec!["乙".into()]),
                    ("two".into(), vec!["甲".into(), "補足\n日本語".into()]),
                ])
            )]
        );
    }

    #[gpui::test]
    fn remote_card_and_followup_send_to_child_without_switching(cx: &mut gpui::TestAppContext) {
        use std::io::{BufRead, BufReader, Read, Write};
        let home = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let (local, ids, _) = fixture(FakeScript::new("remote-fixture-native"), &[None, Some(0), Some(1)]);
        let mut root = RootView::with_sessions(Vec::new());
        root.term_base = Some(home.path().into());
        root.set_remotes(vec![hisyocode_core::links::Remote {
            id: "peer".into(),
            name: "Peer".into(),
            origin,
            token: "test".into(),
            routes: Vec::new(),
        }]);
        let mut listed = local.live.threads.clone();
        let status = listed
            .iter_mut()
            .find(|info| info.thread_id == ids[2])
            .unwrap();
        status.pending_approvals_count = 2;
        let child_events = [
            request(
                "command",
                ApprovalKind::Command {
                    command: "ls".into(),
                    cwd: "/tmp".into(),
                },
            ),
            request(
                "exit",
                ApprovalKind::Other {
                    summary: "ExitPlanMode".into(),
                },
            ),
        ]
        .into_iter()
        .enumerate()
        .map(|(index, request)| ThreadEvent {
            thread_id: ids[2].clone(),
            seq: index as u64 + 1,
            at_ms: 1,
            event: AgentEvent::Approval { request },
        })
        .collect::<Vec<_>>();
        let requests_ids = ids.clone();
        listener.set_nonblocking(true).unwrap();

        let server = std::thread::spawn(move || {
            let mut actions = Vec::new();
            while actions.len() < 6 {
                let deadline = std::time::Instant::now() + Duration::from_secs(10);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            stream.set_nonblocking(false).unwrap();
                            break stream;
                        }
                        Err(error)
                            if error.kind() == std::io::ErrorKind::WouldBlock
                                && std::time::Instant::now() < deadline =>
                        {
                            std::thread::yield_now()
                        }
                        Err(error) => panic!("RPC request missing: {error}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&mut stream);
                let mut length = None;
                loop {
                    let mut line = String::new();
                    assert!(reader.read_line(&mut line).unwrap() > 0);
                    if line == "\r\n" {
                        break;
                    }
                    if let Some((name, value)) = line.split_once(':') {
                        if name.eq_ignore_ascii_case("content-length") {
                            length = Some(value.trim().parse().unwrap());
                        }
                    }
                }
                let mut body = vec![0; length.unwrap()];
                reader.read_exact(&mut body).unwrap();
                let request: hisyocode_server::RpcRequest = serde_json::from_slice(&body).unwrap();
                use serde_json::json;
                let data = match request.method.as_str() {
                    "agent.list" => json!(listed),
                    "agent.eventsBatch" => {
                        let windows = requests_ids
                            .iter()
                            .map(|id| {
                                let events = if id == &requests_ids[2] {
                                    child_events.clone()
                                } else {
                                    Vec::new()
                                };
                                (
                                    id.0.clone(),
                                    hisyocode_server::agent_rpc::AgentEventsResult::Window(
                                        hisyocode_core::agent::EventWindow {
                                            events,
                                            truncated: false,
                                        },
                                    ),
                                )
                            })
                            .collect::<BTreeMap<_, _>>();
                        json!(windows)
                    }
                    "agent.providers" | "agent.locations" | "agent.usage" => json!([]),
                    "app.version" => json!({}),
                    _ => {
                        actions.push(request.clone());
                        json!(null)
                    }
                };
                let response = if request.body["parts"][0]["text"] == "失敗する追記" {
                    json!({"id":request.id,"body":data,"error":"追記を受け付けられません"})
                } else {
                    if request.body["resumeChild"] == true {
                        std::thread::sleep(crate::remote::IO_TIMEOUT + Duration::from_millis(200));
                    }
                    json!({"id":request.id,"body":data})
                }.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                )
                .unwrap();
            }
            actions
        });

        let remote = &mut root.remotes[0];
        let poll = remote.begin_poll(0, false).unwrap();
        let generation = poll.generation;
        let snapshot = poll.fetch().snapshot;
        assert!(snapshot.is_ok(), "{:?}", snapshot.err());
        assert!(remote.finish_poll(generation, snapshot, 0, false));
        assert_eq!(
            remote.session(&ids[2]).unwrap().parent.as_ref().unwrap().0,
            ids[1].0
        );
        let parent = remote.key(&ids[0]);
        let child = remote.key(&ids[2]);
        root.select_remote("peer".into(), ids[0].clone());
        root.set_thread_plan_mode(&child, true).unwrap();

        let (view, cx) = cx.add_window_view(move |_, _| root);
        let click = |cx: &mut gpui::VisualTestContext, selector| {
            cx.update(crate::ui_diagnostics::draw_for_bounds);
            let bounds = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} was not rendered"));
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        };
        cx.simulate_resize(gpui::size(px(1050.), px(850.)));
        click(cx, "child-approval-deny");
        view.update(cx, |root, cx| {
            process_approval(root);
            assert_eq!(root.displayed_key(), Some(parent.clone()));
            assert_eq!(root.thread_turn_options(&child).plan_mode, Some(true));
            cx.notify();
        });
        click(cx, "child-approval-always");
        view.update(cx, |root, _| {
            process_approval(root);
            assert_eq!(root.thread_turn_options(&child).plan_mode, Some(false));
            let target = root.children().into_iter().find(|entry| entry.target.key == child).unwrap().target;
            let thread = target.thread.clone();
            let set_status = |root: &mut RootView, status| {
                root.remotes[0]
                    .panel
                    .threads
                    .iter_mut()
                    .find(|info| info.thread_id == thread)
                    .unwrap()
                    .status = status;
            };
            set_status(root, SessionStatus::Running);
            edit_child(root, target, "追記");
            root.handle_key("ctrl-s").unwrap();
            root.handle_key("ctrl-shift-enter").unwrap();
            assert_eq!(root.child_controls.followup_draft, "追記");
            root.handle_key("ctrl-enter").unwrap();
            assert_eq!(root.displayed_key(), Some(parent.clone()));
            assert!(!root.child_followup_open());
            assert_eq!(root.input_target(), Some(InputField::Composer));
            assert_eq!(root.queue.list(&child)[0].text, "追記");
            root.queue.enqueue(child.clone(), "失敗する追記", 2).unwrap();
            assert!(!root.flush_remote_child_queue());
            set_status(root, SessionStatus::Idle);
            assert!(root.flush_remote_child_queue());
            let stale = root.remotes[0].begin_poll(1_000, false).unwrap();
            let drain = |root: &mut RootView| {
                let deadline = std::time::Instant::now() + Duration::from_secs(5);
                while root.child_controls.remote_queue_send.is_some() {
                    root.flush_remote_child_queue();
                    assert!(std::time::Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(1));
                }
            };
            drain(root);
            assert_eq!(root.queue.list(&child)[0].text, "失敗する追記");
            assert!(!root.flush_remote_child_queue());
            let generation = stale.generation;
            assert!(root.remotes[0].finish_poll(generation, stale.fetch().snapshot, 1_000, false));
            assert!(!root.flush_remote_child_queue());
            let fresh = root.remotes[0].begin_poll(2_000, false).unwrap();
            let generation = fresh.generation;
            assert!(root.remotes[0].finish_poll(generation, fresh.fetch().snapshot, 2_000, false));
            set_status(root, SessionStatus::Running);
            assert!(!root.flush_remote_child_queue());
            set_status(root, SessionStatus::Idle);
            assert!(root.flush_remote_child_queue());
            drain(root);
            assert!(root.queue.threads[&child].held);
            assert_eq!(root.thread_errors[&parent], "追記を受け付けられません");
            assert!(!root.thread_errors.contains_key(&child));
            let direct_parent = root.remotes[0].key(&ids[1]);
            assert!(!root.thread_errors.contains_key(&direct_parent));
            root.select_remote("peer".into(), ids[2].clone());
            let failure = root.queue.list(&child)[0].clone();
            root.finish_child_queue_delivery(failure, direct_parent.clone(), None, Err("再送失敗".into()));
            assert_eq!(root.thread_errors[&direct_parent], "再送失敗");
            root.select_remote("peer".into(), ids[0].clone());
        });
        click(cx, "child-queue-resume");
        view.update(cx, |root, _| {
            assert!(!root.queue.threads[&child].held);
            assert_eq!(root.displayed_key(), Some(parent.clone()));
        });
        click(cx, "child-queue-delete");
        view.update(cx, |root, _| {
            assert!(root.queue.list(&child).is_empty());
            let target = root.children().into_iter().find(|entry| entry.target.key == child).unwrap().target;
            edit_child(root, target, "書きかけの追記");
            root.select_remote("peer".into(), ids[2].clone());
            assert_eq!(root.input_target(), Some(InputField::Composer));
            root.type_text("別の会話");
            assert_eq!(root.composer.draft, "別の会話");
            root.select_remote("peer".into(), ids[0].clone());
            root.remotes[0].panel.threads.iter_mut()
                .find(|info| info.thread_id == ids[2]).unwrap().status = SessionStatus::Exited { code: Some(0) };
            root.queue.enqueue(child.clone(), "停止中の子に追記", 3).unwrap();
            assert!(!root.queue.threads[&child].held);
        });
        click(cx, "child-queue-resume");
        view.update(cx, |root, _| {
            wait_for_child_prompt_jobs(root);
            assert!(root.queue.list(&child).is_empty());
            assert!(!root.thread_errors.contains_key(&parent));
            assert_eq!(root.displayed_key(), Some(parent.clone()));
            let target = root.children().into_iter().find(|entry| entry.target.key == child).unwrap().target;
            root.stop_child(&target).unwrap();
        });

        let requests = server.join().unwrap();
        for request in &requests {
            assert_eq!(request.body["threadId"], ids[2].0);
        }
        assert_eq!(requests[0].method, "agent.approve");
        assert_eq!(requests[0].body["approvalId"], "command");
        assert_eq!(requests[0].body["decision"], "decline");
        assert_eq!(requests[1].method, "agent.approve");
        assert_eq!(requests[1].body["approvalId"], "exit");
        assert_eq!(requests[1].body["decision"], "accept_for_session");
        assert_eq!(requests[2].method, "agent.sendPrompt");
        assert_eq!(requests[2].body["parts"][0]["text"], "追記");
        assert_eq!(requests[2].body["options"]["planMode"], false);
        assert_eq!(requests[3].body["parts"][0]["text"], "失敗する追記");
        assert_eq!(requests[4].method, "agent.sendPrompt");
        assert_eq!(requests[4].body["resumeChild"], true);
        assert_eq!(requests[4].body["options"]["planMode"], false);
        assert_eq!(requests[4].body["parts"][0]["text"], "停止中の子に追記");
        assert_eq!(requests[5].method, "agent.stop");
    }

    struct FollowUpAdapter {
        provider: &'static str,
        started: mpsc::Sender<(mpsc::Sender<AgentEvent>, Arc<std::sync::atomic::AtomicBool>)>,
        sent: mpsc::Sender<hisyocode_core::agent::TurnOptions>,
    }

    struct FollowUpLive {
        events: mpsc::Sender<AgentEvent>,
        busy: Arc<std::sync::atomic::AtomicBool>,
        sent: mpsc::Sender<hisyocode_core::agent::TurnOptions>,
    }

    impl hisyocode_core::agent::Adapter for FollowUpAdapter {
        fn id(&self) -> hisyocode_core::agent::ProviderId {
            hisyocode_core::agent::ProviderId(self.provider.into())
        }

        fn capabilities(&self) -> hisyocode_core::agent::Capabilities {
            hisyocode_core::agent::Capabilities {
                steer: false,
                mid_turn_prompt: false,
                ..hisyocode_core::agent::Capabilities::all()
            }
        }

        fn probe(&self) -> hisyocode_core::agent::Availability {
            hisyocode_core::agent::Availability::Ready {
                version: "test".into(),
            }
        }

        fn start(
            &self,
            params: hisyocode_core::agent::StartParams,
            events: mpsc::Sender<AgentEvent>,
        ) -> Result<Box<dyn hisyocode_core::agent::Live>, hisyocode_core::agent::AgentError>
        {
            let busy = params.initial_prompt.as_deref() == Some("委譲");
            events
                .send(AgentEvent::Started {
                    native_session_id: "followup-native".into(),
                    model: "fake".into(),
                })
                .unwrap();
            if busy {
                events
                    .send(AgentEvent::TurnStarted {
                        turn_id: "active".into(),
                    })
                    .unwrap();
            }
            let busy = Arc::new(std::sync::atomic::AtomicBool::new(busy));
            self.started.send((events.clone(), busy.clone())).unwrap();
            Ok(Box::new(FollowUpLive {
                events,
                busy,
                sent: self.sent.clone(),
            }))
        }
    }

    impl hisyocode_core::agent::Live for FollowUpLive {
        fn native_session_id(&self) -> Option<String> {
            Some("followup-native".into())
        }

        fn send(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> {
            if self.busy.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(hisyocode_core::agent::AgentError::Rejected {
                    message: "a prompt is already active".into(),
                });
            }
            Ok(())
        }

        fn send_prompt_with_options(
            &self,
            _: &[hisyocode_core::agent::PromptPart],
            options: &hisyocode_core::agent::TurnOptions,
        ) -> Result<(), hisyocode_core::agent::AgentError> {
            self.send("")?;
            self.sent.send(options.clone()).unwrap();
            Ok(())
        }

        fn steer(&self, _: &str) -> Result<(), hisyocode_core::agent::AgentError> {
            unreachable!()
        }
        fn interrupt(&self) -> Result<(), hisyocode_core::agent::AgentError> {
            unreachable!()
        }
        fn respond(
            &self,
            _: &str,
            _: ApprovalDecision,
        ) -> Result<(), hisyocode_core::agent::AgentError> {
            unreachable!()
        }
        fn stop(&self) -> Result<(), hisyocode_core::agent::AgentError> {
            let _ = self.events.send(AgentEvent::Exited { code: Some(0) });
            Ok(())
        }
    }

    #[test]
    fn busy_acp_child_is_queued_and_stopped_child_resumes_in_plan_mode() {
        use hisyocode_core::agent::{CodexSpeed, TurnOptions};
        for (provider, stopped, cold, queued) in [
            ("codex", false, false, false),
            ("codex", true, false, false),
            ("codex", true, true, true),
            ("agy", true, true, false),
            ("grok", true, false, false),
            ("devin", true, false, false),
            ("registered-acp", true, false, false),
        ] {
            let home = tempfile::tempdir().unwrap();
            let (started, launches) = mpsc::channel();
            let (sent, sends) = mpsc::channel();
            let live = LivePanel::new(Box::new(crate::live::LocalAgent::new(vec![Arc::new(
                FollowUpAdapter { provider, started, sent },
            )])));
            let (mut root, ids, events) = fixture_with_live(live, &[None, Some(0)]);
            let child = &ids[1];
            if provider != "codex" {
                use hisyocode_core::session::AgentKind;
                let session = root.list.sessions.iter_mut().find(|session| session.id.0 == child.0).unwrap();
                session.agent = match provider {
                    "grok" => AgentKind::Grok,
                    "devin" => AgentKind::Devin,
                    _ => AgentKind::Other(provider.into()),
                };
                assert!(!root.resumable(&root.children()[0].target.key));
            }
            let parent = root.displayed_key();
            let (_, _) = launches.recv_timeout(Duration::from_secs(5)).unwrap();
            let (child_events, busy) = launches.recv_timeout(Duration::from_secs(5)).unwrap();
            root.term_base = Some(home.path().into());
            let target = root.children()[0].target.clone();
            let expected = TurnOptions {
                plan_mode: Some(true),
                model: Some("test-model".into()),
                effort: Some("high".into()),
                service_tier: Some(CodexSpeed::Priority),
                ..TurnOptions::default()
            };
            root.turn_options
                .insert(target.key.clone(), expected.clone());
            if stopped {
                event_replay::append(
                    home.path(),
                    &ThreadEvent {
                        thread_id: child.clone(),
                        seq: 1,
                        at_ms: 1,
                        event: AgentEvent::Started {
                            native_session_id: "followup-native".into(),
                            model: "fake".into(),
                        },
                    },
                )
                .unwrap();
                root.live.client().stop(child).unwrap();
                wait_for(&events, child, |event| {
                    matches!(event, AgentEvent::Exited { .. })
                });
                if cold {
                    root.live
                        .supervisor_handle()
                        .unwrap()
                        .forget(child)
                        .unwrap();
                }
                root.live.refresh();
            } else {
                assert_eq!(
                    root.live.supervisor_handle().unwrap().status(child),
                    Some(SessionStatus::Running)
                );
                assert!(
                    root.live
                        .client()
                        .send(child, "追記")
                        .unwrap_err()
                        .contains("a prompt is already active")
                );
            }
            let key = target.key;
            let reloaded_target = root.children()[0].target.clone();
            if queued {
                root.queue.enqueue(key.clone(), "追記", 1).unwrap();
                let parent = parent.as_ref().unwrap();
                root.thread_errors.insert(parent.clone(), "前の配送エラー".into());
                assert!(!root.try_start_queue_send(&key).unwrap());
                root.resume_child_queue(&key).unwrap();
                assert!(root.child_queue_resume_pending(&key));
                assert!(!root.try_start_queue_send(&key).unwrap());
                wait_for_child_prompt_jobs(&mut root);
                assert!(root.queue.list(&key).is_empty());
                assert!(!root.thread_errors.contains_key(parent));
            } else {
                edit_child(&mut root, reloaded_target, "追記");
                root.handle_key("ctrl-enter").unwrap();
                wait_for_child_prompt_jobs(&mut root);
            }
            if !stopped {
                assert_eq!(root.queue.list(&key)[0].text, "追記");
                assert!(!root.try_start_queue_send(&key).unwrap());
                assert!(sends.try_recv().is_err());
                busy.store(false, std::sync::atomic::Ordering::SeqCst);
                child_events
                    .send(AgentEvent::TurnCompleted {
                        turn_id: "active".into(),
                        outcome: TurnOutcome::Completed,
                    })
                    .unwrap();
                wait_for(&events, child, |event| {
                    matches!(event, AgentEvent::TurnCompleted { .. })
                });
                assert!(root.try_start_queue_send(&key).unwrap());
                super::super::refresh::wait_agent_jobs(&mut root);
                assert!(root.queue.list(&key).is_empty());
            }
            let actual = sends.recv_timeout(Duration::from_secs(5)).unwrap();
            assert_eq!(actual.plan_mode, expected.plan_mode);
            assert_eq!(actual.model, expected.model);
            assert_eq!(actual.effort, expected.effort);
            assert_eq!(actual.service_tier, expected.service_tier);
            assert_eq!(root.displayed_key(), parent);
            assert!(!root.child_followup_open());
            assert!(root.live.supervisor_handle().unwrap().list().iter().any(
                |info| info.thread_id == *child
                    && info.delegated
                    && info.parent.as_ref() == Some(&ids[0])
            ));
        }
    }

    #[test]
    fn stop_one_or_all_descendants_without_stopping_parent() {
        use hisyocode_core::agent::{ProviderId, delegate::RemoteDelegation};
        let (mut root, ids, events) = fixture(
            FakeScript::new("stop-child-native"),
            &[None, Some(0), Some(0), Some(1)],
        );
        let parent = root.displayed_key();
        let target = root
            .children()
            .into_iter()
            .find(|child| child.target.thread == ids[2])
            .unwrap()
            .target;
        let supervisor = root.live.supervisor_handle().unwrap();
        let grandchild_link = RemoteDelegation {
            parent_key: ThreadKey(format!("codex/{}", ids[2].0)), parent_remote: None,
            parent_thread: ids[2].clone(), child_key: ThreadKey("codex/grandchild".into()),
            child_remote: None, child_thread: ThreadId("grandchild".into()), target_label: "手元".into(), launch_route: None,
            provider: ProviderId("codex".into()), model: None, cwd: std::env::current_dir().unwrap(),
            branch: None, created_at: 0, delivered: false, work_split_attempt: None,
        };
        root.remote_delegations.push(grandchild_link.clone());
        root.stop_child(&target).unwrap();
        assert!(root.remote_delegations[0].delivered);
        root.drive_delegation_watches();
        assert!(root.remote_delegations[0].delivered);
        wait_for(&events, &ids[2], |event| {
            matches!(event, AgentEvent::Exited { .. })
        });
        for index in [0, 1, 3] {
            assert!(!supervisor.status(&ids[index]).unwrap().is_exited());
        }
        root.live.refresh();
        root.dispatch("thread.stopChildren").unwrap();
        wait_for_stops(&mut root);
        for index in [1, 3] {
            assert!(supervisor.status(&ids[index]).unwrap().is_exited());
        }
        assert!(!supervisor.status(&ids[0]).unwrap().is_exited());
        assert_eq!(root.displayed_key(), parent);
    }

    #[test]
    fn stopping_parent_also_stops_descendants_even_after_parent_exit() {
        for parent_exited in [false, true] {
            let (mut root, ids, events) = fixture(
                FakeScript::new("stop-parent-native"),
                &[None, Some(0), Some(1)],
            );
            if parent_exited {
                root.live.client().stop(&ids[0]).unwrap();
                wait_for(&events, &ids[0], |event| {
                    matches!(event, AgentEvent::Exited { .. })
                });
                root.live.refresh();
            }
            let parent = root.displayed_key();
            root.dispatch("thread.stop").unwrap();
            wait_for_stops(&mut root);
            assert!(ids.iter().all(|id| {
                root.live
                    .supervisor_handle()
                    .unwrap()
                    .status(id)
                    .unwrap()
                    .is_exited()
            }));
            assert_eq!(root.displayed_key(), parent);
        }
    }

    #[test]
    fn stopping_parent_does_not_advance_another_parents_pending_child_revision() {
        let (mut root, ids, _) = fixture(FakeScript::new("local-native"), &[None, None]);
        let parent = root.displayed_key().unwrap();
        let other = ThreadKey::of(&root.list.sessions[1]);
        root.child_controls.pending_remote_stops.insert(
            ("peer-q".into(), "child-q".into()),
            PendingRemoteStop { parent: other, job: None, last_attempt: None },
        );
        root.control_thread_with_children(true).unwrap();
        assert_eq!(root.delegation_stop_revisions.get(&ThreadKey("@peer-q:child-q".into())), None);
        assert!(root.delegation_stop_revisions[&parent] > 0);
        assert!(!root.child_controls.pending_remote_stops.is_empty());
        assert_eq!(ids.len(), 2);
    }

    #[test]
    fn followup_clears_editor_before_running_beside_manual_jobs_and_restores_on_error() {
        let (mut root, ids, events) =
            fixture(FakeScript::new("async-followup-native"), &[None, Some(0)]);
        let target = root.children()[0].target.clone();
        root.desktop_services = true;
        root.manual_job_busy = true;
        root.serial_command("project.action.run", || Ok(()), |_, _| Ok(())).unwrap();

        edit_child(&mut root, target.clone(), "追記");
        root.handle_key("enter").unwrap();
        assert!(root.child_controls.followup_draft.is_empty());
        assert!(!root.child_followup_open());
        let _ = root.handle_key("enter");
        assert_eq!(root.child_controls.followup_sends.len(), 1);
        wait_for_child_prompt_jobs(&mut root);
        wait_for(&events, &ids[1], |event| {
            matches!(event, AgentEvent::Item { kind: hisyocode_core::agent::ItemKind::UserMessage, text, .. } if text == "追記")
        });
        assert_eq!(root.manual_jobs.len(), 1);
        assert_eq!(root.manual_jobs[0].0, "project.action.run");
        assert!(root.manual_job_busy);
        wait_for(&events, &ids[1], |event| matches!(event, AgentEvent::TurnCompleted { .. }));

        root.turn_options.insert(target.key.clone(), hisyocode_core::agent::TurnOptions {
            effort: Some("unsupported".into()),
            ..Default::default()
        });
        let parent = root.child_parent_key().unwrap();
        edit_child(&mut root, target.clone(), "  復元する追記  ");
        root.handle_key("enter").unwrap();
        assert!(root.child_controls.followup_draft.is_empty());
        wait_for_child_prompt_jobs(&mut root);
        assert_eq!(root.child_controls.followup_draft, "  復元する追記  ");
        assert!(root.child_followup_open());
        assert!(root.child_controls.followup_target.as_ref().unwrap().child == target);
        assert!(root.thread_errors[&parent].contains("追記できませんでした"));
    }

    #[test]
    fn selection_clears_drafts_and_late_send_keeps_reopened_editor() {
        let (mut root, ids, _) = fixture(
            FakeScript::new("late-child-followup-native"),
            &[None, Some(0), None, Some(2)],
        );
        let parent = root.displayed_key().unwrap();
        let other = root.children()[0].target.key.clone();
        let target = root.children()[0].target.clone();
        root.desktop_services = true;
        root.turn_options.insert(target.key.clone(), hisyocode_core::agent::TurnOptions {
            effort: Some("unsupported".into()),
            ..Default::default()
        });
        edit_child(&mut root, target.clone(), "同じ追記");
        root.child_controls.answer_target = Some((target.key.clone(), "ask".into()));
        root.child_controls.answer_draft = "古い回答".into();
        root.send_child_followup().unwrap();
        root.select_key(&other);
        assert_eq!(root.input_target(), Some(InputField::Composer));
        root.type_text("切り替え先の下書き");
        assert_eq!(root.composer.draft, "切り替え先の下書き");
        assert!(root.child_controls.followup_draft.is_empty());
        assert!(root.child_controls.answer_draft.is_empty());
        assert!(root.child_controls.answer_target.is_none());
        assert!(!root.child_followup_open());
        let another = ThreadKey::of(
            root.list
                .sessions
                .iter()
                .find(|session| session.id.0 == ids[2].0)
                .unwrap(),
        );
        root.select_key(&another);
        let another_target = root.children()[0].target.clone();
        edit_child(&mut root, another_target, "別の追記");
        wait_for_child_prompt_jobs(&mut root);
        assert_eq!(root.displayed_key(), Some(another));
        assert_eq!(root.child_controls.followup_draft, "別の追記");
        assert!(root.thread_errors[&parent].contains("追記できませんでした"));
        assert_eq!(root.child_controls.failed_followup_drafts[&target.key], "同じ追記");

        root.select_key(&parent);
        edit_child(&mut root, target.clone(), "別の初期文面");
        assert_eq!(root.child_controls.followup_draft, "同じ追記");
        root.send_child_followup().unwrap();
        root.close_child_followup();
        edit_child(&mut root, target, "同じ追記");
        wait_for_child_prompt_jobs(&mut root);
        assert_eq!(root.child_controls.followup_draft, "同じ追記");
        assert!(root.child_followup_open());

        root.turn_options.clear();
        root.send_child_followup().unwrap();
        wait_for_child_prompt_jobs(&mut root);
        assert!(!root.child_followup_open());
        assert_eq!(root.input_target(), Some(InputField::Composer));
        root.type_text("親への入力");
        assert!(root.composer.draft.ends_with("親への入力"));
    }

    #[gpui::test]
    fn failed_followup_keeps_its_draft_when_another_child_is_open(_cx: &mut gpui::TestAppContext) {
        let (mut root, _, _) = fixture(
            FakeScript::new("same-parent-child-followup-native"),
            &[None, Some(0), Some(0)],
        );
        let parent = root.displayed_key().unwrap();
        let children = root.children();
        assert_eq!(children.len(), 2);
        let failed = children[0].target.clone();
        let other = children[1].target.clone();
        root.turn_options.insert(failed.key.clone(), hisyocode_core::agent::TurnOptions {
            effort: Some("unsupported".into()),
            ..Default::default()
        });

        edit_child(&mut root, failed.clone(), "失敗した子の文面");
        root.send_child_followup().unwrap();
        edit_child(&mut root, other, "別の子の文面");
        wait_for_child_prompt_jobs(&mut root);

        assert_eq!(root.child_controls.followup_draft, "別の子の文面");
        assert_eq!(root.child_controls.failed_followup_drafts[&failed.key], "失敗した子の文面");
        assert!(root.thread_errors[&parent].contains("追記できませんでした"));
        edit_child(&mut root, failed, "初期文面");
        assert_eq!(root.child_controls.followup_draft, "失敗した子の文面");
    }

    #[test]
    fn native_forks_and_transfers_are_excluded_from_both_group_stops() {
        let home = tempfile::tempdir().unwrap();
        for command in ["thread.stop", "thread.stopChildren"] {
            let (mut root, ids, _) =
                fixture(FakeScript::new("fork-native"), &[None, Some(0), None]);
            let supervisor = root.live.supervisor_handle().unwrap();
            let (provider, mut params, _) = supervisor.start_meta(&ids[0]).unwrap();
            params.fork_from_native_id = Some("fork-native".into());
            let fork = supervisor
                .fork_owned(home.path(), &provider, params, ids[0].clone(), "分岐".into(), None)
                .unwrap();
            let mut fork_row = session(&fork.0, "分岐", TurnStatus::Completed);
            let parent_id = root.list.selected_session().unwrap().id.clone();
            fork_row.parent = Some(parent_id.clone());
            let mut rows = root.list.sessions.clone();
            rows.push(fork_row);
            let transfer = &mut rows[2];
            transfer.parent = Some(parent_id);
            let parent = root.displayed_key().unwrap();
            root.sidebar
                .store
                .set_parent(ThreadKey::of(transfer), Some(parent.clone()), 1);
            root.list = crate::session_list::SessionList::new(rows);
            root.select_key(&parent);
            root.live.refresh();
            assert_eq!(
                root.children()
                    .iter()
                    .map(|child| &child.target.thread)
                    .collect::<Vec<_>>(),
                [&ids[1]]
            );

            root.desktop_services = true;
            root.manual_job_busy = true;
            root.dispatch(command).unwrap();
            assert!(root.manual_jobs.is_empty());
            assert!(root.thread_controls.contains_key(&(ids[1].0.clone(), true)));
            assert_eq!(
                root.thread_controls.contains_key(&(ids[0].0.clone(), true)),
                command == "thread.stop"
            );
            root.dispatch("thread.stopChildren")
                .unwrap_or_else(|error| {
                    assert_eq!(error, "実行中の子スレッドはありません");
                });
            wait_for_stops(&mut root);
            assert!(supervisor.status(&ids[1]).unwrap().is_exited());
            assert!(!supervisor.status(&fork).unwrap().is_exited());
            assert!(!supervisor.status(&ids[2]).unwrap().is_exited());
            assert_eq!(
                supervisor.status(&ids[0]).unwrap().is_exited(),
                command == "thread.stop"
            );
        }
    }

    #[test]
    fn new_approval_keeps_the_active_secret_answer_and_isolates_parent_input() {
        let (mut root, ids, _) =
            fixture(FakeScript::new("secret-child"), &[None, Some(0), Some(0)]);
        root.live.pending.push((ids[1].clone(), secret_question()));
        root.sync_child_answer_target();
        root.composer.set_draft("親の下書き");
        root.focus = Focus::ChildApprovalAnswer;
        root.type_text("秘密の下書き");
        root.live.pending.push((
            ids[2].clone(),
            request(
                "new",
                ApprovalKind::Other {
                    summary: "確認".into(),
                },
            ),
        ));
        let mut rows = root.list.sessions.clone();
        rows[2].updated_at = Some(100);
        root.list.sessions = rows;
        assert_eq!(root.children()[0].target.thread, ids[2]);
        root.sync_child_answer_target();
        assert_eq!(root.current_child_question().unwrap().0.thread, ids[1]);
        assert_eq!(root.focus, Focus::ChildApprovalAnswer);
        assert!(root.child_answer_secret());
        assert_eq!(root.child_controls.answer_draft, "秘密の下書き");
        for stroke in ["ctrl-shift-enter", "ctrl-s"] {
            root.handle_key(stroke).unwrap();
        }
        assert_eq!(root.child_controls.answer_draft, "秘密の下書き");

        root.live.pending.remove(0);
        root.sync_child_answer_target();
        assert_eq!(
            root.child_controls.active_approval.as_ref().unwrap().1,
            "new"
        );
        assert_eq!(root.focus, Focus::List);
        assert!(root.child_controls.answer_draft.is_empty());
        assert_eq!(root.input_target(), None);
        root.type_text("続きの入力");
        for stroke in [
            "enter",
            "ctrl-enter",
            "cmd-enter",
            "ctrl-shift-enter",
            "ctrl-s",
            "backspace",
        ] {
            root.handle_key(stroke).unwrap();
        }
        assert_eq!(root.composer.draft, "親の下書き");
        assert!(root.local_jobs.is_empty());
        let other = ThreadKey::of(&root.list.sessions[2]);
        root.select_key(&other);
        assert!(!root.child_controls.returned_to_list);
        assert_eq!(root.input_target(), Some(InputField::Composer));
        root.type_text("別の会話への入力");
        assert_eq!(root.composer.draft, "別の会話への入力");
    }

    fn secret_question() -> ApprovalRequest {
        request(
            "secret",
            ApprovalKind::UserInput {
                prompt: "質問".into(),
                questions: vec![InputQuestion {
                    id: "0".into(),
                    header: "入力".into(),
                    question: "値は？".into(),
                    options: Vec::new(),
                    is_secret: true,
                    is_other: true,
                    multi_select: false,
                }],
            },
        )
    }

    #[test]
    fn approval_and_reply_failures_are_shown_on_the_parent() {
        for request in [
            secret_question(),
            request(
                "missing",
                ApprovalKind::Other {
                    summary: "確認".into(),
                },
            ),
        ] {
            let (mut root, ids, _) = fixture(FakeScript::new("approval-failure"), &[None, Some(0)]);
            let parent = root.displayed_key().unwrap();
            let id = request.id.clone();
            let question = matches!(request.kind, ApprovalKind::UserInput { .. });
            // The last UI snapshot contains a request which the supervisor no longer has.
            root.live.pending.push((ids[1].clone(), request));
            let target = root.children()[0].target.clone();
            if question {
                root.sync_child_answer_target();
                root.focus = Focus::ChildApprovalAnswer;
                root.type_text("秘密");
                root.handle_key("ctrl-enter").unwrap();
            } else {
                root.decide_child_approval(&target, &id, ApprovalDecision::Accept)
                    .unwrap();
            }
            root.live.client().stop(&ids[1]).unwrap();
            process_approval(&mut root);
            assert_eq!(root.displayed_key(), Some(parent.clone()));
            let error = root
                .shown_error()
                .expect("the parent shows the failed child operation");
            assert_eq!(&root.thread_errors[&parent], error);
            assert!(!error.contains("秘密"));
            assert!(!root.approval_hidden(&RootView::child_approval_key(&target), &id));
        }
    }

    #[test]
    fn local_graph_combines_turn_links_and_provider_segments_and_excludes_transfers() {
        use hisyocode_core::provider_switch::{SwitchChain, SwitchSegment};
        let mut parent = session("parent", "親", TurnStatus::Completed);
        let mut segment = session("segment", "切り替え先", TurnStatus::Completed);
        let mut child = session("child", "子", TurnStatus::Completed);
        let via_turn = session("via-turn", "履歴からの子", TurnStatus::Completed);
        let mut via_meta = session("via-meta", "引き継ぎ先", TurnStatus::Completed);
        via_meta.parent = Some(via_turn.id.clone());
        let mut deleted = session("deleted", "削除済み", TurnStatus::Completed);
        parent.parent = Some(via_meta.id.clone());
        child.parent = Some(segment.id.clone());
        segment.parent = Some(parent.id.clone());
        deleted.parent = Some(parent.id.clone());
        segment.turns[0].items.push(TurnItem::Subagent {
            child: via_turn.id.clone(),
        });
        let parent_key = ThreadKey::of(&parent);
        let child_key = ThreadKey::of(&child);
        let via_turn_key = ThreadKey::of(&via_turn);
        let via_meta_key = ThreadKey::of(&via_meta);
        let deleted_key = ThreadKey::of(&deleted);
        let segment_key = ThreadKey::of(&segment);
        let unrelated = session("unrelated", "子なし", TurnStatus::Completed);
        let unrelated_key = ThreadKey::of(&unrelated);
        let mut root =
            RootView::with_sessions(vec![parent, segment, child, via_turn, via_meta, deleted, unrelated]);
        root.sidebar
            .store
            .set_parent(via_meta_key.clone(), Some(via_turn_key.clone()), 1);
        root.sidebar.store.delete(deleted_key, 1);
        root.provider_switch.store.chains.insert(
            parent_key.clone(),
            SwitchChain {
                anchor: parent_key.clone(),
                segments: [parent_key.clone(), segment_key]
                    .into_iter()
                    .map(|key| SwitchSegment {
                        key,
                        provider: "codex".into(),
                        model: None,
                        started_at: None,
                    })
                    .collect(),
                pending: None,
            },
        );
        root.select_key(&parent_key);
        let children: BTreeSet<_> = root
            .children()
            .into_iter()
            .map(|child| child.target.key)
            .collect();
        assert_eq!(children, BTreeSet::from([child_key, via_turn_key]));
        root.select_key(&unrelated_key);
        assert!(!root.has_local_child_link(&unrelated_key));
        assert!(root.children().is_empty());
    }
}
