use std::collections::HashMap;

use hisyocode_core::agent::ThreadInfo;
use hisyocode_core::{project_meta, workspaces::Workspaces};
use hisyocode_server::phone_sidebar::{LaunchProject, SidebarGroup, SidebarSection, SidebarSnapshot, SidebarThread};

use super::*;
use crate::session_list::AttentionReason;

#[derive(Default)]
pub(super) struct SidebarIndex {
    pub layout: SidebarLayout,
    /// 絞り込み中だけ入る、デスクトップの一覧に出す分。スマホや未読の数には使わない。
    filtered: Option<SidebarLayout>,
    pub statuses: SidebarStatuses,
    pub project_pins: BTreeSet<String>,
    membership: BTreeMap<ThreadKey, (String, String)>,
    /// 別のフォルダやワークスペースから、始めた側の下に並べたスレッド。
    pub adopted: BTreeSet<ThreadKey>,
    groups: Vec<(String, String)>,
    host_pins: bool,
    pub owned_revision: (u64, u64),
    unread: std::cell::RefCell<Option<(u64, SidebarUnread)>>,
    phone_view: std::cell::RefCell<Option<PhoneView>>,
}

struct PhoneView {
    unread: u64,
    models: u64,
    defaults: hisyocode_core::defaults::Defaults,
    rail: bool,
    show_working: bool,
    open_children: BTreeMap<ThreadKey, bool>,
    collapsed_sections: BTreeSet<String>,
    archive_expanded: bool,
    project_starts: BTreeSet<(hisyocode_core::work_split::UuidString, hisyocode_core::work_split::UuidString)>,
}

#[derive(Default)]
pub(super) struct SidebarUnread {
    pub total: u64,
    pub workspaces: u64,
    pub sections: BTreeMap<String, u64>,
    pub groups: BTreeMap<String, u64>,
    pub children: BTreeMap<ThreadKey, u64>,
}

impl SidebarUnread {
    fn count(layout: &SidebarLayout, unread: &BTreeSet<ThreadKey>) -> Self {
        let (sections, parents, _) = layout;
        let mut counts = Self::default();
        if unread.is_empty() {
            return counts;
        }
        let section_of: BTreeMap<_, _> = sections.iter().flat_map(|(name, _, keys)| {
            keys.iter().map(move |key| (key, name))
        }).collect();
        for key in unread {
            let Some(mut section) = section_of.get(key) else { continue };
            let mut child = key;
            while let Some(parent) = parents.get(child) {
                *counts.children.entry(parent.clone()).or_default() += 1;
                child = parent;
            }
            if let Some(parent_section) = section_of.get(child) {
                section = parent_section;
            }
            counts.total += 1;
            *counts.sections.entry((*section).clone()).or_default() += 1;
            if let Some(group) = super::workspaces::sidebar_group(section) {
                *counts.groups.entry(group.to_owned()).or_default() += 1;
                if group.starts_with("workspace:") {
                    counts.workspaces += 1;
                }
            }
        }
        counts
    }
}

impl SidebarIndex {
    pub(super) fn agent_project_group(&self, key: &ThreadKey) -> Option<&str> {
        let (group, _) = self.membership.get(key)?;
        projects::is_group(group).then_some(group)
    }

    /// デスクトップの一覧に出す分。
    pub(super) fn view(&self) -> &SidebarLayout {
        self.filtered.as_ref().unwrap_or(&self.layout)
    }

    pub(super) fn unread(&self, state: &super::unread::Unread) -> std::cell::Ref<'_, SidebarUnread> {
        if self.unread.borrow().as_ref().is_none_or(|(revision, _)| *revision != state.revision) {
            *self.unread.borrow_mut() = Some((state.revision, SidebarUnread::count(&self.layout, state.threads())));
        }
        std::cell::Ref::map(self.unread.borrow(), |cached| &cached.as_ref().unwrap().1)
    }
}

#[derive(Default)]
pub(super) struct SidebarStatuses {
    rows: BTreeMap<ThreadKey, RowStatus>,
    pending: BTreeSet<ThreadKey>,
    /// 自分で始めたスレッドを子に持つ行。閉じるまで開いて出す。
    launchers: BTreeSet<ThreadKey>,
}

impl SidebarStatuses {
    pub fn opens(&self, key: &ThreadKey, children: &[ThreadKey]) -> bool {
        self.launchers.contains(key)
            || children.iter().any(|child| matches!(self.get(child), RowStatus::Attention(_)))
    }

    pub fn build(
        children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
        own: &BTreeMap<ThreadKey, RowStatus>,
    ) -> Self {
        let mut index = Self::default();
        for key in own.keys() {
            index.visit(key, children, own);
        }
        index
    }

    fn visit(
        &mut self,
        key: &ThreadKey,
        children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
        own: &BTreeMap<ThreadKey, RowStatus>,
    ) -> RowStatus {
        if let Some(status) = self.rows.get(key) {
            return *status;
        }
        let mut status = own.get(key).copied().unwrap_or(RowStatus::Completed);
        let mut pending = matches!(
            status,
            RowStatus::Attention(AttentionReason::Pending { .. })
        );
        for child in children.get(key).into_iter().flatten() {
            let child_status = self.visit(child, children, own);
            if child_status.priority() < status.priority() {
                status = child_status;
            }
            pending |= self.pending.contains(child);
        }
        if pending {
            self.pending.insert(key.clone());
        }
        self.rows.insert(key.clone(), status);
        status
    }

    pub fn get(&self, key: &ThreadKey) -> RowStatus {
        self.rows.get(key).copied().unwrap_or(RowStatus::Completed)
    }

    pub fn pending(&self, key: &ThreadKey) -> bool {
        self.pending.contains(key)
    }
}

#[derive(PartialEq)]
pub(super) struct SidebarRequest {
    owned_revision: (u64, u64),
    remotes: Vec<(String, u64)>,
    live: Vec<ThreadInfo>,
    pending: Vec<(ThreadId, ApprovalRequest)>,
    mode: ListMode,
    sort: hisyocode_core::sidebar_layout::ThreadSort,
    filter: super::SidebarFilter,
    workspaces: Workspaces,
    agent_projects: Arc<projects::Projects>,
    active_segments: BTreeMap<ThreadKey, ThreadKey>,
    launchers: BTreeMap<ThreadKey, ThreadKey>,
    owned_aliases: BTreeMap<ThreadKey, ThreadKey>,
    fresh_projects: BTreeMap<ThreadKey, hisyocode_core::work_split::UuidString>,
    projects: project_meta::Store,
    project_order: Vec<String>,
    meta: threads::MetaStore,
    expired_snoozes: usize,
    fresh_workspaces: BTreeMap<ThreadKey, u64>,
    unread: BTreeSet<ThreadKey>,
}

impl SidebarRequest {
    pub(super) fn capture(root: &RootView) -> Self {
        let expired_snoozes = root.sidebar.store.threads.values().filter(|meta| {
            matches!(meta.placement, threads::Placement::Snoozed { until } if until <= root.sidebar.now_ms)
        }).count();
        Self {
            owned_revision: (root.refresh.revision, root.list.sidebar_revision),
            remotes: root
                .remotes
                .iter()
                .map(|remote| (remote.remote.id.clone(), remote.sidebar_revision))
                .collect(),
            live: root.live.threads.clone(),
            pending: root.live.pending.clone(),
            mode: root.list_mode,
            sort: root.fill.sidebar.sort,
            filter: root.sidebar_filter.clone(),
            workspaces: root.workspaces.clone(),
            agent_projects: root.agent_projects.clone(),
            active_segments: root.provider_switch.store.chains.keys().filter_map(|anchor| {
                Some((anchor.clone(), root.provider_switch.store.active_segment(anchor)?.key.clone()))
            }).collect(),
            launchers: root.sidebar.store.threads.iter().filter_map(|(key, meta)| {
                Some((root.thread_anchor(key), root.thread_anchor(meta.launched_by.as_ref()?)))
            }).collect(),
            owned_aliases: root.live.threads.iter().filter_map(|info| {
                let native = info.native_session_id.as_deref()?;
                Some((ThreadKey::for_runtime(info.provider.as_str(), native), ThreadKey::of_agent(info)))
            }).collect(),
            fresh_projects: root.fresh_launches.iter()
                .filter_map(|(key, launch)| Some((key.clone(), launch.project.clone()?)))
                .collect(),
            projects: root.refresh.frame.projects.clone(),
            project_order: root.fill.sidebar.project_order.clone(),
            meta: root.sidebar.store.clone(),
            expired_snoozes,
            unread: if root.sidebar_filter.unread_only { root.unread.threads().clone() } else { BTreeSet::new() },
            fresh_workspaces: root
                .fresh_launches
                .iter()
                .filter_map(|(key, launch)| Some((key.clone(), launch.workspace?)))
                .collect(),
        }
    }
}

pub(super) struct RemoteRows {
    id: String,
    name: String,
    connection: String,
    connected: bool,
    live: Vec<ThreadInfo>,
    pending: Vec<(ThreadId, ApprovalRequest)>,
    sessions: HashMap<ThreadId, Arc<Session>>,
}

impl RemoteRows {
    fn capture(remote: &RemotePanel, lang: hisyocode_core::ui_prefs::UiLanguage) -> Self {
        Self {
            id: remote.remote.id.clone(),
            name: remote.remote.name.clone(),
            connection: remote.connection_summary(lang),
            connected: remote.connected(),
            live: remote.panel.threads.clone(),
            pending: remote.panel.pending.clone(),
            sessions: remote
                .panel
                .threads
                .iter()
                .filter_map(|thread| {
                    Some((
                        thread.thread_id.clone(),
                        remote.session_ref(&thread.thread_id)?,
                    ))
                })
                .collect(),
        }
    }
}

fn pending_counts(pending: &[(ThreadId, ApprovalRequest)]) -> HashMap<&ThreadId, RowStatus> {
    let mut counts = HashMap::<_, (usize, usize)>::new();
    for (id, request) in pending {
        let (approvals, questions) = counts.entry(id).or_default();
        if matches!(request.kind, ApprovalKind::UserInput { .. }) {
            *questions += 1;
        } else {
            *approvals += 1;
        }
    }
    counts
        .into_iter()
        .filter_map(|(id, (approvals, questions))| {
            Some((id, RowStatus::pending(approvals, questions)?))
        })
        .collect()
}

impl SidebarIndex {
    fn build(
        request: &SidebarRequest,
        sessions: &[Session],
        remotes: &[RemoteRows],
        now: u64,
    ) -> Self {
        let _span = hisyocode_core::dlog::slow("sidebar.classify");
        let local = threads::sections_sorted(sessions, &request.meta, now, request.sort);
        let local_pins = local.pinned;
        let mut settled = local.settled;
        let pinned: BTreeSet<_> = local_pins.iter().cloned().collect();
        let mut sections = if request.mode == ListMode::Project {
            let mut projects = project_sections(sessions, &request.meta, &request.projects, request.sort);
            let visible: BTreeSet<_> = projects.iter().flat_map(|(_, _, keys)| keys.iter().cloned()).collect();
            let pins = local_pins.iter().filter(|key| visible.contains(*key)).cloned().collect();
            for (_, _, keys) in &mut projects {
                keys.retain(|key| !pinned.contains(key));
            }
            projects.insert(0, ("pinned".into(), Sidebar::section_label("pinned").into(), pins));
            projects
        } else {
            [
                ("pinned", local_pins.clone()),
                ("active", local.active),
                ("working", local.working),
                ("snoozed", local.snoozed),
            ]
            .into_iter()
            .map(|(id, keys)| (id.to_owned(), Sidebar::section_label(id).to_owned(), keys))
            .collect()
        };
        let settled_keys: BTreeSet<_> = settled.iter().cloned().collect();
        for (_, _, keys) in &mut sections {
            keys.retain(|key| !settled_keys.contains(key));
        }
        let visible: BTreeSet<_> = sections.iter().flat_map(|(_, _, keys)| keys.iter())
            .chain(settled.iter()).cloned().collect();
        let native: BTreeMap<_, _> = request.owned_aliases.iter().map(|(native, owned)| (owned, native)).collect();
        let listed = |key: &ThreadKey| {
            native.get(key).filter(|_| !visible.contains(key)).map_or(key, |native| *native).clone()
        };
        let launchers = request.launchers.iter().map(|(key, launcher)| (listed(key), listed(launcher))).collect();
        let (mut parents, mut children) = session_list::thread_tree(sessions, &visible, &launchers);
        let launched: BTreeSet<_> = parents.iter()
            .filter(|(key, parent)| launchers.get(*key) == Some(*parent))
            .map(|(key, _)| key.clone()).collect();
        let pending = pending_counts(&request.pending);
        let live: HashMap<_, _> = request
            .live
            .iter()
            .flat_map(|info| {
                std::iter::once((info.thread_id.0.as_str(), info))
                    .chain(info.native_session_id.as_deref().map(|id| (id, info)))
            })
            .collect();
        let mut membership = BTreeMap::new();
        let mut own = BTreeMap::new();
        for session in sessions {
            let key = ThreadKey::of(session);
            let info = live.get(session.id.0.as_str()).copied();
            let stored = session_list::row_status(session);
            let status =
                info.filter(|thread| !thread.status.is_exited())
                    .map_or(stored, |thread| {
                        if thread.status == SessionStatus::Idle
                            && matches!(
                                session_list::last_turn_status(session),
                                TurnStatus::Failed(_)
                            )
                        {
                            stored
                        } else {
                            LivePanel::thread_status_with_pending(
                                thread,
                                pending.get(&thread.thread_id).copied(),
                            )
                        }
                    });
            if visible.contains(&key) {
                let location = info
                    .map(|info| &info.location)
                    .or(session.location.as_ref())
                    .cloned()
                    .unwrap_or_default();
                membership.insert(
                    key.clone(),
                    request.group(&key, Some(session), &location, None),
                );
            }
            let status = request.filter.switch_status(&key).unwrap_or(status);
            own.insert(key, status);
        }
        // A subthread shares the project of its top-level thread.
        for key in parents.keys() {
            let mut ancestor = key;
            while let Some(next) = parents.get(ancestor).filter(|_| !launched.contains(ancestor)) {
                ancestor = next;
            }
            if ancestor != key && projects::is_group(&membership[ancestor].0) {
                membership.insert(key.clone(), membership[ancestor].clone());
            }
        }
        let (project_settled, other_settled): (Vec<_>, Vec<_>) = settled.into_iter()
            .partition(|key| membership.get(key).is_some_and(|(group, _)| projects::is_group(group)));
        settled = other_settled;
        if !project_settled.is_empty() {
            sections.push(("settled".into(), "返答あり".into(), project_settled));
        }
        let settled_keys: BTreeSet<_> = settled.iter().cloned().collect();
        parents.retain(|child, parent| !settled_keys.contains(child) && !settled_keys.contains(parent));
        children.retain(|parent, keys| {
            keys.retain(|key| parents.get(key) == Some(parent));
            !keys.is_empty()
        });
        let mut remote_pins = Vec::new();
        let insert_at = sections
            .iter()
            .position(|(name, _, _)| name == "snoozed")
            .unwrap_or(sections.len());
        sections.splice(
            insert_at..insert_at,
            remotes.iter().map(|remote| {
                let pending = pending_counts(&remote.pending);
                let section = format!("@{}", remote.id);
                let mut keys = Vec::new();
                let mut pins = Vec::new();
                for info in crate::remote::sidebar_threads(&remote.live) {
                    let key = ThreadKey(format!("{section}:{}", info.thread_id.0));
                    if threads::is_deleted(request.meta.threads.get(&key)) {
                        continue;
                    }
                    let session = remote.sessions.get(&info.thread_id).map(Arc::as_ref);
                    let history = session
                        .map(session_list::row_status)
                        .unwrap_or(RowStatus::Completed);
                    let live = LivePanel::thread_status_with_pending(
                        info,
                        pending.get(&info.thread_id).copied(),
                    );
                    let status = if !remote.connected {
                        RowStatus::Attention(AttentionReason::Disconnected)
                    } else if matches!(
                        history,
                        RowStatus::Attention(
                            AttentionReason::UsageLimit | AttentionReason::Disconnected
                        )
                    ) && matches!(
                        live,
                        RowStatus::Completed | RowStatus::Attention(AttentionReason::Failure)
                    ) {
                        history
                    } else {
                        live
                    };
                    let location = session
                        .and_then(|session| session.location.as_ref())
                        .cloned()
                        .unwrap_or_default();
                    membership.insert(
                        key.clone(),
                        request.group(&key, session, &location, Some(remote)),
                    );
                    own.insert(key.clone(), status);
                    if let Some(pin) = info.sidebar.as_ref().and_then(|state| state.pin) {
                        pins.push((pin, key));
                    } else {
                        keys.push(key);
                    }
                }
                if !pins.is_empty() {
                    pins.sort_unstable();
                    remote_pins.push((format!("{section}/pinned"), format!("ピン留め · {}", remote.name),
                        pins.into_iter().map(|(_, key)| key).collect()));
                }
                keys.sort_by_key(|key| own[key].priority());
                (
                    section,
                    format!("{} · {}", remote.name, remote.connection),
                    keys,
                )
            }),
        );
        let mut project_pins = BTreeSet::new();
        if request.mode == ListMode::Project {
            for session in sessions {
                if session.cwd.as_deref().and_then(|cwd| project_meta::get(&request.projects, cwd))
                    .is_some_and(|meta| meta.pin)
                {
                    if let Some((group, _)) = membership.get(&ThreadKey::of(session)) {
                        if group.starts_with("folder:") {
                            project_pins.insert(group.clone());
                        }
                    }
                }
            }
            for workspace in &request.workspaces.workspaces {
                if workspace.remote.is_none()
                    && project_meta::get(&request.projects, std::path::Path::new(&workspace.folder))
                        .is_some_and(|meta| meta.pin)
                {
                    project_pins.insert(format!("workspace:{}", workspace.id));
                }
            }
        }
        // 始めた側と別のフォルダやワークスペースで動くスレッドも、同じ親の下に並べる。
        let adopted: BTreeMap<_, _> = parents.keys().filter_map(|key| {
            let mut ancestor = key;
            while let Some(parent) = parents.get(ancestor).filter(|_| !pinned.contains(ancestor)) {
                let (own, target) = (&membership[ancestor].0, &membership[parent].0);
                if own != target && (!launched.contains(ancestor) || projects::is_group(own) || projects::is_group(target)) {
                    break;
                }
                ancestor = parent;
            }
            (membership[ancestor].0 != membership[key].0).then(|| (key.clone(), membership[ancestor].clone()))
        }).collect();
        let adopted_keys = adopted.keys().cloned().collect();
        membership.extend(adopted);
        let coordinators = membership.iter().filter_map(|(key, (group, _))| {
            let project = projects::group_project_id(group)?;
            let coordinator = request.agent_projects.board(&project)?.coordinator.as_ref()?;
            let active = request.active_segments.get(key).unwrap_or(key);
            (coordinator == key || coordinator == active || request.owned_aliases.get(active) == Some(coordinator))
                .then(|| key.clone())
        }).collect();
        let (mut sections, mut statuses) = RootView::grouped_sidebar_sections(
            &request.workspaces,
            &request.agent_projects,
            sections,
            &membership,
            &mut parents,
            &mut children,
            &own,
            &coordinators,
            |group| (!project_pins.contains(group), request.project_order.iter()
                .position(|id| id == group).unwrap_or(usize::MAX)),
        );
        parents.retain(|key, _| !pinned.contains(key));
        children.retain(|_, keys| {
            keys.retain(|key| !pinned.contains(key));
            !keys.is_empty()
        });
        statuses.launchers = launched.iter().filter_map(|key| parents.get(key).cloned()).collect();
        let groups = sections.iter().filter(|(id, _, _)| workspaces::sidebar_group(id) == Some(id.as_str()))
            .map(|(id, label, _)| (id.clone(), label.clone())).collect();
        let host_pins = request.mode == ListMode::Status && !request.workspaces.grouped();
        if host_pins && !local_pins.is_empty() {
            let mut emptied = BTreeSet::new();
            sections.retain_mut(|(name, _, keys)| {
                if projects::is_group(name) { return true; }
                let was_empty = keys.is_empty();
                keys.retain(|key| !pinned.contains(key));
                if !was_empty && keys.is_empty() {
                    if let Some(group) = workspaces::sidebar_group(name) {
                        emptied.insert(group.to_owned());
                    }
                    return false;
                }
                true
            });
            for (name, _, keys) in &sections {
                if !keys.is_empty() {
                    if let Some(group) = workspaces::sidebar_group(name) {
                        emptied.remove(group);
                    }
                }
            }
            sections.retain(|(name, _, _)| !emptied.contains(name));
            let pins = local_pins.into_iter().filter(|key| visible.contains(key) && !projects::is_group(&membership[key].0)).collect::<Vec<_>>();
            if !pins.is_empty() {
                let index = sections.iter().take_while(|(id, _, _)| projects::is_group(id)).count();
                sections.insert(index, ("host/pinned".into(), "ピン留め".into(), pins));
            }
        }
        let pins_start = sections.iter().take_while(|(id, _, _)| projects::is_group(id) || id == "host/pinned").count();
        sections.splice(pins_start..pins_start, remote_pins);
        for keys in children.values_mut() {
            keys.sort_by_key(|key| statuses.get(key).priority());
        }
        sections.push((
            DONE_SECTION.into(),
            Sidebar::section_label(DONE_SECTION).into(),
            settled,
        ));
        sections.push((
            ARCHIVE_SECTION.into(),
            Sidebar::section_label(ARCHIVE_SECTION).into(),
            local.archived,
        ));
        crate::sidebar::hide_provider_segments(&request.filter.switch_hidden, &mut sections, &mut parents, &mut children);
        let filtered = request.filter.is_active().then(|| {
            let (mut sections, mut parents, mut children) = (sections.clone(), parents.clone(), children.clone());
            apply_filter(request, sessions, remotes, &statuses, &mut sections, &mut parents, &mut children);
            (sections, parents, children)
        });
        Self {
            layout: (sections, parents, children),
            filtered,
            statuses,
            project_pins, membership, adopted: adopted_keys, groups, host_pins,
            owned_revision: request.owned_revision,
            unread: Default::default(),
            phone_view: Default::default(),
        }
    }
}

/// 絞り込みに合わないスレッドを一覧から外す。親が外れた子は一段上へ出す。
fn apply_filter(
    request: &SidebarRequest,
    sessions: &[Session],
    remotes: &[RemoteRows],
    statuses: &SidebarStatuses,
    sections: &mut workspaces::Sections,
    parents: &mut BTreeMap<ThreadKey, ThreadKey>,
    children: &mut BTreeMap<ThreadKey, Vec<ThreadKey>>,
) {
    let mut by_key: HashMap<ThreadKey, &Session> =
        sessions.iter().map(|session| (ThreadKey::of(session), session)).collect();
    for remote in remotes {
        for info in &remote.live {
            if let Some(session) = remote.sessions.get(&info.thread_id) {
                by_key.insert(ThreadKey(format!("@{}:{}", remote.id, info.thread_id.0)), session.as_ref());
            }
        }
    }
    let matched: BTreeSet<ThreadKey> = sections
        .iter()
        .flat_map(|(_, _, keys)| keys.iter())
        .filter(|key| {
            request.filter.matches(
                key,
                by_key.get(*key).copied(),
                request.meta.threads.get(*key),
                statuses.get(key),
            ) && (!request.filter.unread_only || request.unread.contains(key)
                || children.get(key).is_some_and(|kids| kids.iter().any(|kid| request.unread.contains(kid))))
        })
        .cloned()
        .collect();
    for (_, _, keys) in sections.iter_mut() {
        keys.retain(|key| matched.contains(key));
    }
    parents.retain(|key, parent| matched.contains(key) && matched.contains(parent));
    children.retain(|parent, kids| {
        kids.retain(|kid| matched.contains(kid));
        matched.contains(parent) && !kids.is_empty()
    });
}

impl SidebarRequest {
    pub(super) fn group(
        &self,
        key: &ThreadKey,
        session: Option<&Session>,
        location: &Location,
        remote: Option<&RemoteRows>,
    ) -> (String, String) {
        use super::workspaces::{folder_key_part, folder_name};
        let cwd = session.and_then(|session| session.cwd.as_deref());
        if remote.is_none() {
            let active = self.active_segments.get(key).unwrap_or(key);
            let project = self.agent_projects.project_of(active)
                .or_else(|| self.owned_aliases.get(active).and_then(|owned| self.agent_projects.project_of(owned)))
                .or_else(|| self.agent_projects.project_of(key))
                .or_else(|| self.fresh_projects.get(key).and_then(|id| self.agent_projects.get(id)));
            if let Some(project) = project {
                return projects::Projects::group(project);
            }
        }
        if self.workspaces.grouped() {
            let workspace = self
                .fresh_workspaces
                .get(key)
                .and_then(|id| self.workspaces.get(*id))
                .or_else(|| {
                    session.and_then(|_| {
                        self.workspaces.membership(
                            key,
                            cwd,
                            location,
                            remote.map(|remote| remote.id.as_str()),
                        )
                    })
                });
            if let Some(workspace) = workspace {
                return (
                    format!("workspace:{}", workspace.id),
                    workspace.name.clone(),
                );
            }
        }
        let path = cwd.map(|path| path.to_string_lossy()).unwrap_or_default();
        let scratch = hisyocode_core::worktrees::is_scratch_path_str(&path);
        let mut name = if path.is_empty() {
            "その他".into()
        } else {
            folder_name(&path)
        };
        if !scratch && self.mode == ListMode::Project && remote.is_none() {
            name = project_meta::label(
                cwd.and_then(|cwd| project_meta::get(&self.projects, cwd)),
                &name,
            );
        }
        let host = if let Some(remote) = remote {
            let place = match location {
                Location::Native => remote.name.clone(),
                Location::Wsl { distro } => format!("{} · WSL {distro}", remote.name),
            };
            name = format!("{name} · {place} · {}", remote.connection);
            format!("remote:{}", folder_key_part(&remote.id))
        } else {
            "local".into()
        };
        let location = match location {
            Location::Native => "native".to_owned(),
            Location::Wsl { distro } => format!("wsl:{}", folder_key_part(distro)),
        };
        let trimmed = path.trim_end_matches(['/', '\\']);
        let path = if hisyocode_core::worktrees::is_scratch_path_str(&path) {
            folder_key_part("scratch")
        } else {
            folder_key_part(if trimmed.is_empty() { &path } else { trimmed })
        };
        (format!("folder:{host}:{location}:{path}"), name)
    }
}

pub(super) fn project_sections(
    sessions: &[Session],
    meta: &threads::MetaStore,
    projects: &project_meta::Store,
    sort: hisyocode_core::sidebar_layout::ThreadSort,
) -> workspaces::Sections {
    let by_key: HashMap<_, _> = sessions
        .iter()
        .map(|session| (ThreadKey::of(session), session))
        .collect();
    let mut rows: Vec<_> = threads::project_groups_sorted(sessions, meta, sort)
        .into_iter()
        .filter_map(|(name, keys)| {
            let meta = keys
                .first()
                .and_then(|key| by_key.get(key))
                .and_then(|session| session.cwd.as_deref())
                .and_then(|cwd| project_meta::get(projects, cwd));
            if meta.is_some_and(|m| m.archived) {
                return None;
            }
            let pinned = meta.is_some_and(|m| m.pin);
            Some((
                pinned,
                format!("project-{name}"),
                project_meta::label(meta, &name),
                keys,
            ))
        })
        .collect();
    rows.sort_by_key(|row| !row.0);
    rows.into_iter()
        .map(|(_, id, label, keys)| (id, label, keys))
        .collect()
}

impl RootView {
    pub(super) fn apply_phone_sidebar_edits(&mut self) -> bool {
        use hisyocode_server::phone_sidebar::Edit;
        let phone_sidebar = self.settings.phone_sidebar.clone();
        phone_sidebar.apply_edits(|key, edit, reply| {
            if !matches!(&edit, Edit::LastPermission { .. })
                && (self.list.index_of(&key).is_none() || threads::is_deleted(self.sidebar.store.threads.get(&key)))
            {
                return Err("スレッドが見つかりません".into());
            }
            match edit {
                Edit::Rename(title) => {
                    let undo = self.sidebar.store.set_title(key, &title, self.sidebar.now_ms);
                    self.sidebar.persist_title_change(undo);
                    Ok(())
                }
                Edit::Archive => self.archive_keys_now(&[key]),
                Edit::McpArchive { own_thread } => {
                    self.begin_mcp_archive_check(key, own_thread, reply);
                    Ok(())
                }
                Edit::Permission { provider, mode } => {
                    self.remember_permission(Some(ProviderId(provider)), &mode);
                    self.save_thread_permission(key, mode);
                    Ok(())
                }
                Edit::LastPermission { provider, mode } => {
                    self.remember_permission(Some(ProviderId(provider)), &mode);
                    Ok(())
                }
            }
        })
    }

    /// 閉じた子も渡し、スマホ側で開けるようにする。
    fn phone_thread_rows(
        &self, key: &ThreadKey, depth: usize, index: &SidebarIndex, rows: &mut Vec<(ThreadKey, usize, Option<bool>)>,
    ) {
        let kids = index.layout.2.get(key).map_or(&[][..], Vec::as_slice);
        let open = (!kids.is_empty()).then(|| self.children_open(key, kids, &index.statuses));
        rows.push((key.clone(), depth, open));
        for child in kids {
            self.phone_thread_rows(child, depth + 1, index, rows);
        }
    }

    fn phone_sidebar_snapshot(&self, index: &SidebarIndex) -> SidebarSnapshot {
        use hisyocode_core::terminal::ProjectDirectory;

        let (sections, parents, _) = &index.layout;
        let unread = index.unread(&self.unread);
        let local = |key: &ThreadKey| !key.0.starts_with('@') && !self.list.is_opened_external(key);
        let local_groups: BTreeSet<_> = sections.iter()
            .filter(|(_, _, keys)| keys.iter().any(local))
            .filter_map(|(name, _, _)| workspaces::sidebar_group(name))
            .collect();
        let mut mirror = Vec::new();
        for (name, label, keys) in sections {
            if name.starts_with('@') || !self.sidebar_section_visible(name) {
                continue;
            }
            let group = workspaces::sidebar_group(name);
            if group == Some(name) {
                let local_workspace = name.strip_prefix("workspace:").and_then(|id| id.parse().ok())
                    .and_then(|id| self.workspaces.get(id)).is_some_and(|workspace| workspace.remote.is_none());
                if !local_workspace && !projects::is_group(name) && !local_groups.contains(name.as_str()) {
                    continue;
                }
                mirror.push(SidebarSection {
                    id: name.clone(), name: label.clone(), group: None,
                    unread_count: unread.groups.get(name).copied().unwrap_or(0), threads: Vec::new(),
                });
                continue;
            }
            if name != ARCHIVE_SECTION && name != DONE_SECTION
                && !keys.iter().any(|key| local(key) && !parents.contains_key(key)) {
                continue;
            }
            let mut rows = Vec::new();
            if self.section_open(name) {
                for key in keys.iter().filter(|key| !parents.contains_key(*key)) {
                    self.phone_thread_rows(key, 0, index, &mut rows);
                }
            }
            let threads = rows.into_iter().filter(|(key, _, _)| local(key)).filter_map(|(key, depth, children_open)| {
                    let session = self.sidebar_session(&key)?;
                    let status = index.statuses.get(&key);
                    Some(SidebarThread {
                        thread_id: session.id.0.clone(),
                        title: self.presented_title(session).to_owned(),
                        provider: session_list::runtime_name(&session.agent).to_owned(),
                        agent: session_list::agent_label(&session.agent),
                        subtitle: self.sidebar_thread_subtitle(&key, Some(session), status),
                        status: match status {
                            RowStatus::Running => "running",
                            RowStatus::Completed => "completed",
                            RowStatus::Attention(AttentionReason::Pending { .. }) => "waitingApproval",
                            RowStatus::Attention(AttentionReason::Failure | AttentionReason::Disconnected) => "failed",
                            RowStatus::Attention(_) => "attention",
                        },
                        status_label: status.label(), status_hint: status.reason(),
                        unread: self.unread.thread(&key),
                        unread_children: unread.children.get(&key).copied().unwrap_or(0),
                        pin: (depth == 0 && (name == "pinned" || name.ends_with("/pinned")))
                            .then(|| self.sidebar.store.threads.get(&key)?.pin).flatten(),
                        active: threads::resolved(session, self.sidebar.store.threads.get(&key), self.sidebar.now_ms)
                            == threads::Placement::Active,
                        origin_group: index.membership.get(&key).map(|(group, _)| group.clone()),
                        origin_kind: match status {
                            RowStatus::Running => "working",
                            RowStatus::Completed => "settled",
                            RowStatus::Attention(_) => "active",
                        },
                        started_at: (status == RowStatus::Running).then(|| session_list::active_turn_start(session)).flatten(),
                        sleeping_since: (status == RowStatus::Running).then(|| session_list::sleeping_since(session)).flatten(),
                        completed_at: (status == RowStatus::Completed).then(|| session_list::sidebar_completed_at(session)).flatten(),
                        elapsed: None,
                        sleeping: None,
                        completed_ago: None,
                        depth, children_open, key,
                    })
                }).collect();
            mirror.push(SidebarSection {
                id: name.clone(),
                name: if self.sidebar_section_heading(name, self.section_open(name)) { label.clone() } else { String::new() },
                group: group.map(str::to_owned),
                unread_count: unread.sections.get(name).copied().unwrap_or(0),
                threads,
            });
        }
        let sessions: Vec<_> = self.list.sessions.iter().filter(|session| {
            let key = ThreadKey::of(session);
            !self.list.is_opened_external(&key) && !self.sidebar_filter.switch_hidden.contains(&key)
        }).cloned().collect();
        let projects = &self.refresh.frame.projects;
        let mut seen = BTreeSet::new();
        let launch = sessions.iter().filter(|session| {
            let key = ThreadKey::of(session);
            let meta = self.sidebar.store.threads.get(&key);
            !threads::is_deleted(meta) && !threads::is_archived(meta)
        }).filter_map(|session| Some((session.cwd.as_deref()?, self.live.session_location(session))))
            .chain(projects.projects.iter().map(|project| (std::path::Path::new(&project.path), Location::Native)))
            .filter_map(|(cwd, location)| {
                if hisyocode_core::worktrees::is_scratch_path_str(&cwd.to_string_lossy()) {
                    return None;
                }
                let meta = project_meta::get(projects, cwd);
                if meta.is_some_and(|meta| meta.archived) {
                    return None;
                }
                let directory = ProjectDirectory::new(cwd, location).ok()?;
                let id = directory.key();
                seen.insert(id.clone()).then(|| LaunchProject {
                    id,
                    name: project_meta::label(meta, &workspaces::folder_name(&cwd.to_string_lossy())),
                    cwd: directory.cwd,
                    location: directory.location,
                })
            }).collect();
        let mut collapsed_sections = self.workspaces.collapsed_sections.clone();
        if !self.section_open(ARCHIVE_SECTION) {
            collapsed_sections.insert(ARCHIVE_SECTION.into());
        }
        let thread_keys = sections.iter().filter(|(name, _, _)| !name.starts_with('@'))
            .flat_map(|(_, _, keys)| keys.iter().filter(|key| local(key)).cloned()).collect();
        let project_boards = self.agent_projects.entries.iter().filter_map(|project| {
            let board = self.agent_projects.board(&project.id)?;
            let tasks = board.tasks.iter().map(|task| {
                (task.id.clone(), (task.thread.clone(), self.project_task_activity(&project.id, task)))
            }).collect();
            let coordinator = board.coordinator.clone().map(|saved| (saved, self.board_coordinator(board)));
            Some((project.id.clone(), hisyocode_server::phone_sidebar::ProjectBoardThreads { coordinator, tasks }))
        }).collect();
        SidebarSnapshot {
            sections: mirror, host_pins: index.host_pins, collapsed_sections,
            groups: index.groups.iter().map(|(id, name)| SidebarGroup {
                id: id.clone(), name: name.clone(), open: self.sidebar_group_open(id),
            }).collect(),
            projects: launch, project_boards, sessions: Arc::new(sessions), thread_keys, history: self.phone_history(),
        }
    }

    fn publish_phone_sidebar(&self, index: &SidebarIndex) {
        // A new index already covers changes to grouping, progress, and titles.
        let mut last = index.phone_view.borrow_mut();
        if last.as_ref().is_some_and(|view| {
            view.unread == self.unread.revision && view.models == self.models.revision
                && view.defaults == self.frame_data().defaults
                && view.rail == self.sidebar.collapsed && view.show_working == self.fill.prefs.show_working
                && view.open_children == self.open_children
                && view.collapsed_sections == self.workspaces.collapsed_sections
                && view.archive_expanded == self.workspaces.archive_expanded
                && view.project_starts == self.project_board_starts
        }) {
            return;
        }
        if self.list.sessions.is_empty() && self.initial_list_pending() {
            return;
        }
        let _span = hisyocode_core::dlog::slow("phone.sidebar.publish");
        self.settings.phone_sidebar.publish(self.phone_sidebar_snapshot(index));
        *last = Some(PhoneView {
            unread: self.unread.revision, models: self.models.revision,
            defaults: self.frame_data().defaults.clone(), rail: self.sidebar.collapsed,
            show_working: self.fill.prefs.show_working, open_children: self.open_children.clone(),
            collapsed_sections: self.workspaces.collapsed_sections.clone(), archive_expanded: self.workspaces.archive_expanded,
            project_starts: self.project_board_starts.clone(),
        });
    }

    pub(super) fn compute_sidebar_index(&self) -> SidebarIndex {
        let request = SidebarRequest::capture(self);
        let remotes = self
            .remotes
            .iter()
            .map(|remote| RemoteRows::capture(remote, self.fill.prefs.language))
            .collect::<Vec<_>>();
        SidebarIndex::build(&request, &self.list.sessions, &remotes, self.sidebar.now_ms)
    }

    pub(super) fn request_sidebar_index(&mut self, cx: &mut Context<Self>) {
        if !self.desktop_services {
            self.sidebar_layout_cache = None;
            return;
        }
        let request = SidebarRequest::capture(self);
        if self.sidebar_request.as_deref() == Some(&request) {
            if let Some(index) = self.sidebar_layout_cache.as_ref().filter(|_| self.sidebar_task.is_none()) {
                self.publish_phone_sidebar(index);
            }
            return;
        }
        let request = Arc::new(request);
        self.sidebar_request = Some(request.clone());
        let sessions = self.list.sessions.clone();
        let remotes = self
            .remotes
            .iter()
            .map(|remote| RemoteRows::capture(remote, self.fill.prefs.language))
            .collect::<Vec<_>>();
        let now = self.sidebar.now_ms;
        self.sidebar_task = Some(cx.spawn(async move |root, cx| {
            let work = request.clone();
            let index = cx
                .background_executor()
                .spawn(async move { SidebarIndex::build(&work, &sessions, &remotes, now) })
                .await;
            let _ = root.update(cx, |root, cx| {
                if root
                    .sidebar_request
                    .as_ref()
                    .is_some_and(|latest| Arc::ptr_eq(latest, &request))
                {
                    let sidebar_only = !root.settings.open && root.sidebar_layout_cache.as_ref()
                        .is_some_and(|previous| {
                            let displayed = root.displayed_key();
                            previous.unread(&root.unread).total == index.unread(&root.unread).total
                                && displayed.as_ref().map(|key| previous.statuses.get(key))
                                    == displayed.as_ref().map(|key| index.statuses.get(key))
                        });
                    root.publish_phone_sidebar(&index);
                    root.sidebar_layout_cache = Some(Rc::new(index));
                    root.sidebar_task = None;
                    if sidebar_only {
                        root.notify_sidebar_view(cx);
                    } else {
                        cx.notify();
                    }
                }
            });
        }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn newer_sidebar_snapshot_keeps_new_threads(cx: &mut gpui::TestAppContext) {
        let view = cx.new(|_| {
            let mut root = RootView::new();
            root.desktop_services = true;
            root
        });
        view.update(cx, |root, cx| {
            root.request_sidebar_index(cx);
            root.list.push(crate::root::test_session(
                "new-thread",
                "New thread",
                TurnStatus::Running,
            ));
            root.request_sidebar_index(cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let index = root.sidebar_layout_cache.as_ref().unwrap();
            assert_eq!(index.owned_revision.1, root.list.sidebar_revision);
            assert_eq!(
                index.statuses.get(&ThreadKey::of(&root.list.sessions[0])),
                RowStatus::Running
            );
        });
    }

    #[test]
    fn launched_threads_nest_across_folders_and_roll_up_their_status() {
        let key = |id: &str| ThreadKey(format!("codex/{id}"));
        let sessions = [
            ("main", "/work/app", TurnStatus::Completed),
            ("child", "/work/worktree", TurnStatus::Running),
            ("grandchild", "/work/docs", TurnStatus::WaitingApproval),
            ("neighbor", "/work/worktree", TurnStatus::Completed),
        ].map(|(id, cwd, status)| {
            let mut session = crate::root::test_session(id, id, status);
            session.cwd = Some(cwd.into());
            session
        });
        let mut root = RootView::with_sessions(sessions.to_vec());
        for (child, parent) in [("child", "main"), ("grandchild", "child")] {
            root.sidebar.store.set_launched_by(key(child), Some(key(parent)), 1);
        }
        let index = root.compute_sidebar_index();
        let (sections, parents, children) = &index.layout;
        assert_eq!(parents, &BTreeMap::from([(key("child"), key("main")), (key("grandchild"), key("child"))]));
        assert_eq!(index.membership[&key("grandchild")], index.membership[&key("main")]);
        assert_ne!(index.membership[&key("neighbor")], index.membership[&key("main")]);
        assert!(index.statuses.pending(&key("main")));
        assert!(root.children_open(&key("main"), &children[&key("main")], &index.statuses));
        let folder = index.membership[&key("main")].0.clone();
        assert!(sections.iter().filter(|(id, _, keys)| workspaces::sidebar_group(id) == Some(folder.as_str()) && !keys.is_empty())
            .all(|(id, _, _)| id.ends_with("/active")), "{sections:?}");
        let worktree = index.membership[&key("neighbor")].0.clone();
        root.request_folder_removal(Some(&folder)).unwrap();
        assert_eq!(root.pending_confirm.take().unwrap().thread_keys, [key("main")]);
        root.request_folder_removal(Some(&worktree)).unwrap();
        assert_eq!(root.pending_confirm.take().unwrap().thread_keys, [key("neighbor")]);

        root.sidebar.store.set_pins(&[key("child")], 2);
        let index = root.compute_sidebar_index();
        assert_eq!(index.layout.1, BTreeMap::from([(key("grandchild"), key("child"))]));
        root.sidebar.store.set_pins(&[], 3);
        root.sidebar.store.archive(key("main"), 4);
        let index = root.compute_sidebar_index();
        assert!(!index.layout.1.contains_key(&key("child")));
        assert!(index.layout.0.iter().any(|(id, _, keys)| id != ARCHIVE_SECTION && keys.contains(&key("child"))));
    }

    #[test]
    fn launched_threads_follow_a_switched_parent() {
        use hisyocode_core::provider_switch::{SwitchChain, SwitchSegment};
        let session = |id: &str, agent| {
            let mut session = crate::root::test_session(id, id, TurnStatus::Completed);
            session.agent = agent;
            session
        };
        let anchor = session("anchor", AgentKind::Codex);
        let tail = session("tail", AgentKind::Claude);
        let child = session("child", AgentKind::Codex);
        let [anchor_key, tail_key, child_key] = [&anchor, &tail, &child].map(ThreadKey::of);
        let mut root = RootView::with_sessions(vec![anchor, tail, child]);
        root.provider_switch.store.chains.insert(anchor_key.clone(), SwitchChain {
            anchor: anchor_key.clone(),
            segments: [(&anchor_key, "codex"), (&tail_key, "claude")].into_iter().map(|(key, provider)| SwitchSegment {
                key: key.clone(), provider: provider.into(), model: None, started_at: None,
            }).collect(),
            pending: None,
        });
        root.sidebar.store.set_launched_by(child_key.clone(), Some(tail_key), 1);
        assert_eq!(root.compute_sidebar_index().layout.1.get(&child_key), Some(&anchor_key));
    }

    #[test]
    fn settled_threads_are_only_in_the_done_section_before_archive() {
        let mut root = RootView::with_sessions(vec![crate::root::tests::session(
            "completed",
            "Completed",
            TurnStatus::Completed,
        )]);
        let key = ThreadKey::of(&root.list.sessions[0]);
        root.sidebar.store.settle(key.clone(), 11);

        for mode in [ListMode::Status, ListMode::Project] {
            root.list_mode = mode;
            let sections = root.sidebar_sections();
            let done_index = sections.iter().position(|(id, _, _)| id == DONE_SECTION).unwrap();
            let archive_index = sections.iter().position(|(id, _, _)| id == ARCHIVE_SECTION).unwrap();
            assert_eq!(archive_index, done_index + 1);
            assert_eq!(sections[done_index].1, "完了");
            assert_eq!(sections[done_index].2, [key.clone()]);
            assert!(sections.iter().enumerate().all(|(index, (_, _, keys))| {
                index == done_index || !keys.contains(&key)
            }));
        }
    }

    #[test]
    fn folder_headings_keep_their_order_when_threads_start_and_finish() {
        let row = |id: &str, folder: &str, status| {
            let mut session = crate::root::tests::session(id, id, status);
            session.cwd = Some(format!("/w/{folder}").into());
            session
        };
        for mode in [ListMode::Status, ListMode::Project] {
            let mut previous: Option<Vec<String>> = None;
            for (alpha, beta) in [
                (TurnStatus::Running, TurnStatus::Completed),
                (TurnStatus::Completed, TurnStatus::Running),
                (TurnStatus::Running, TurnStatus::Running),
            ] {
                let mut root = RootView::with_sessions(vec![row("b", "beta", beta), row("a", "alpha", alpha)]);
                root.list_mode = mode;
                root.workspaces.grouped = Some(true);
                let folders: Vec<_> = root.sidebar_sections().into_iter().map(|(id, _, _)| id)
                    .filter(|id| workspaces::sidebar_group(id) == Some(id.as_str())).collect();
                assert_eq!(folders.len(), 2, "{folders:?}");
                assert_eq!(*previous.get_or_insert_with(|| folders.clone()), folders);
            }
        }
    }

    #[test]
    fn mcp_archive_uses_desktop_sidebar_and_persists_placement() {
        let home = tempfile::tempdir().unwrap();
        let session = crate::root::tests::session("mcp-archive", "MCP archive", TurnStatus::Completed);
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.sidebar = crate::sidebar::Sidebar::load_from(home.path().to_owned());
        root.sidebar.start_background_saves();
        root.settings.phone_sidebar = hisyocode_server::phone_sidebar::PhoneSidebar::default();
        let sidebar = root.settings.phone_sidebar.clone();
        let request_key = key.clone();
        let request = std::thread::spawn(move || sidebar.edit_mcp_archive(request_key, false));
        while !request.is_finished() {
            root.apply_phone_sidebar_edits();
            std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
        request.join().unwrap().unwrap();
        assert!(root.is_archived_thread(&key));
        let saved = hisyocode_core::threads::MetaStore::load(home.path()).unwrap();
        assert!(matches!(saved.threads[&key].placement,
            hisyocode_core::threads::Placement::Archived { .. }));
    }

    #[test]
    fn mcp_archive_returns_running_warning_without_archiving() {
        let home = tempfile::tempdir().unwrap();
        let session = crate::root::tests::session("mcp-running", "作業中", TurnStatus::Running);
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.sidebar = crate::sidebar::Sidebar::load_from(home.path().to_owned());
        root.sidebar.start_background_saves();
        root.settings.phone_sidebar = hisyocode_server::phone_sidebar::PhoneSidebar::default();
        let sidebar = root.settings.phone_sidebar.clone();
        let request_key = key.clone();
        let request = std::thread::spawn(move || sidebar.edit_mcp_archive(request_key, false));
        while !request.is_finished() {
            root.apply_phone_sidebar_edits();
            std::thread::park_timeout(std::time::Duration::from_millis(1));
        }
        let error = request.join().unwrap().unwrap_err();
        assert!(error.contains("作業中"), "{error}");
        assert!(!root.is_archived_thread(&key));
        assert!(hisyocode_core::threads::MetaStore::load(home.path()).unwrap().threads.get(&key)
            .is_none_or(|meta| !matches!(meta.placement, hisyocode_core::threads::Placement::Archived { .. })));
    }
}

#[cfg(test)]
mod phone_tests {
    use super::*;
    use hisyocode_core::agent::{AgentEvent, ItemKind, ItemPhase, ThreadEvent, TurnOutcome};
    use hisyocode_core::event_replay::{self, MetaHint};
    use hisyocode_server::{backend::Backend, pairing::OsIssuer, phone_sidebar::PhoneSidebar, ws::Server};
    use serde_json::{Value, json};
    use std::io::{BufRead, BufReader};
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::time::SystemTime;

    const CHAT: &str = "codex/h-main";
    const NOW: u64 = 1_800_000_000_000;

    #[gpui::test]
    fn provider_switch_unread_and_phone_rows_belong_to_the_anchor(cx: &mut gpui::TestAppContext) {
        use hisyocode_core::notify::{Activity, Kind};
        use hisyocode_core::provider_switch::{SwitchChain, SwitchSegment};

        let home = tempfile::tempdir().unwrap();
        let anchor = super::super::tests::session("switch-anchor", "会話", TurnStatus::Completed);
        let mut continuation = super::super::tests::session("switch-tail", "続き", TurnStatus::Completed);
        continuation.agent = AgentKind::Claude;
        let key = ThreadKey::of(&anchor);
        let hidden = ThreadKey::of(&continuation);
        let mut root = RootView::with_sessions(vec![anchor, continuation]);
        root.term_base = Some(home.path().to_owned());
        root.refresh.frame.features.notify = false;
        root.list.select(0);
        root.ensure_provider_switch_home();
        root.provider_switch.store.chains.insert(key.clone(), SwitchChain {
            anchor: key.clone(),
            segments: [(&key, "codex"), (&hidden, "claude")].into_iter().map(|(key, provider)| {
                SwitchSegment { key: key.clone(), provider: provider.into(), model: None, started_at: None }
            }).collect(),
            pending: None,
        });
        root.sync_provider_switch(None);
        let (view, cx) = cx.add_window_view(move |_, _| root);
        let completed = |seq| (hidden.clone(), Some(Activity { at: NOW, seq, kind: Kind::Completed }), "続き".into());
        cx.deactivate_window();
        view.update(cx, |root, cx| {
            root.observe_thread_activity([completed(1)], false, cx);
            assert!(root.unread.thread(&key));
            assert!(!root.unread.thread(&hidden));
            let index = root.compute_sidebar_index();
            assert_eq!(index.unread(&root.unread).total, 1);
            assert!(index.layout.0.iter().all(|(_, _, keys)| !keys.contains(&hidden)));
            let phone = root.phone_sidebar_snapshot(&index);
            assert!(!phone.sessions.iter().any(|session| ThreadKey::of(session) == hidden));
            let rows = phone.sections.iter().flat_map(|section| &section.threads).collect::<Vec<_>>();
            assert!(rows.iter().any(|row| row.key == key && row.unread));
            assert!(rows.iter().all(|row| row.key != hidden));
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(|window, cx| view.update(cx, |root, _| root.sync_unread_visibility(window)));
        view.update(cx, |root, cx| {
            root.observe_thread_activity([completed(2)], false, cx);
            assert!(!root.unread.thread(&key));
            assert_eq!(root.compute_sidebar_index().unread(&root.unread).total, 0);
        });
    }

    struct TestBackend {
        home: PathBuf,
        sidebar: PhoneSidebar,
        supervisor: hisyocode_core::agent::Supervisor,
    }

    impl Backend for TestBackend {
        fn sessions(&self) -> Vec<Session> {
            panic!("a phone read must not scan sessions")
        }

        fn send(&mut self, _: hisyocode_core::send::SendReq) -> Result<String, String> {
            unreachable!()
        }

        fn decide(&mut self, _: hisyocode_core::permit::DecideReq) -> Result<String, String> {
            unreachable!()
        }

        fn phone_home(&self) -> Option<PathBuf> {
            Some(self.home.clone())
        }

        fn phone_sidebar(&self) -> Option<PhoneSidebar> {
            Some(self.sidebar.clone())
        }

        fn supervisor(&self) -> Option<&hisyocode_core::agent::Supervisor> {
            Some(&self.supervisor)
        }

        fn load_threads(&self) -> Result<threads::MetaStore, &'static str> {
            threads::MetaStore::load(&self.home)
        }

        fn update_thread_pin(&mut self, key: ThreadKey, change: threads::ThreadPin) -> Result<(), &'static str> {
            threads::MetaStore::update_pin(&self.home, key, change, NOW)
        }
    }

    fn write_chat(home: &Path, id: &str, provider: &str, cwd: &str, turns: u64, at: u64) {
        let mut seq = 0;
        let mut persist = |event, hint| {
            seq += 1;
            event_replay::persist(home, &ThreadEvent {
                thread_id: ThreadId(id.into()), seq, at_ms: at + seq, event,
            }, hint).unwrap();
        };
        let hint = MetaHint {
            agent: provider.into(), cwd: Some(cwd.into()), ..Default::default()
        };
        persist(AgentEvent::Started { native_session_id: id.into(), model: "model".into() }, Some(&hint));
        for number in 1..=turns {
            let turn_id = format!("turn-{number}");
            persist(AgentEvent::TurnStarted { turn_id: turn_id.clone() }, None);
            for (kind, text) in [
                (ItemKind::UserMessage, format!("リリース手順を確認します（{number}）")),
                (ItemKind::AgentMessage, "**リリース手順**\n\n- 差分を確認\n- テストを実行".into()),
            ] {
                persist(AgentEvent::Item {
                    turn_id: turn_id.clone(), item_id: format!("{kind:?}"), phase: ItemPhase::Completed,
                    kind, text, exit_code: None, outcome: None,
                }, None);
            }
            persist(AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed }, None);
        }
    }

    fn fixture(home: &Path) -> RootView {
        let external = home.join(".claude/projects/system32/external.jsonl");
        std::fs::create_dir_all(external.parent().unwrap()).unwrap();
        std::fs::write(external, r#"{"type":"user","sessionId":"external","cwd":"/system32","message":{"role":"user","content":"外部の生ログ"}}"#).unwrap();
        for (id, provider, cwd, turns, at) in [
            ("h-main", "codex", "/projects/app", 27, NOW - 20_000),
            ("h-running", "claude", "/projects/app/tools", 1, NOW - 10_000),
            ("h-approval", "codex", "/projects/app", 1, NOW - 30_000),
            ("h-pinned-first", "claude", "/projects/docs", 1, NOW - 70_000),
            ("h-pinned-second", "codex", "/projects/docs", 1, NOW - 60_000),
            ("h-archive", "codex", "/projects/docs", 1, NOW - 50_000),
            ("h-deleted", "codex", "/projects/docs", 1, NOW - 40_000),
            ("h-hidden-project", "codex", "/projects/hidden", 1, NOW - 35_000),
        ] {
            write_chat(home, id, provider, cwd, turns, at);
        }
        let mut root = RootView::with_sessions(Vec::new());
        root.load_phone_test_home(home.to_owned());
        root.sidebar.now_ms = NOW;
        root.workspaces.put(hisyocode_core::workspaces::Workspace {
            name: "アプリ開発".into(), folder: "/projects/app".into(), ..Default::default()
        });
        root.list_mode = ListMode::Project;
        root.refresh.frame.projects = {
            project_meta::set_archived(home, Path::new("/projects/hidden"), true).unwrap();
            project_meta::set_name(home, Path::new("/projects/docs"), "ドキュメント").unwrap();
            project_meta::load(home)
        };
        let meta = &mut root.sidebar.store;
        meta.set_title(ThreadKey(CHAT.into()), "リリース手順", NOW);
        meta.set_title(ThreadKey("claude/h-running".into()), "ビルドを確認", NOW);
        meta.set_title(ThreadKey("codex/h-approval".into()), "公開前の確認", NOW);
        meta.set_title(ThreadKey("claude/h-pinned-first".into()), "運用メモ", NOW);
        meta.set_title(ThreadKey("codex/h-pinned-second".into()), "更新履歴とリリース前のチェック項目をまとめて、次の作業で見直す", NOW);
        meta.set_pins(&[ThreadKey("claude/h-pinned-first".into()), ThreadKey("codex/h-pinned-second".into())], NOW);
        meta.archive(ThreadKey("codex/h-archive".into()), NOW);
        meta.delete(ThreadKey("codex/h-deleted".into()), NOW);
        meta.save(home).unwrap();
        root.mark_thread_unread(&ThreadKey(CHAT.into()), true);
        let running = root.list.index_of(&ThreadKey("claude/h-running".into())).unwrap();
        root.list.sessions[running].turns[0].status = TurnStatus::Running;
        root.list.sessions[running].turns[0].started_at = Some(NOW - 12_000);
        root.list.sessions[running].turns[0].items.push(hisyocode_core::session::TurnItem::FileChange {
            path: "README.md".into(), additions: None, deletions: None,
        });
        let approval = root.list.index_of(&ThreadKey("codex/h-approval".into())).unwrap();
        root.list.sessions[approval].turns[0].status = TurnStatus::WaitingApproval;
        root
    }

    #[test]
    fn phone_launch_projects_exclude_scratch_sessions_and_projects() {
        let home = tempfile::tempdir().unwrap();
        let mut root = fixture(home.path());
        let scratch = home.path().join(".hisyocode/scratch/thread-1");
        std::fs::create_dir_all(&scratch).unwrap();
        let session = root.list.sessions.iter_mut().find(|session| session.id.0 == "h-main").unwrap();
        session.cwd = Some(scratch.clone());
        project_meta::set_name(home.path(), &scratch, "一時作業").unwrap();
        root.refresh.frame.projects = project_meta::load(home.path());

        let snapshot = root.phone_sidebar_snapshot(&root.compute_sidebar_index());
        assert!(snapshot.projects.iter().any(|project| project.cwd == Path::new("/projects/docs")));
        assert!(snapshot.projects.iter().all(|project| !project.cwd.starts_with(&scratch)));
    }

    fn desktop_rows(root: &RootView) -> Value {
        let index = root.compute_sidebar_index();
        let (sections, parents, children) = &index.layout;
        json!(sections.iter().filter_map(|(id, label, keys)| {
            if id != ARCHIVE_SECTION && !root.section_open(id)
                && workspaces::sidebar_group(id).is_some_and(|group| group != id && !root.sidebar_group_open(group)) {
                return None;
            }
            let group = workspaces::sidebar_group(id).filter(|group| *group != id);
            let label = root.sidebar_section_heading(id, root.section_open(id)).then_some(label.as_str()).unwrap_or("");
            let rows = root.section_rows(id, keys, parents, children, &index.statuses)
                .into_iter().map(|(_, key, _, _, _)| key.0).collect::<Vec<_>>();
            Some(json!([id, group, label, rows]))
        }).collect::<Vec<_>>())
    }

    fn server(root: &RootView, home: &Path) -> Server<OsIssuer, TestBackend> {
        root.publish_phone_sidebar(&root.compute_sidebar_index());
        let mut script = hisyocode_core::agent::FakeScript::new("webkit-spawn");
        script.provider_id = Some("codex".into());
        Server::bind("127.0.0.1:0".parse().unwrap(), OsIssuer, TestBackend {
            home: home.to_owned(), sidebar: root.settings.phone_sidebar.clone(),
            supervisor: hisyocode_core::agent::Supervisor::new(vec![Arc::new(
                hisyocode_core::agent::FakeAdapter::new(script),
            )]),
        }, Arc::new(|| SystemTime::UNIX_EPOCH + Duration::from_millis(NOW))).unwrap()
    }

    #[test]
    fn mcp_can_archive_its_own_running_claude_thread() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript, Supervisor};
        use hisyocode_server::mcp_auth::{Authorization, Scope};
        let home = tempfile::tempdir().unwrap();
        let mut script = FakeScript::new("claude-archive");
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let id = supervisor.start(&ProviderId("claude".into()), serde_json::from_value(json!({
            "cwd": home.path(), "permission_mode": hisyocode_core::session::PermissionMode::Supervised, "initial_prompt": "archive"
        })).unwrap()).unwrap();
        let caller = supervisor.mcp_caller(&id).unwrap();
        let mut session = crate::root::tests::session(&id.0, "自分の会話", TurnStatus::Running);
        session.agent = AgentKind::Claude;
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session]);
        root.set_worktree_test_home(home.path());
        root.sidebar = crate::sidebar::Sidebar::load_from(home.path().into());
        root.sidebar.start_background_saves();
        let auth = Authorization::memory();
        let token = auth.issue_bearer("archive", Scope::Supervised, SystemTime::now()).unwrap();
        let server = Server::bind_with_mcp("127.0.0.1:0".parse().unwrap(), OsIssuer, TestBackend {
            home: home.path().into(), sidebar: root.settings.phone_sidebar.clone(), supervisor,
        }, Arc::new(SystemTime::now), auth).unwrap();
        let url = format!("http://{}/mcp", server.local_addr());
        let request = std::thread::spawn(move || {
            reqwest::blocking::Client::new().post(url).bearer_auth(format!("{token}.{caller}"))
                .header("content-type", "application/json").body(json!({
                    "jsonrpc":"2.0", "id":1, "method":"tools/call",
                    "params":{"name":"hisyocode_thread_archive","arguments":{"thread_id":id.0}}
                }).to_string()).send().unwrap().error_for_status().unwrap().text().unwrap()
        });
        while !request.is_finished() {
            root.apply_phone_sidebar_edits();
            std::thread::park_timeout(Duration::from_millis(1));
        }
        let reply: Value = serde_json::from_str(&request.join().unwrap()).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        assert!(root.is_archived_thread(&key));
        assert!(matches!(threads::MetaStore::load(home.path()).unwrap().threads[&key].placement,
            threads::Placement::Archived { .. }));
    }

    #[test]
    fn mcp_thread_rename_updates_the_sidebar_from_saved_meta() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript, Supervisor};
        use hisyocode_server::mcp_auth::{Authorization, Scope};
        let home = hisyocode_core::sys::home_dir();
        let mut script = FakeScript::new("claude-rename");
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let id = supervisor.start(&ProviderId("claude".into()), serde_json::from_value(json!({
            "cwd": home.clone(), "permission_mode": hisyocode_core::session::PermissionMode::Supervised, "initial_prompt": "rename"
        })).unwrap()).unwrap();
        let caller = supervisor.mcp_caller(&id).unwrap();
        let mut session = crate::root::tests::session(&id.0, "元のタイトル", TurnStatus::Running);
        session.agent = AgentKind::Claude;
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        root.set_worktree_test_home(&home);
        root.sidebar = crate::sidebar::Sidebar::load_from(home.clone());
        let auth = Authorization::memory();
        let token = auth.issue_bearer("rename", Scope::Supervised, SystemTime::now()).unwrap();
        let server = Server::bind_with_mcp("127.0.0.1:0".parse().unwrap(), OsIssuer, TestBackend {
            home: home.clone(), sidebar: root.settings.phone_sidebar.clone(), supervisor,
        }, Arc::new(SystemTime::now), auth).unwrap();
        let url = format!("http://{}/mcp", server.local_addr());
        let request = std::thread::spawn(move || {
            reqwest::blocking::Client::new().post(url).bearer_auth(format!("{token}.{caller}"))
                .header("content-type", "application/json").body(json!({
                    "jsonrpc":"2.0", "id":1, "method":"tools/call",
                    "params":{"name":"hisyocode_thread_rename","arguments":{"thread_id":id.0,"title":"変更後のタイトル"}}
                }).to_string()).send().unwrap().error_for_status().unwrap().text().unwrap()
        });
        let reply: Value = serde_json::from_str(&request.join().unwrap()).unwrap();
        assert_eq!(reply["result"]["isError"], false, "{reply}");
        let stored = threads::MetaStore::load(&home).unwrap();
        assert_eq!(stored.threads.get(&key).and_then(|meta| meta.title.as_deref()), Some("変更後のタイトル"), "reply: {reply}");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while root.sidebar.store.threads.get(&key).and_then(|meta| meta.title.as_deref()) != Some("変更後のタイトル")
            && std::time::Instant::now() < deadline
        {
            root.sidebar.absorb_disk();
            std::thread::park_timeout(Duration::from_millis(10));
        }
        assert_eq!(root.sidebar.store.threads.get(&key).and_then(|meta| meta.title.as_deref()), Some("変更後のタイトル"));
        assert_eq!(root.presented_title(&session), "変更後のタイトル");
        root.sidebar = crate::sidebar::Sidebar::load_from(home);
        assert_eq!(root.sidebar.store.threads[&key].title.as_deref(), Some("変更後のタイトル"));
        assert_eq!(root.presented_title(&session), "変更後のタイトル");
    }

    #[test]
    fn mcp_thread_pin_and_unpin_update_the_sidebar_from_saved_meta() {
        use hisyocode_core::agent::{FakeAdapter, FakeScript, Supervisor};
        use hisyocode_server::mcp_auth::{Authorization, Scope};
        let home = hisyocode_core::sys::home_dir();
        let mut script = FakeScript::new("claude-pin");
        script.provider_id = Some("claude".into());
        let supervisor = Supervisor::new(vec![Arc::new(FakeAdapter::new(script))]);
        let id = supervisor.start(&ProviderId("claude".into()), serde_json::from_value(json!({
            "cwd": home.clone(), "permission_mode": hisyocode_core::session::PermissionMode::Supervised, "initial_prompt": "pin"
        })).unwrap()).unwrap();
        let caller = supervisor.mcp_caller(&id).unwrap();
        let mut session = crate::root::tests::session(&id.0, "ピン", TurnStatus::Running);
        session.agent = AgentKind::Claude;
        let key = ThreadKey::of(&session);
        let mut root = RootView::with_sessions(vec![session.clone()]);
        root.set_worktree_test_home(&home);
        root.sidebar = crate::sidebar::Sidebar::load_from(home.clone());
        let auth = Authorization::memory();
        let token = auth.issue_bearer("pin", Scope::Supervised, SystemTime::now()).unwrap();
        let server = Server::bind_with_mcp("127.0.0.1:0".parse().unwrap(), OsIssuer, TestBackend {
            home: home.clone(), sidebar: root.settings.phone_sidebar.clone(), supervisor,
        }, Arc::new(SystemTime::now), auth).unwrap();
        let url = format!("http://{}/mcp", server.local_addr());
        for (tool, pinned) in [("hisyocode_thread_pin", true), ("hisyocode_thread_unpin", false)] {
            let (url, bearer, thread) = (url.clone(), format!("{token}.{caller}"), id.0.clone());
            let request = std::thread::spawn(move || {
                reqwest::blocking::Client::new().post(url).bearer_auth(bearer)
                    .header("content-type", "application/json").body(json!({
                        "jsonrpc":"2.0", "id":1, "method":"tools/call",
                        "params":{"name":tool,"arguments":{"thread_id":thread}}
                    }).to_string()).send().unwrap().error_for_status().unwrap().text().unwrap()
            });
            let reply: Value = serde_json::from_str(&request.join().unwrap()).unwrap();
            assert_eq!(reply["result"]["isError"], false, "{reply}");
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while root.sidebar.store.threads.get(&key).is_some_and(|meta| meta.pin.is_some()) != pinned
                && std::time::Instant::now() < deadline
            {
                root.sidebar.absorb_disk();
                std::thread::park_timeout(Duration::from_millis(10));
            }
            assert_eq!(root.sidebar.store.threads.get(&key).is_some_and(|meta| meta.pin.is_some()), pinned, "{tool}");
        }
    }

    #[test]
    fn sidebar_phone_archive_automatically_archives_managed_worktree() {
        let home = tempfile::tempdir().unwrap();
        let repo = home.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        for args in [
            &["init", "-b", "main"][..],
            &["-c", "user.name=test", "-c", "user.email=test@example.org", "commit", "--allow-empty", "-m", "init"],
        ] {
            let output = hisyocode_core::sys::cmd("git").args(args).current_dir(&repo).output().unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        }
        let path = hisyocode_core::worktrees::create_worktree(&repo, "phone", &home.path().join(".hisyocode")).unwrap();
        std::fs::write(path.join("change.txt"), "phone archive").unwrap();
        write_chat(home.path(), "h-worktree", "codex", path.to_str().unwrap(), 1, NOW - 1_000);
        let mut root = fixture(home.path());
        root.set_worktree_test_home(home.path());
        root.sidebar = crate::sidebar::Sidebar::load_from(home.path().into());
        root.fill.prefs.worktree_cleanup.archive_on_thread_archive = true;
        let server = server(&root, home.path());
        let origin = format!("http://{}", server.local_addr());
        let qr = server.relay_claimer().issue_phone_invite().url(&origin);
        let client = reqwest::blocking::Client::builder().timeout(Duration::from_secs(10)).build().unwrap();
        let response = client.post(format!("{origin}/pair"))
            .header("origin", &origin)
            .header("x-hisyocode-token-scope", "phone")
            .header("x-hisyocode-pairing-code", qr.split_once("#k=").unwrap().1)
            .header("x-hisyocode-device-name", "Safari")
            .header("content-length", "0")
            .send().unwrap().error_for_status().unwrap();
        let cookie = response.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap().to_owned();
        let key = "codex/h-worktree";
        let rpc = std::thread::spawn(move || {
            let frame = json!({ "id": "archive", "method": "phone.archive", "body": { "key": key } });
            let response = client.post(format!("{origin}/phone")).header("origin", &origin)
                .header("cookie", cookie).header("content-type", "application/json")
                .body(frame.to_string()).send().unwrap().error_for_status().unwrap().text().unwrap();
            serde_json::from_str::<Value>(&response).unwrap()
        });
        while !rpc.is_finished() {
            root.apply_phone_sidebar_edits();
            std::thread::park_timeout(Duration::from_millis(1));
        }
        let response = rpc.join().unwrap();
        assert!(response.get("error").is_none_or(Value::is_null), "{response}");
        assert!(!path.exists());
        let record = hisyocode_core::worktrees::load_archived_worktree(home.path(), key).unwrap();
        assert_eq!(record.changed_files, ["change.txt"]);
    }

    #[test]
    fn web_api_matches_desktop_sidebar_and_reads_cached_history() {
        let home = tempfile::tempdir().unwrap();
        let mut root = fixture(home.path());
        let server = server(&root, home.path());
        let origin = format!("http://{}", server.local_addr());
        let qr = server.relay_claimer().issue_phone_invite().url(&origin);
        let client = reqwest::blocking::Client::new();
        let reply = client.post(format!("{origin}/pair"))
            .header("origin", &origin)
            .header("x-hisyocode-token-scope", "phone")
            .header("x-hisyocode-pairing-code", qr.split_once("#k=").unwrap().1)
            .header("x-hisyocode-device-name", "Safari")
            .header("content-length", "0")
            .send().unwrap().error_for_status().unwrap();
        let cookie = reply.headers()["set-cookie"].to_str().unwrap().split(';').next().unwrap();
        let rpc = |method: &str, body| -> Value {
            let frame = json!({ "id": "test", "method": method, "body": body });
            let response = client.post(format!("{origin}/phone")).header("origin", &origin)
                .header("cookie", cookie).header("content-type", "application/json")
                .body(frame.to_string()).send().unwrap().error_for_status().unwrap().text().unwrap();
            serde_json::from_str(&response).unwrap()
        };
        for grouped in [true, false] {
            root.workspaces.grouped = Some(grouped);
            root.publish_phone_sidebar(&root.compute_sidebar_index());
            let reply = rpc("phone.list", json!({}));
            let sections = reply["body"]["sections"].as_array().unwrap();
            let actual = json!(sections.iter().map(|section| json!([
                section["id"], section["group"], section["name"],
                section["threads"].as_array().unwrap().iter().map(|row| &row["key"]).collect::<Vec<_>>(),
            ])).collect::<Vec<_>>());
            assert_eq!(actual, desktop_rows(&root));
            assert_eq!(sections.iter().any(|section| section["name"] == "アプリ開発"), grouped);
            let keys = sections.iter().flat_map(|section| section["threads"].as_array().unwrap())
                .map(|row| row["key"].as_str().unwrap()).collect::<Vec<_>>();
            assert_eq!(keys, root.visible_sidebar_keys().iter().map(|key| key.0.as_str()).collect::<Vec<_>>());
        }
        root.workspaces.grouped = Some(true);
        let groups = |response: &Value| {
            response["body"]["sections"].as_array().unwrap().iter()
                .filter(|section| section["group"].is_null())
                .map(|section| section["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        };
        root.publish_phone_sidebar(&root.compute_sidebar_index());
        let before = rpc("phone.list", json!({}));
        let mut order = groups(&before);
        assert_eq!(order[0], "workspace:1");
        let first = order.remove(0);
        order.insert(1, first);
        hisyocode_core::sidebar_layout::save_project_order(home.path(), order.clone()).unwrap();
        root.fill.sidebar = hisyocode_core::sidebar_layout::load(home.path());
        root.publish_phone_sidebar(&root.compute_sidebar_index());
        assert_eq!(groups(&rpc("phone.list", json!({}))), order);
        for hidden in ["codex/h-archive", "codex/h-deleted", "codex/h-hidden-project", "claude/external"] {
            assert_eq!(rpc("phone.detail", json!({"key": hidden}))["error"], "スレッドが見つかりません");
        }
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut snapshot = root.phone_sidebar_snapshot(&root.compute_sidebar_index());
        let history = snapshot.history.take().unwrap();
        snapshot.history = Some(Arc::new({
            let reads = reads.clone();
            move |id, before, limit| {
                let page = history(id, before, limit)?;
                reads.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                Some(page)
            }
        }));
        root.settings.phone_sidebar.publish(snapshot);
        let detail = rpc("phone.detail", json!({"key": CHAT, "web": true}))["body"].clone();
        assert_eq!(detail["thread"]["title"], "リリース手順");
        assert_eq!(detail["totalTurns"], 27);
        assert_eq!(detail["turns"].as_array().unwrap().len(), 25);
        assert!(detail["turns"][0].to_string().contains("リリース手順を確認します（3）"));
        let before = &detail["turns"][0]["index"];
        let older = rpc("phone.detail", json!({"key": CHAT, "before": before, "web": true}))["body"].clone();
        assert_eq!(older["turns"].as_array().unwrap().len(), 2);
        assert!(older["turns"][0].to_string().contains("リリース手順を確認します（1）"));
        assert_eq!(reads.load(std::sync::atomic::Ordering::Relaxed), 2);

        root.list_mode = ListMode::Status;
        root.publish_phone_sidebar(&root.compute_sidebar_index());
        let pinned = rpc("phone.list", json!({}))["body"]["sections"].as_array().unwrap().iter()
            .find(|section| section["id"].as_str().unwrap().ends_with("/pinned")).unwrap()["threads"].clone();
        assert_eq!(pinned[0]["key"], "claude/h-pinned-first");
        assert_eq!(pinned[1]["key"], "codex/h-pinned-second");

        root.workspaces.grouped = Some(false);
        let key = ThreadKey("claude/h-running".into());
        root.mark_thread_unread(&key, true);
        root.sidebar.store.pin(key.clone(), NOW);
        root.sidebar.store.save(home.path()).unwrap();
        let index = root.compute_sidebar_index();
        let group = &index.membership[&key].0;
        let working = format!("{group}/working");
        root.publish_phone_sidebar(&index);
        root.workspaces.collapsed_sections.insert(working.clone());
        root.publish_phone_sidebar(&index);

        let unpinned = rpc("phone.pinThread", json!({ "key": key, "pin": { "action": "unpin" } }));
        assert_eq!(unpinned["error"], Value::Null, "{unpinned}");
        let reply = rpc("phone.list", json!({}));
        let sections = reply["body"]["sections"].as_array().unwrap();
        let section = sections.iter().find(|section| section["id"] == working).unwrap();
        assert_eq!(section["threads"], json!([]));
        assert_eq!(section["unreadCount"], 1);
        assert!(sections.iter().flat_map(|section| section["threads"].as_array().unwrap())
            .all(|row| row["key"] != key.0));

        root.sidebar.store = threads::MetaStore::load(home.path()).unwrap();
        root.publish_phone_sidebar(&root.compute_sidebar_index());
        let detail = rpc("phone.detail", json!({ "key": key, "threadId": "h-running" }));
        assert_eq!(detail["error"], Value::Null, "{detail}");
        assert_eq!(detail["body"]["thread"]["key"], key.0);
        let read = rpc("phone.read", json!({ "key": key, "observed": detail["body"]["observed"] }));
        assert_eq!(read["error"], Value::Null, "{read}");
        let sent = rpc("phone.send", json!({
            "key": key, "threadId": "h-running", "parts": [{ "type": "text", "text": "続けて" }]
        }));
        assert_eq!(sent["error"], Value::Null, "{sent}");
        assert_eq!(sent["body"]["queued"], true);
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_archive_preview_webkit() {
        let home = tempfile::tempdir().unwrap();
        let mut root = fixture(home.path());
        let server = server(&root, home.path());
        let origin = format!("http://{}", server.local_addr());
        let rows = desktop_rows(&root).to_string();
        let mut child = hisyocode_core::sys::cmd("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../server/tests/webkit-sidebar.cjs"))
            .arg(server.relay_claimer().issue_phone_invite().url(&origin))
            .args([&rows, &rows, "--archive-preview"])
            .spawn().unwrap();
        let status = loop {
            if root.apply_phone_sidebar_edits() {
                root.publish_phone_sidebar(&root.compute_sidebar_index());
            }
            if let Some(status) = child.try_wait().unwrap() {
                break status;
            }
            std::thread::park_timeout(Duration::from_millis(10));
        };
        assert!(status.success());
        assert!(root.is_archived_thread(&ThreadKey("claude/h-running".into())));
    }

    #[test]
    #[ignore = "requires Node.js and Playwright WebKit"]
    fn phone_sidebar_webkit() {
        let home = tempfile::tempdir().unwrap();
        let mut root = fixture(home.path());
        let server = server(&root, home.path());
        let origin = format!("http://{}", server.local_addr());
        let grouped = desktop_rows(&root);
        root.workspaces.grouped = Some(false);
        let ungrouped = desktop_rows(&root);
        let mut child = Command::new("node")
            .arg(concat!(env!("CARGO_MANIFEST_DIR"), "/../server/tests/webkit-sidebar.cjs"))
            .arg(server.relay_claimer().issue_phone_invite().url(&origin))
            .arg(grouped.to_string()).arg(ungrouped.to_string())
            .stdout(Stdio::piped()).spawn().unwrap();
        for line in BufReader::new(child.stdout.take().unwrap()).lines() {
            let line = line.unwrap();
            if line == "ungroup" {
                root.publish_phone_sidebar(&root.compute_sidebar_index());
            } else {
                println!("{line}");
            }
        }
        assert!(child.wait().unwrap().success());
    }
}
