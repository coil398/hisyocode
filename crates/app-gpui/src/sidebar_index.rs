use std::collections::HashMap;

use hisyocode_core::agent::ThreadInfo;
use hisyocode_core::{project_meta, workspaces::Workspaces};

use super::*;
use crate::session_list::AttentionReason;

#[derive(Default)]
pub(super) struct SidebarIndex {
    pub layout: SidebarLayout,
    pub statuses: SidebarStatuses,
    pub owned_revision: (u64, u64),
    unread: std::cell::RefCell<Option<(u64, SidebarUnread)>>,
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
}

impl SidebarStatuses {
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
    workspaces: Workspaces,
    projects: project_meta::Store,
    meta: threads::MetaStore,
    expired_snoozes: usize,
    fresh_workspaces: BTreeMap<ThreadKey, u64>,
}

impl SidebarRequest {
    fn capture(root: &RootView) -> Self {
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
            workspaces: root.workspaces.clone(),
            projects: root.refresh.frame.projects.clone(),
            meta: root.sidebar.store.clone(),
            expired_snoozes,
            fresh_workspaces: root
                .fresh_launches
                .iter()
                .filter_map(|(key, launch)| Some((key.clone(), launch.workspace?)))
                .collect(),
        }
    }
}

struct RemoteRows {
    id: String,
    name: String,
    connection: &'static str,
    connected: bool,
    live: Vec<ThreadInfo>,
    pending: Vec<(ThreadId, ApprovalRequest)>,
    sessions: HashMap<ThreadId, Arc<Session>>,
}

impl RemoteRows {
    fn capture(remote: &RemotePanel) -> Self {
        Self {
            id: remote.remote.id.clone(),
            name: remote.remote.name.clone(),
            connection: remote.connection_label(),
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
        let local = threads::sections(sessions, &request.meta, now);
        let mut sections = if request.mode == ListMode::Project {
            project_sections(sessions, &request.meta, &request.projects)
        } else {
            [
                ("pinned", local.pinned),
                ("active", local.active),
                ("working", local.working),
                ("settled", local.settled),
                ("snoozed", local.snoozed),
            ]
            .into_iter()
            .map(|(id, keys)| (id.to_owned(), Sidebar::section_label(id).to_owned(), keys))
            .collect()
        };
        let visible: BTreeSet<_> = sections
            .iter()
            .flat_map(|(_, _, keys)| keys.iter().cloned())
            .collect();
        let (mut parents, mut children) = session_list::thread_tree(sessions, &visible);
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
            own.insert(key, status);
        }
        let insert_at = sections
            .iter()
            .position(|(name, _, _)| name == "settled")
            .unwrap_or(sections.len());
        sections.splice(
            insert_at..insert_at,
            remotes.iter().map(|remote| {
                let pending = pending_counts(&remote.pending);
                let section = format!("@{}", remote.id);
                let mut keys = Vec::new();
                for info in &remote.live {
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
                    keys.push(key);
                }
                keys.sort_by_key(|key| own[key].priority());
                (
                    section,
                    format!("{} · {}", remote.name, remote.connection),
                    keys,
                )
            }),
        );
        let (mut sections, statuses) = RootView::grouped_sidebar_sections(
            &request.workspaces,
            sections,
            &membership,
            &mut parents,
            &mut children,
            &own,
        );
        for keys in children.values_mut() {
            keys.sort_by_key(|key| statuses.get(key).priority());
        }
        sections.push((
            ARCHIVE_SECTION.into(),
            Sidebar::section_label(ARCHIVE_SECTION).into(),
            local.archived,
        ));
        Self {
            layout: (sections, parents, children),
            statuses,
            owned_revision: request.owned_revision,
            unread: Default::default(),
        }
    }
}

impl SidebarRequest {
    fn group(
        &self,
        key: &ThreadKey,
        session: Option<&Session>,
        location: &Location,
        remote: Option<&RemoteRows>,
    ) -> (String, String) {
        use super::workspaces::{folder_key_part, folder_name};
        let cwd = session.and_then(|session| session.cwd.as_deref());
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
        let mut name = if path.is_empty() {
            "その他".into()
        } else {
            folder_name(&path)
        };
        if self.mode == ListMode::Project && remote.is_none() {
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
        let path = folder_key_part(if trimmed.is_empty() { &path } else { trimmed });
        (format!("folder:{host}:{location}:{path}"), name)
    }
}

pub(super) fn project_sections(
    sessions: &[Session],
    meta: &threads::MetaStore,
    projects: &project_meta::Store,
) -> workspaces::Sections {
    let by_key: HashMap<_, _> = sessions
        .iter()
        .map(|session| (ThreadKey::of(session), session))
        .collect();
    let mut rows: Vec<_> = threads::project_groups(sessions, meta)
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
    pub(super) fn compute_sidebar_index(&self) -> SidebarIndex {
        let request = SidebarRequest::capture(self);
        let remotes = self
            .remotes
            .iter()
            .map(RemoteRows::capture)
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
            return;
        }
        let request = Arc::new(request);
        self.sidebar_request = Some(request.clone());
        let sessions = self.list.sessions.clone();
        let remotes = self
            .remotes
            .iter()
            .map(RemoteRows::capture)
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
                    root.sidebar_layout_cache = Some(Rc::new(index));
                    cx.notify();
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
}
