use super::*;

#[derive(Clone, Copy)]
pub(in crate::root) struct SidebarFold {
    pub(in crate::root) open: bool,
    pub(in crate::root) started: Instant,
    pub(in crate::root) from: f32,
}

impl SidebarFold {
    pub(in crate::root) fn progress(self, now: Instant) -> (f32, bool) {
        let duration = if self.open { crate::theme::MOTION_BASE } else { crate::theme::MOTION_FAST };
        let progress = now.saturating_duration_since(self.started).as_secs_f32() / duration.as_secs_f32();
        let (to, progress) = if self.open { (1., crate::theme::ease_out(progress.min(1.))) }
            else { (0., crate::theme::ease_exit(progress.min(1.))) };
        (self.from + (to - self.from) * progress, progress < 1.)
    }
}

pub(in crate::root) struct SidebarThreadRow {
    pub(in crate::root) key: ThreadKey,
    pub(in crate::root) depth: usize,
    pub(in crate::root) kid_count: usize,
    pub(in crate::root) unread_children: u64,
    pub(in crate::root) open: bool,
    pub(in crate::root) selected: bool,
    pub(in crate::root) archived: bool,
    pub(in crate::root) status: RowStatus,
}

pub(in crate::root) enum SidebarContext {
    Thread(ThreadKey),
    Folder(String),
    SessionGroup(String),
    Unread { keys: Vec<ThreadKey>, web: Vec<String>, workspace: Option<u64>, group: Option<String> },
}

impl RootView {
    pub fn sidebar_sections(&self) -> Vec<(String, String, Vec<ThreadKey>)> {
        self.sidebar_layout().0
    }

    pub(in crate::root) fn sidebar_layout(&self) -> SidebarLayout {
        let mut layout = self.sidebar_layout_cache.as_ref().filter(|_| self.desktop_services)
            .map_or_else(|| self.compute_sidebar_index().layout, |index| index.layout.clone());
        self.sidebar_filter.hide_provider_segments(&mut layout);
        layout
    }

    pub(in crate::root) fn section_open(&self, name: &str) -> bool {
        if name == ARCHIVE_SECTION {
            return self.workspaces.archive_expanded;
        }
        workspaces::sidebar_group(name).is_none_or(|group| self.sidebar_group_open(group))
            && !self.workspaces.collapsed_sections.contains(name)
    }

    pub(in crate::root) fn reveal_thread_in_sidebar(&mut self, key: &ThreadKey, has_parent: bool) {
        if !has_parent && !self.workspaces.all_collapsed
            && self.workspaces.collapsed.is_empty() && self.workspaces.collapsed_sections.is_empty()
            && !self.session_groups.all_collapsed && self.session_groups.collapsed.is_empty()
            && (self.workspaces.archive_expanded || !threads::is_archived(self.sidebar.store.threads.get(key)))
        {
            return;
        }
        let (sections, parents, _) = self.sidebar_layout();
        let mut row = key;
        while let Some(parent) = parents.get(row) {
            self.open_children.insert(parent.clone(), true);
            row = parent;
        }
        let Some((section, _, _)) = sections.iter().find(|(_, _, keys)| keys.contains(row)) else {
            return;
        };
        if let Err(error) = self.reveal_sidebar_section(section) {
            hisyocode_core::dlog::err("sidebar_reveal_section", &error);
        }
    }

    pub(in crate::root) fn section_rows(
        &self,
        name: &str,
        keys: &[ThreadKey],
        parents: &BTreeMap<ThreadKey, ThreadKey>,
        children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
        statuses: &SidebarStatuses,
    ) -> Vec<(usize, ThreadKey, usize, usize, bool)> {
        self.expanded_section_rows(keys, parents, children, statuses, self.section_open(name))
    }

    pub(in crate::root) fn expanded_section_rows(
        &self,
        keys: &[ThreadKey],
        parents: &BTreeMap<ThreadKey, ThreadKey>,
        children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
        statuses: &SidebarStatuses,
        open: bool,
    ) -> Vec<(usize, ThreadKey, usize, usize, bool)> {
        let mut rows = Vec::new();
        if open {
            for (index, key) in keys.iter().enumerate().filter(|(_, key)| !parents.contains_key(*key)) {
                if self.sidebar.collapsed {
                    rows.push((index, key.clone(), 0, 0, false));
                } else {
                    self.sidebar_rows(key.clone(), index, 0, children, statuses, &mut rows);
                }
            }
        }
        rows
    }

    pub(in crate::root) fn sidebar_rows(
        &self,
        key: ThreadKey,
        index: usize,
        depth: usize,
        children: &BTreeMap<ThreadKey, Vec<ThreadKey>>,
        statuses: &SidebarStatuses,
        rows: &mut Vec<(usize, ThreadKey, usize, usize, bool)>,
    ) {
        let kids = children.get(&key).map_or(&[][..], Vec::as_slice);
        let open = self.children_open(&key, kids, statuses);
        rows.push((index, key, depth, kids.len(), open));
        if open {
            for child in kids {
                self.sidebar_rows(child.clone(), index, depth + 1, children, statuses, rows);
            }
        }
    }

    pub(in crate::root) fn children_open(&self, key: &ThreadKey, children: &[ThreadKey], statuses: &SidebarStatuses) -> bool {
        self.open_children.get(key).copied().unwrap_or_else(|| statuses.opens(key, children))
    }

    pub(in crate::root) fn section_has_pending(
        keys: &[ThreadKey],
        parents: &BTreeMap<ThreadKey, ThreadKey>,
        statuses: &SidebarStatuses,
    ) -> bool {
        keys.iter().any(|key| !parents.contains_key(key) && statuses.pending(key))
    }

    #[cfg(test)]
    pub(in crate::root) fn tree_row_status(&self, key: &ThreadKey, children: &BTreeMap<ThreadKey, Vec<ThreadKey>>) -> RowStatus {
        session_list::rollup_status(key, children, &|key| self.sidebar_row_status(key))
    }

    pub(in crate::root) fn sidebar_row_status(&self, key: &ThreadKey) -> RowStatus {
        if let Some((remote_id, thread_id)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) {
            if let Some(remote) = self.remotes.iter().find(|remote| remote.remote.id == remote_id) {
                return remote.thread_status(&ThreadId(thread_id.to_owned()));
            }
        }
        self.sidebar_session(key).map_or(RowStatus::Completed, |session| self.local_row_status(session))
    }

    pub(crate) fn thread_anchor(&self, key: &ThreadKey) -> ThreadKey {
        self.provider_switch.store.resolve_anchor(key)
    }

    pub(crate) fn is_thread_anchor(&self, key: &ThreadKey) -> bool {
        self.thread_anchor(key) == *key
    }

    pub(crate) fn local_pending_ids(&self, session: &Session) -> BTreeSet<String> {
        let id = self.active_switch_thread_id(session);
        if let Some(thread) = self.live.thread_info(id) {
            return self.live.pending.iter()
                .filter(|(id, _)| *id == thread.thread_id && !thread.status.is_exited()
                    && thread.pending_approvals_count > 0)
                .map(|(_, request)| request.id.clone()).collect();
        }
        self.active_switch_session(session).pending_approvals.iter()
            .map(|request| request.call_id.clone()).collect()
    }

    pub(crate) fn local_row_status(&self, session: &Session) -> RowStatus {
        let active = self.active_switch_session(session);
        let stored = session_list::row_status(active);
        let id = self.active_switch_thread_id(session);
        use hisyocode_core::agent::SessionStatus;
        let thread = match self.live.thread_info(id) {
            Some(thread) if !thread.status.is_exited() => thread,
            _ if self.resources.stopped.contains_key(id) =>
                return RowStatus::Attention(session_list::AttentionReason::Stopped),
            _ => return stored,
        };
        if thread.status == SessionStatus::Idle
            && matches!(session_list::last_turn_status(active), TurnStatus::Failed(_))
        {
            stored
        } else {
            self.live.thread_status(thread)
        }
    }

    pub(crate) fn presented_title<'a>(&'a self, session: &'a Session) -> &'a str {
        let key = ThreadKey::of(session);
        let meta = self.sidebar.store.threads.get(&key);
        let named_summary = self.list.index_of(&key).and_then(|index| self.list.sessions.get(index))
            .filter(|session| session.title_from_provider);
        if let Some(title) = hisyocode_core::session::titles::preferred(named_summary.unwrap_or(session), meta).filter(|title| !title.trim().is_empty()) {
            return title;
        }
        self.live.thread_info(&session.id.0).and_then(|info| info.prompt_title.as_deref())
            .unwrap_or_else(|| session_list::display_title(session))
    }

    pub(crate) fn sidebar_session(&self, key: &ThreadKey) -> Option<&Session> {
        Self::session_for_key(&self.remotes, &self.list, key)
            .or_else(|| self.refresh.owned_previews.get(key))
    }

/// フォルダごとの見出し。名前・アイコン・ピン・アーカイブを反映する。
    pub fn project_sections(&self) -> Vec<(String, String, Vec<ThreadKey>)> {
        sidebar_index::project_sections(&self.list.sessions, &self.sidebar.store, &self.refresh.frame.projects, self.fill.sidebar.sort)
    }

    pub fn project_label(&self) -> String {
        let fallback = self.current_project();
        let Some(cwd) = self.active_cwd() else {
            return fallback;
        };
        let store = hisyocode_core::project::project_meta::load(&hisyocode_core::sys::home_dir());
        hisyocode_core::project::project_meta::label(hisyocode_core::project::project_meta::get(&store, &cwd), &fallback)
    }
}

pub(in crate::root) fn project_label_path(path: &str) -> String {
    if hisyocode_core::git::worktrees::is_scratch_path_str(path) {
        return "一時作業".into();
    }
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_default()
}
