use std::borrow::Cow;
use std::collections::HashMap;

use hisyocode_core::agent::ThreadInfo;
use hisyocode_core::{project::project_meta, project::workspaces::Workspaces};
use hisyocode_server::phone::phone_sidebar::{LaunchProject, SidebarGroup, SidebarSection, SidebarSnapshot, SidebarThread};

use super::*;
use crate::session_list::AttentionReason;

#[derive(Default)]
pub(in crate::root) struct SidebarIndex {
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
    defaults: hisyocode_core::providers::defaults::Defaults,
    rail: bool,
    show_working: bool,
    open_children: BTreeMap<ThreadKey, bool>,
    collapsed_sections: BTreeSet<String>,
    archive_expanded: bool,
    project_starts: BTreeSet<(hisyocode_core::project::work_split::UuidString, hisyocode_core::project::work_split::UuidString)>,
}

#[derive(Default)]
pub(in crate::root) struct SidebarUnread {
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
    pub(in crate::root) fn agent_project_group(&self, key: &ThreadKey) -> Option<&str> {
        let (group, _) = self.membership.get(key)?;
        projects::is_group(group).then_some(group)
    }

    pub(in crate::root) fn session_group_id(&self, key: &ThreadKey) -> Option<&str> {
        let (group, _) = self.membership.get(key)?;
        session_groups_ui::group_id(group)
    }

    /// デスクトップの一覧に出す分。
    pub(in crate::root) fn view(&self) -> &SidebarLayout {
        self.filtered.as_ref().unwrap_or(&self.layout)
    }

    pub(in crate::root) fn unread(&self, state: &super::unread::Unread) -> std::cell::Ref<'_, SidebarUnread> {
        if self.unread.borrow().as_ref().is_none_or(|(revision, _)| *revision != state.revision) {
            *self.unread.borrow_mut() = Some((state.revision, SidebarUnread::count(&self.layout, state.threads())));
        }
        std::cell::Ref::map(self.unread.borrow(), |cached| &cached.as_ref().unwrap().1)
    }
}

#[derive(Default)]
pub(in crate::root) struct SidebarStatuses {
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
pub(in crate::root) struct SidebarRequest {
    owned_revision: (u64, u64),
    remotes: Vec<(String, u64)>,
    live: Vec<ThreadInfo>,
    pending: Vec<(ThreadId, ApprovalRequest)>,
    mode: ListMode,
    sort: hisyocode_core::settings::sidebar_layout::ThreadSort,
    filter: super::SidebarFilter,
    workspaces: Workspaces,
    agent_projects: Arc<projects::Projects>,
    session_groups: Arc<hisyocode_core::project::session_groups::SessionGroups>,
    active_segments: BTreeMap<ThreadKey, ThreadKey>,
    launchers: BTreeMap<ThreadKey, ThreadKey>,
    owned_aliases: BTreeMap<ThreadKey, ThreadKey>,
    fresh_projects: BTreeMap<ThreadKey, hisyocode_core::project::work_split::UuidString>,
    projects: project_meta::Store,
    project_order: Vec<String>,
    meta: threads::MetaStore,
    expired_snoozes: usize,
    fresh_workspaces: BTreeMap<ThreadKey, u64>,
    unread: BTreeSet<ThreadKey>,
}

impl SidebarRequest {
    pub(in crate::root) fn capture(root: &RootView) -> Self {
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
            session_groups: root.session_groups.clone(),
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

pub(in crate::root) struct RemoteRows {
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
            if ancestor != key && (projects::is_group(&membership[ancestor].0) || session_groups_ui::is_group(&membership[ancestor].0)) {
                membership.insert(key.clone(), membership[ancestor].clone());
            }
        }
        let (project_settled, other_settled): (Vec<_>, Vec<_>) = settled.into_iter()
            .partition(|key| membership.get(key).is_some_and(|(group, _)| projects::is_group(group) || session_groups_ui::is_group(group)));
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
                    let group = request.group(&key, session, &location, Some(remote));
                    let in_custom_group = session_groups_ui::is_group(&group.0);
                    membership.insert(key.clone(), group);
                    own.insert(key.clone(), status);
                    if !in_custom_group {
                        if let Some(pin) = info.sidebar.as_ref().and_then(|state| state.pin) {
                            pins.push((pin, key));
                            continue;
                        }
                    }
                    keys.push(key);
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
                if own != target && (!launched.contains(ancestor) || projects::is_group(own) || projects::is_group(target) || session_groups_ui::is_group(own) || session_groups_ui::is_group(target)) {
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
            &request.session_groups,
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
                if projects::is_group(name) || session_groups_ui::is_group(name) { return true; }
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
            let pins = local_pins.into_iter().filter(|key| visible.contains(key) && !projects::is_group(&membership[key].0) && !session_groups_ui::is_group(&membership[key].0)).collect::<Vec<_>>();
            if !pins.is_empty() {
                let index = sections.iter().take_while(|(id, _, _)| session_groups_ui::is_group(id) || projects::is_group(id)).count();
                sections.insert(index, ("host/pinned".into(), "ピン留め".into(), pins));
            }
        }
        let pins_start = sections.iter().take_while(|(id, _, _)| session_groups_ui::is_group(id) || projects::is_group(id) || id == "host/pinned").count();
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
    pub(in crate::root) fn group(
        &self,
        key: &ThreadKey,
        session: Option<&Session>,
        location: &Location,
        remote: Option<&RemoteRows>,
    ) -> (String, String) {
        use super::workspaces::{folder_key_part, folder_name};
        let active = if remote.is_none() {
            self.active_segments.get(key).unwrap_or(key)
        } else {
            key
        };
        let custom_group = self.session_groups.group_of(key)
            .or_else(|| self.session_groups.group_of(active))
            .or_else(|| (remote.is_none()).then(|| {
                self.owned_aliases.get(active).and_then(|owned| self.session_groups.group_of(owned))
            }).flatten());
        if let Some(group) = custom_group {
            return (session_groups_ui::group_section(&group.id), group.name.clone());
        }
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
        let scratch = hisyocode_core::git::worktrees::is_scratch_path_str(&path);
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
        let path = if hisyocode_core::git::worktrees::is_scratch_path_str(&path) {
            folder_key_part("scratch")
        } else {
            folder_key_part(if trimmed.is_empty() { &path } else { trimmed })
        };
        (format!("folder:{host}:{location}:{path}"), name)
    }
}

pub(in crate::root) fn project_sections(
    sessions: &[Session],
    meta: &threads::MetaStore,
    projects: &project_meta::Store,
    sort: hisyocode_core::settings::sidebar_layout::ThreadSort,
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
    pub(in crate::root) fn owned_sidebar_sessions(&self) -> Cow<'_, [Session]> {
        if self.refresh.owned_previews.is_empty() {
            return Cow::Borrowed(&self.list.sessions);
        }
        let mut sessions = self.list.sessions.clone();
        sessions.extend(self.refresh.owned_previews.iter()
            .filter(|(key, _)| self.list.index_of(key).is_none())
            .map(|(_, session)| session.clone()));
        Cow::Owned(sessions)
    }

    pub(in crate::root) fn apply_phone_sidebar_edits(&mut self) -> bool {
        use hisyocode_server::phone::phone_sidebar::Edit;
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

        let sessions: Vec<_> = self.list.sessions.iter().filter(|session| {
            let key = ThreadKey::of(session);
            !self.refresh.owned_previews.contains_key(&key)
                && !self.list.is_opened_external(&key)
                && !self.sidebar_filter.switch_hidden.contains(&key)
        }).cloned().collect();
        let preview_index = (!self.refresh.owned_previews.is_empty()).then(|| {
            let request = SidebarRequest::capture(self);
            SidebarIndex::build(&request, &sessions, &[], self.sidebar.now_ms)
        });
        let index = preview_index.as_ref().unwrap_or(index);

        let (sections, parents, _) = &index.layout;
        let unread = index.unread(&self.unread);
        let local = |key: &ThreadKey| !key.0.starts_with('@') && !self.list.is_opened_external(key);
        let local_groups: BTreeSet<_> = sections.iter()
            .filter(|(_, _, keys)| keys.iter().any(local))
            .filter_map(|(name, _, _)| workspaces::sidebar_group(name))
            .collect();
        let mut mirror = Vec::new();
        for (name, label, keys) in sections {
            if name.starts_with('@') {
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
                    unread_count: unread.groups.get(name).copied().unwrap_or(0), collapsed: false, threads: Vec::new(),
                });
                continue;
            }
            if name != ARCHIVE_SECTION && name != DONE_SECTION
                && !keys.iter().any(|key| local(key) && !parents.contains_key(key)) {
                continue;
            }
            let mut rows = Vec::new();
            for key in keys.iter().filter(|key| !parents.contains_key(*key)) {
                self.phone_thread_rows(key, 0, index, &mut rows);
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
                collapsed: false,
                threads,
            });
        }
        let projects = &self.refresh.frame.projects;
        let mut seen = BTreeSet::new();
        let launch = sessions.iter().filter(|session| {
            let key = ThreadKey::of(session);
            let meta = self.sidebar.store.threads.get(&key);
            !threads::is_deleted(meta) && !threads::is_archived(meta)
        }).filter_map(|session| Some((session.cwd.as_deref()?, self.live.session_location(session))))
            .chain(projects.projects.iter().map(|project| (std::path::Path::new(&project.path), Location::Native)))
            .filter_map(|(cwd, location)| {
                if hisyocode_core::git::worktrees::is_scratch_path_str(&cwd.to_string_lossy()) {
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
            let tasks = board.tasks.iter().filter_map(|task| {
                let activity = self.project_task_activity(&project.id, task);
                if activity.key.as_ref().is_some_and(|key| self.refresh.owned_previews.contains_key(key)) {
                    return None;
                }
                Some((task.id.clone(), (task.thread.clone(), activity)))
            }).collect();
            let coordinator = board.coordinator.clone().map(|saved| {
                let resolved = self.board_coordinator(board)
                    .filter(|key| !self.refresh.owned_previews.contains_key(key));
                (saved, resolved)
            });
            Some((project.id.clone(), hisyocode_server::phone::phone_sidebar::ProjectBoardThreads { coordinator, tasks }))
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
        if self.initial_list_pending() && !self.list.sessions.iter().any(|session| {
            !self.refresh.owned_previews.contains_key(&ThreadKey::of(session))
        }) {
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

    pub(in crate::root) fn compute_sidebar_index(&self) -> SidebarIndex {
        let request = SidebarRequest::capture(self);
        let remotes = self
            .remotes
            .iter()
            .map(|remote| RemoteRows::capture(remote, self.fill.prefs.language))
            .collect::<Vec<_>>();
        let sessions = self.owned_sidebar_sessions();
        SidebarIndex::build(&request, &sessions, &remotes, self.sidebar.now_ms)
    }

    pub(in crate::root) fn request_sidebar_index(&mut self, cx: &mut Context<Self>) {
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
        let sessions = self.owned_sidebar_sessions().into_owned();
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
                        root.notify_regions(root_regions::REGION_SIDEBAR, cx);
                    }
                }
            });
        }));
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod phone_tests;
