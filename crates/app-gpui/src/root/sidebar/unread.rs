use hisyocode_core::sys::now_ms;
use std::collections::{BTreeMap, BTreeSet};
use gpui::{App, Window};
use hisyocode_core::desktop::notify::{self, Activity, Kind, OsSink};
#[cfg(test)]
use hisyocode_core::desktop::notify::Sink;
use hisyocode_core::threads::ThreadKey;
pub(in crate::root) use hisyocode_core::ui_prefs::ThreadReads;
use serde::Deserialize;

use super::{RootView, SidebarContext};

fn notification_kind(
    prefs: &hisyocode_core::ui_prefs::NotifyPrefs,
    activity: Option<Activity>,
    previous: Option<(u64, u64)>,
    started_at: u64,
    is_new: bool,
    initial: bool,
    seen: bool,
    became_unread: Option<Kind>,
) -> Option<Kind> {
    let fresh = !initial && activity.is_some_and(|activity| Some(activity.marker()) > previous)
        && !(is_new && activity.is_some_and(|activity| activity.at <= started_at));
    let always_completed = fresh && activity.is_some_and(|activity| activity.kind == Kind::Completed)
        && prefs.completed == hisyocode_core::ui_prefs::CompletedNotify::Always;
    became_unread.or(always_completed.then_some(Kind::Completed))
        .filter(|kind| prefs.allows(*kind, seen))
}

#[derive(Clone, PartialEq, Eq)]
enum Visible {
    Thread(ThreadKey),
    Web(String),
}

#[derive(Default)]
struct WebRead {
    page_count: Option<u32>,
    explicit: bool,
    count: u32,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
pub(crate) enum WebActivity {
    #[serde(rename = "hisyocode.document")]
    Document,
    #[serde(rename = "hisyocode.metadata")]
    Metadata {
        title: String,
        initial: bool,
        title_changed: bool,
        icon_changed: bool,
    },
    #[serde(rename = "hisyocode.unread")]
    Count { count: u32 },
}

fn title_count(title: &str) -> Option<u32> {
    let (prefix, _) = title.trim_start().strip_prefix('(')?.split_once(')')?;
    if prefix.is_empty() || !prefix.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    Some(prefix.parse().unwrap_or(u32::MAX))
}

impl WebRead {
    fn update(&mut self, event: WebActivity, visible: bool) {
        let (current, changed) = match event {
            WebActivity::Document => {
                self.explicit = false;
                return;
            }
            WebActivity::Metadata { title, initial, title_changed, icon_changed } => {
                if self.explicit {
                    (self.page_count, false)
                } else {
                    (title_count(&title), !initial && (title_changed || icon_changed))
                }
            }
            WebActivity::Count { count } => {
                self.explicit = true;
                (Some(count), false)
            }
        };
        let previous = std::mem::replace(&mut self.page_count, current);
        if visible {
            self.count = 0;
        } else if previous != current {
            self.count = current.unwrap_or(0);
        } else if current.is_none() && changed {
            self.count = 1;
        }
    }
}

pub(in crate::root) struct Unread {
    threads: ThreadReads,
    saved_threads: ThreadReads,
    remote_activity: ThreadReads,
    phone_revision: u64,
    unread_threads: BTreeSet<ThreadKey>,
    web: BTreeMap<String, WebRead>,
    pub(in crate::root) web_total: u64,
    hermes_keys: BTreeSet<ThreadKey>,
    pub(in crate::root) hermes_total: u64,
    visible: Option<Visible>,
    pub(in crate::root) focused: bool,
    started_at: u64,
    pub(in crate::root) revision: u64,
    dirty_keys: BTreeSet<ThreadKey>,
    dock_count: Option<u64>,
    activations: (std::sync::mpsc::Sender<Visible>, std::sync::mpsc::Receiver<Visible>),
}

impl Default for Unread {
    fn default() -> Self {
        Self::new(ThreadReads::default(), now_ms())
    }
}

impl Unread {
    pub(in crate::root) fn new(threads: ThreadReads, started_at: u64) -> Self {
        let unread_threads = threads.0.iter().filter(|(_, read)| read.unread())
            .map(|(key, _)| key.clone()).collect();
        Self {
            saved_threads: threads.clone(),
            remote_activity: ThreadReads::default(),
            phone_revision: ThreadReads::phone_revision(),
            threads,
            unread_threads,
            web: BTreeMap::new(),
            web_total: 0,
            hermes_keys: BTreeSet::new(),
            hermes_total: 0,
            visible: None,
            focused: false,
            started_at,
            revision: 0,
            dirty_keys: BTreeSet::new(),
            dock_count: None,
            activations: std::sync::mpsc::channel(),
        }
    }

    pub(in crate::root) fn thread(&self, key: &ThreadKey) -> bool {
        self.unread_threads.contains(key)
    }

    pub(in crate::root) fn thread_observed(&self, key: &ThreadKey) -> Option<u64> {
        self.threads.0.get(key).and_then(|read| read.observed).map(|marker| marker.0)
    }

    pub(in crate::root) fn phone_changed(&self) -> bool {
        self.phone_revision != ThreadReads::phone_revision()
    }

    pub(in crate::root) fn threads(&self) -> &BTreeSet<ThreadKey> {
        &self.unread_threads
    }

    pub(in crate::root) fn apply_synced_read(&mut self, key: ThreadKey, saved: hisyocode_core::ui_prefs::ThreadRead) {
        let before = self.thread(&key);
        self.update_index(&key, before, saved.unread());
        self.saved_threads.0.insert(key.clone(), saved.clone());
        self.threads.0.insert(key, saved);
    }

    fn update_index(&mut self, key: &ThreadKey, before: bool, after: bool) {
        if before != after {
            if after {
                self.unread_threads.insert(key.clone());
                self.hermes_total += u64::from(self.hermes_keys.contains(key));
            } else {
                self.unread_threads.remove(key);
                self.hermes_total -= u64::from(self.hermes_keys.contains(key));
            }
            self.revision += 1;
        }
    }

    fn observe(
        &mut self, key: ThreadKey, activity: Option<Activity>, initial: bool, visible: bool,
    ) -> Option<Kind> {
        let is_new = !self.threads.0.contains_key(&key);
        let read = self.threads.0.entry(key.clone()).or_default();
        let before = read.unread();
        let became_unread = observe_read(read, activity, is_new, initial, visible, self.started_at)?;
        let after = read.unread();
        self.dirty_keys.insert(key.clone());
        self.update_index(&key, before, after);
        became_unread
    }

    fn observe_remote(
        &mut self, key: ThreadKey, activity: Option<Activity>, host_read: Option<&hisyocode_core::ui_prefs::ThreadRead>,
        initial: bool, visible: bool,
    ) -> (bool, Option<hisyocode_core::ui_prefs::Marker>, Option<Kind>) {
        let is_new = !self.remote_activity.0.contains_key(&key);
        let read = self.remote_activity.0.entry(key).or_default();
        if let Some(host) = host_read.filter(|host| !host.unread() || host.observed > read.observed) {
            if host.seen_marker() >= read.observed {
                read.mark(false);
            }
        }
        let previous = read.observed;
        let kind = observe_read(read, activity, is_new, initial, visible, self.started_at).flatten();
        (is_new, previous, kind)
    }

    fn mark(&mut self, key: &ThreadKey, unread: bool) {
        let before = self.thread(key);
        if before == unread {
            return;
        }
        self.threads.0.entry(key.clone()).or_default().mark(unread);
        self.update_index(key, before, unread);
        self.dirty_keys.insert(key.clone());
    }

    pub(in crate::root) fn web_count(&self, id: &str) -> u32 {
        self.web.get(id).map_or(0, |entry| entry.count)
    }

    pub(in crate::root) fn web_has_number(&self, id: &str) -> bool {
        self.web.get(id).is_some_and(|entry| entry.page_count.is_some())
    }

    pub(in crate::root) fn set_hermes_keys(&mut self, keys: BTreeSet<ThreadKey>) {
        self.hermes_total = self.unread_threads.intersection(&keys).count() as u64;
        self.hermes_keys = keys;
    }

    fn web_update(&mut self, id: &str, event: WebActivity, visible: bool) -> bool {
        let entry = self.web.entry(id.to_owned()).or_default();
        let before = entry.count;
        let numbered = entry.page_count.is_some();
        entry.update(event, visible);
        if before != entry.count || (entry.count > 0 && numbered != entry.page_count.is_some()) {
            self.web_total = self.web_total - u64::from(before) + u64::from(entry.count);
            self.revision += 1;
        }
        before == 0 && entry.count != 0
    }

    pub(in crate::root) fn clear_web(&mut self, id: &str) {
        if let Some(entry) = self.web.get_mut(id).filter(|entry| entry.count != 0) {
            self.web_total -= u64::from(entry.count);
            entry.count = 0;
            self.revision += 1;
        }
    }

    pub(in crate::root) fn forget_web(&mut self, id: &str) {
        if let Some(entry) = self.web.remove(id).filter(|entry| entry.count != 0) {
            self.web_total -= u64::from(entry.count);
            self.revision += 1;
        }
    }
}

// Outer None means no new activity. The inner value marks an unread transition.
fn observe_read(
    read: &mut hisyocode_core::ui_prefs::ThreadRead,
    activity: Option<Activity>,
    is_new: bool,
    initial: bool,
    visible: bool,
    started_at: u64,
) -> Option<Option<Kind>> {
    let marker = activity.map(Activity::marker);
    if !is_new && marker <= read.observed {
        return None;
    }
    let before = read.unread();
    read.observed = marker;
    if visible || (is_new && (initial || marker.is_none_or(|(at, _)| at <= started_at))) {
        read.mark(false);
    }
    Some(activity.filter(|_| !before && read.unread()).map(|activity| activity.kind))
}

#[cfg(test)]
fn post_notices(enabled: bool, sink: &mut dyn Sink, notices: impl IntoIterator<Item = (Kind, String)>) {
    for (kind, title) in notices {
        notify::post(enabled, sink, kind, &title);
    }
}

impl RootView {
    fn visible_unread_item(&self) -> Option<Visible> {
        if !self.unread.focused || self.settings.open || self.usage_page.open
            || self.file_preview_visible() || self.new_thread.open
        {
            return None;
        }
        if self.displaying_web_plugin() {
            return self.plugins.selected.as_ref().filter(|id| self.can_show_webview(id))
                .map(|id| Visible::Web(id.clone()));
        }
        if self.session_grid_shown() {
            return self
                .session_grid
                .active_key
                .as_ref()
                .map(|key| Visible::Thread(self.provider_switch.store.resolve_anchor(key)));
        }
        self.displayed_key().map(|key| Visible::Thread(self.provider_switch.store.resolve_anchor(&key)))
    }

    pub(in crate::root) fn sync_unread_visibility(&mut self, window: &Window) {
        if self.unread.phone_changed() {
            if let Some(home) = &self.term_base {
                let (revision, marks) = ThreadReads::phone_marks_since(home, self.unread.phone_revision);
                self.unread.phone_revision = revision;
                if !marks.is_empty() {
                    let mut reads = ThreadReads::load(home);
                    for key in marks {
                        let Some(saved) = reads.0.remove(&key) else { continue };
                        if self.unread.threads.0.get(&key) == self.unread.saved_threads.0.get(&key)
                            && self.unread.threads.0.get(&key).is_none_or(|local| local.observed <= saved.observed)
                        {
                            self.unread.apply_synced_read(key, saved);
                        }
                    }
                }
            }
        }
        self.unread.focused = window.is_window_active();
        let visible = self.visible_unread_item();
        if self.unread.visible == visible {
            return;
        }
        match &visible {
            Some(Visible::Thread(key)) => self.set_thread_read_state(key, false),
            Some(Visible::Web(id)) => self.unread.clear_web(id),
            None => {}
        }
        self.unread.visible = visible;
        self.save_unread();
    }

    pub(in crate::root) fn reopen_unread_item(&mut self) {
        // Explicitly reselecting the current row also acknowledges it.
        self.unread.visible = None;
    }

    pub(crate) fn thread_muted(&self, key: &ThreadKey) -> bool {
        self.workspaces.muted_threads.contains(key)
            || self.workspace_for_key(key).is_some_and(|workspace| self.workspaces.muted.contains(&workspace.id))
            || self.group_muted(key)
    }

    pub(crate) fn observe_thread_activity(
        &mut self,
        changes: impl IntoIterator<Item = (ThreadKey, Option<Activity>, String)>,
        initial: bool,
        cx: &App,
    ) {
        self.ensure_provider_switch_home();
        let visible = match self.visible_unread_item() {
            Some(Visible::Thread(key)) => Some(key),
            _ => None,
        };
        let mut notices = Vec::new();
        for (key, activity, title) in changes {
            let anchor = self.thread_anchor(&key);
            let title = if anchor != key {
                self.sidebar_session(&anchor).map_or(title, |session| self.presented_title(session).to_owned())
            } else {
                title
            };
            let source = key;
            let key = anchor;
            let seen = visible.as_ref() == Some(&key);
            let local = self.unread.threads.0.get(&key);
            let mut previous = local.and_then(|read| read.observed);
            let mut is_new = local.is_none();
            if let Some(activity) = activity.filter(|activity| Some(activity.marker()) > previous) {
                if !initial && activity.at > self.unread.started_at {
                    self.observe_finish_archive(&key, &source, activity);
                }
            }
            let mut kind = self.unread.observe(key.clone(), activity, initial, seen);
            if key.0.starts_with('@') {
                // Host sidebar snapshots can arrive before or after the client catches up to the events.
                let host_read = self.remote_sidebar_state(&key).map(|state| state.read.clone());
                (is_new, previous, kind) = self.unread.observe_remote(key.clone(), activity, host_read.as_ref(), initial, seen);
            }
            if let Some(kind) = notification_kind(&self.fill.prefs.notify, activity, previous, self.unread.started_at, is_new, initial, seen, kind) {
                if !self.thread_muted(&key) {
                    notices.push((kind, title, Visible::Thread(key)));
                }
            }
        }
        self.save_unread();
        self.post_unread(cx, notices);
    }

    pub(crate) fn sync_web_unread(&mut self, cx: &App) -> bool {
        let updates = self.plugins.webview.borrow().take_unread_updates();
        if updates.is_empty() {
            return false;
        }
        let before = self.unread.revision;
        let visible = self.visible_unread_item();
        let mut notices = Vec::new();
        for (id, event) in updates {
            if !self.is_plugin_enabled(&id) {
                continue;
            }
            let seen = matches!(visible.as_ref(), Some(Visible::Web(open)) if open == &id);
            if self.unread.web_update(&id, event, seen) {
                if let Some(plugin) = self.plugins.descriptor(&id) {
                    notices.push((Kind::Other, plugin.name.clone(), Visible::Web(id)));
                }
            }
        }
        self.post_unread(cx, notices);
        self.unread.revision != before
    }

    fn post_unread(&self, cx: &App, notices: Vec<(Kind, String, Visible)>) {
        if notices.is_empty() || !self.refresh.frame.features.notify || !notify::os_enabled() {
            return;
        }
        let activations = self.unread.activations.0.clone();
        cx.background_executor().spawn(async move {
            for (kind, title, item) in notices {
                let activations = activations.clone();
                OsSink.post_with_activation(kind, &title, move || {
                    let _ = activations.send(item);
                });
            }
        }).detach();
    }

    pub(in crate::root) fn open_unread_notification(&mut self, window: gpui::AnyWindowHandle, cx: &mut gpui::Context<Self>) {
        let Some(item) = self.unread.activations.1.try_iter().last() else { return };
        self.open_notified_item(item, window, cx);
    }

    pub(in crate::root) fn open_notified_thread(&mut self, key: ThreadKey, window: gpui::AnyWindowHandle, cx: &mut gpui::Context<Self>) {
        self.open_notified_item(Visible::Thread(key), window, cx);
    }

    fn open_notified_item(&mut self, item: Visible, window: gpui::AnyWindowHandle, cx: &mut gpui::Context<Self>) {
        if self.settings.open {
            let _ = self.dispatch("settings.close");
        }
        self.usage_page.open = false;
        self.palette.close();
        self.sidebar_context = None;
        self.last_error = match item {
            Visible::Thread(key) => {
                if let Some(id) = key.0.strip_prefix("hermes:") {
                    self.select_hermes(id.to_owned(), None).err()
                } else {
                    self.select_key(&key);
                    None
                }
            }
            Visible::Web(id) => self.select_plugin(&id).err(),
        };
        self.show_conversation();
        cx.defer(move |cx| {
            let _ = window.update(cx, |_, window, _| window.activate_window());
        });
        cx.notify();
    }

    pub(crate) fn thread_unread(&self, key: &ThreadKey) -> bool {
        self.unread.thread(key)
    }

    pub(crate) fn sync_remote_sidebar_reads(&mut self, id: &str) {
        let visible = self.visible_unread_item();
        let Some(panel) = self.remotes.iter_mut().find(|panel| panel.remote.id == id) else { return };
        let mut acknowledge = None;
        for info in crate::remote::sidebar_threads(&panel.panel.threads) {
            let Some(state) = &info.sidebar else { continue };
            if panel.has_pending_sidebar_read(state) {
                continue;
            }
            let key = panel.key(&info.thread_id);
            let observed = state.read.observed;
            if self.unread.threads.0.get(&key).is_some_and(|local| local.observed > observed) {
                continue;
            }
            if let Some(read) = self.unread.remote_activity.0.get_mut(&key) {
                if !state.unread && state.read.seen_marker() >= read.observed {
                    read.mark(false);
                }
            }
            if visible.as_ref() == Some(&Visible::Thread(key.clone()))
                && state.unread && state.read.seen_marker() < observed
            {
                acknowledge = Some((info.thread_id.clone(), observed));
                let mut read = state.read.clone();
                read.mark(false);
                self.unread.apply_synced_read(key, read);
                continue;
            }
            self.unread.apply_synced_read(key, state.read.clone());
        }
        if let Some((thread, observed)) = acknowledge {
            panel.queue_sidebar_change(thread, crate::remote::SidebarChange::Read { unread: false, observed });
        }
    }

    pub(crate) fn mark_thread_unread(&mut self, key: &ThreadKey, unread: bool) {
        let anchor = self.provider_switch.store.resolve_anchor(key);
        self.set_thread_read_state(&anchor, unread);
        self.save_unread();
    }

    pub(in crate::root) fn mark_all_read(&mut self, keys: &[ThreadKey]) {
        for key in keys {
            let anchor = self.provider_switch.store.resolve_anchor(key);
            self.set_thread_read_state(&anchor, false);
        }
        self.save_unread();
    }

    fn set_thread_read_state(&mut self, key: &ThreadKey, unread: bool) {
        self.unread.mark(key, unread);
        if let Some(read) = self.unread.remote_activity.0.get_mut(key) {
            read.mark(unread);
        }
        let Some((peer, thread)) = key.0.strip_prefix('@').and_then(|key| key.rsplit_once(':')) else { return };
        let thread = hisyocode_core::agent::ThreadId(thread.to_owned());
        let Some(panel) = self.remotes.iter_mut().find(|panel| panel.remote.id == peer) else { return };
        let Some(state) = panel.sidebar_state(&thread) else { return };
        let observed = state.read.observed;
        let reverses_last = panel.last_sidebar_read(&thread).is_some_and(|(value, previous)| {
            previous == observed && value != unread
        });
        if state.unread != unread || reverses_last {
            panel.queue_sidebar_change(thread, crate::remote::SidebarChange::Read { unread, observed });
        }
    }

    fn save_unread(&mut self) {
        if self.unread.dirty_keys.is_empty() {
            return;
        }
        let Some(home) = self.term_base.clone() else {
            self.unread.dirty_keys.clear();
            return;
        };
        let keys = std::mem::take(&mut self.unread.dirty_keys);
        let mut deltas = Vec::with_capacity(keys.len());
        for key in &keys {
            let Some(local) = self.unread.threads.0.get(key) else { continue };
            let previous = self.unread.saved_threads.0.get(key);
            if previous == Some(local) {
                continue;
            }
            deltas.push((key.clone(), previous.cloned(), local.clone()));
        }
        if deltas.is_empty() {
            return;
        }
        if let Err(error) = self.save_unread_preferences(&home, deltas) {
            hisyocode_core::dlog::err("unread.save", &error);
            self.unread.dirty_keys.extend(keys);
        } else {
            for key in keys {
                if let Some(local) = self.unread.threads.0.get(&key) {
                    self.unread.saved_threads.0.insert(key, local.clone());
                }
            }
        }
    }

    fn group_muted(&self, key: &ThreadKey) -> bool {
        if self.session_group_muted(key) {
            return true;
        }
        if self.workspaces.muted_groups.is_empty() {
            return false;
        }
        if self.workspaces.muted_groups.iter().any(|group| super::projects::is_group(group)) {
            let project_group = |index: &super::sidebar_index::SidebarIndex| {
                index.agent_project_group(key).map(|group| self.workspaces.muted_groups.contains(group))
            };
            if let Some(muted) = self.sidebar_layout_cache.as_deref().map_or_else(
                || project_group(&self.compute_sidebar_index()), project_group,
            ) {
                return muted;
            }
        }
        let project = self.sidebar_session(key)
            .map(|session| format!("project-{}", hisyocode_core::threads::project_label(session)));
        let folder = match self.sidebar_session(key).filter(|_| !key.0.starts_with('@')) {
            Some(session) => {
                let location = session.location.clone().unwrap_or_default();
                let (group, _) = super::sidebar_index::SidebarRequest::capture(self)
                    .group(key, Some(session), &location, None);
                super::workspaces::sidebar_group(&group).map(str::to_owned)
            }
            None => self.sidebar_sections().into_iter()
                .find(|(_, _, keys)| keys.contains(key))
                .and_then(|(section, _, _)| super::workspaces::sidebar_group(&section).map(str::to_owned)),
        };
        project.into_iter().chain(folder).any(|group| self.workspaces.muted_groups.contains(&group))
    }

    pub(in crate::root) fn open_mark_all_menu(
        &mut self, keys: Vec<ThreadKey>, web: Vec<String>, position: gpui::Point<gpui::Pixels>,
    ) {
        self.show_sidebar_context(SidebarContext::Unread { keys, web, workspace: None, group: None }, position);
    }

    pub(in crate::root) fn section_read_keys(&self, section: Option<&str>) -> Vec<ThreadKey> {
        let (sections, parents, children) = self.sidebar_layout();
        let mut keys: Vec<_> = sections.into_iter()
            .filter(|(name, _, _)| section.is_none_or(|id| {
                id == name || super::workspaces::sidebar_group(name) == Some(id)
                    || (id == super::projects::PROJECTS_SECTION && super::projects::is_group(name))
                    || (id == super::session_groups_ui::SESSION_GROUPS_SECTION && super::session_groups_ui::is_group(name))
            }))
            .flat_map(|(_, _, keys)| keys)
            .filter(|key| !parents.contains_key(key))
            .collect();
        let mut index = 0;
        while let Some(key) = keys.get(index) {
            if let Some(descendants) = children.get(key) {
                keys.extend(descendants.iter().cloned());
            }
            index += 1;
        }
        keys
    }

    pub(in crate::root) fn open_section_read_menu(&mut self, section: Option<&str>, position: gpui::Point<gpui::Pixels>) {
        let workspace = section.and_then(super::workspaces::workspace_section_id);
        let group = section.filter(|id| id.starts_with("project-") || super::projects::is_group(id)).map(str::to_owned);
        self.show_sidebar_context(
            SidebarContext::Unread { keys: self.section_read_keys(section), web: Vec::new(), workspace, group },
            position,
        );
    }

    pub(in crate::root) fn apply_unread_app_badge(&mut self, title: String, count: u64) -> String {
        if cfg!(target_os = "macos") {
            if self.unread.dock_count != Some(count) {
                self.unread.dock_count = Some(count);
                #[cfg(target_os = "macos")]
                set_dock_badge(count);
            }
            title
        } else if count > 0 {
            format!("({count}) {title}")
        } else {
            title
        }
    }
}

#[cfg(target_os = "macos")]
fn set_dock_badge(count: u64) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSDockTile};
    use objc2_foundation::NSString;

    let Some(main) = MainThreadMarker::new() else { return };
    let tile: objc2::rc::Retained<NSDockTile> = NSApplication::sharedApplication(main).dockTile();
    let label = (count != 0).then(|| NSString::from_str(&count.to_string()));
    tile.setBadgeLabel(label.as_deref());
}

#[cfg(test)]
mod tests {
    #[test]
    fn unread_remote_host_acknowledgement_rearms_notification_for_next_activity() {
        let key = ThreadKey("@pc:thread".into());
        let mut unread = Unread::new(ThreadReads::default(), 0);
        let a = Activity { at: 10, seq: 1, kind: Kind::Completed };
        let b = Activity { at: 11, seq: 2, kind: Kind::Approval };
        assert_eq!(unread.observe_remote(key.clone(), Some(a), None, false, false).2, Some(Kind::Completed));
        let mut host = hisyocode_core::ui_prefs::ThreadRead::default();
        host.observed = Some(a.marker());
        host.mark(false);
        host.observed = Some(b.marker());
        assert!(host.unread());
        assert_eq!(unread.observe_remote(key, Some(b), Some(&host), false, false).2, Some(Kind::Approval));
    }

    use super::*;
    use hisyocode_core::agent::{AgentEvent, ThreadEvent, ThreadId, TurnOutcome};
    use hisyocode_core::session::TurnStatus;

    fn completed(at: u64, seq: u64) -> Option<Activity> {
        Activity::from_event(&ThreadEvent {
            thread_id: ThreadId("thread".into()),
            seq,
            at_ms: at,
            event: AgentEvent::TurnCompleted {
                turn_id: seq.to_string(),
                outcome: TurnOutcome::Completed,
            },
        })
    }

    #[test]
    fn completed_and_attention_notifications_follow_preferences_and_seen_state() {
        let activity = completed(20, 3);
        let mut prefs = hisyocode_core::ui_prefs::NotifyPrefs::default();
        assert_eq!(notification_kind(&prefs, activity, Some((10, 2)), 0, false, false, true, None), None);
        assert_eq!(notification_kind(&prefs, activity, Some((10, 2)), 0, false, false, false, Some(Kind::Completed)), Some(Kind::Completed));
        prefs.completed = hisyocode_core::ui_prefs::CompletedNotify::Always;
        assert_eq!(notification_kind(&prefs, activity, Some((10, 2)), 0, false, false, true, None), Some(Kind::Completed));
        let second_turn = completed(30, 5);
        assert_eq!(notification_kind(&prefs, second_turn, Some((20, 3)), 0, false, false, true, None), Some(Kind::Completed));
        assert_eq!(notification_kind(&prefs, completed(9, 1), None, 10, true, false, false, None), None);
        assert_eq!(notification_kind(&prefs, completed(21, 5), Some((20, 3)), 0, false, false, true, None), Some(Kind::Completed));
        prefs.completed = hisyocode_core::ui_prefs::CompletedNotify::Off;
        assert_eq!(notification_kind(&prefs, activity, Some((10, 2)), 0, false, false, false, Some(Kind::Completed)), None);
        let mut prefs = hisyocode_core::ui_prefs::NotifyPrefs { approval: false, question: false, failed: false, ..Default::default() };
        for kind in [Kind::Approval, Kind::Question, Kind::Failed] {
            assert_eq!(notification_kind(&prefs, None, None, 0, false, false, false, Some(kind)), None);
        }
        prefs.approval = true;
        assert_eq!(notification_kind(&prefs, None, None, 0, false, false, true, Some(Kind::Approval)), None);
    }

    #[test]
    fn background_completion_notifies_once_per_transition() {
        let key = ThreadKey("codex/thread".into());
        let mut reads = Unread::new(ThreadReads::default(), 10);
        let mut sink = notify::MemSink::default();
        for (activity, selected_and_focused) in [
            (completed(9, 1), false),
            (completed(11, 2), false),
            (completed(11, 2), false),
            (completed(12, 3), false),
        ] {
            let notices = reads.observe(key.clone(), activity, false, selected_and_focused)
                .map(|kind| (kind, "会話".into()));
            post_notices(true, &mut sink, notices);
        }
        assert!(reads.thread(&key));
        assert_eq!(sink.posts, [(Kind::Completed, "会話".into())]);

        reads.mark(&key, false);
        assert_eq!(reads.observe(key.clone(), completed(13, 4), false, true), None);
        assert!(!reads.thread(&key));
        let next = reads.observe(key.clone(), completed(14, 5), false, false);
        post_notices(false, &mut sink, next.map(|kind| (kind, "会話".into())));
        assert!(reads.thread(&key));
        assert_eq!(sink.posts.len(), 1);
    }

    #[test]
    fn hermes_push_and_listing_completion_notify_once_and_old_completion_is_silent() {
        let key = ThreadKey("hermes/session".into());
        let mut reads = Unread::new(ThreadReads::default(), 10);
        let prefs = hisyocode_core::ui_prefs::NotifyPrefs {
            completed: hisyocode_core::ui_prefs::CompletedNotify::Always,
            ..Default::default()
        };
        let mut sink = notify::MemSink::default();
        for activity in [completed(20, 4), completed(21, 0)] {
            let previous = reads.threads.0.get(&key).and_then(|read| read.observed);
            let is_new = !reads.threads.0.contains_key(&key);
            let became_unread = reads.observe(key.clone(), activity, false, false);
            let notice = notification_kind(
                &prefs, activity, previous, reads.started_at, is_new,
                false, false, became_unread,
            ).map(|kind| (kind, "Hermes".into()));
            post_notices(true, &mut sink, notice);
        }
        assert_eq!(sink.posts, [(Kind::Completed, "Hermes".into()), (Kind::Completed, "Hermes".into())]);

        let old = completed(9, 3);
        let key = ThreadKey("hermes/old".into());
        let mut reads = Unread::new(ThreadReads::default(), 10);
        let is_new = !reads.threads.0.contains_key(&key);
        let previous = reads.threads.0.get(&key).and_then(|read| read.observed);
        let became_unread = reads.observe(key, old, false, false);
        assert_eq!(became_unread, None);
        assert_eq!(notification_kind(&prefs, old, previous, reads.started_at, is_new, false, false, became_unread), None);
    }

    #[test]
    fn first_scan_and_disk_reload_preserve_seen_and_unseen_markers() {
        let home = tempfile::tempdir().unwrap();
        let local = ThreadKey("claude/thread".into());
        let remote = ThreadKey("@laptop:thread".into());
        let mut reads = Unread::new(ThreadReads::load(home.path()), 10);
        for key in [&local, &remote] {
            assert_eq!(reads.observe(key.clone(), completed(11, 2), true, false), None);
            assert!(!reads.thread(key));
        }
        assert_eq!(reads.observe(local.clone(), completed(12, 3), false, false), Some(Kind::Completed));
        reads.threads.save(home.path()).unwrap();

        let mut reads = Unread::new(ThreadReads::load(home.path()), 20);
        assert!(reads.thread(&local));
        assert!(!reads.thread(&remote));
        assert_eq!(reads.observe(local.clone(), completed(11, 2), true, false), None);
        assert!(reads.thread(&local));
        reads.mark(&local, false);
        reads.mark(&remote, true);
        reads.threads.save(home.path()).unwrap();

        let mut reads = Unread::new(ThreadReads::load(home.path()), 30);
        assert_eq!(reads.observe(local.clone(), completed(12, 3), true, false), None);
        assert!(!reads.thread(&local));
        assert!(reads.thread(&remote));
        assert_eq!(reads.observe(local.clone(), completed(21, 4), true, false), Some(Kind::Completed));
        assert!(reads.thread(&local));
    }

    #[gpui::test]
    fn selected_thread_reads_only_while_focused(cx: &mut gpui::TestAppContext) {
        let row = super::super::tests::session("focus", "Focus", TurnStatus::Completed);
        let key = ThreadKey::of(&row);
        let (view, cx) = cx.add_window_view(|window, cx| {
            cx.observe_window_activation(window, |root: &mut RootView, window, cx| {
                root.sync_unread_visibility(window);
                cx.notify();
            }).detach();
            let mut root = RootView::with_sessions(vec![row]);
            root.refresh.frame.features.notify = false;
            root.select_key(&key);
            root
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        view.update(cx, |root, cx| {
            root.observe_thread_activity([(key.clone(), completed(10, 1), "Focus".into())], true, cx);
            root.observe_thread_activity([(key.clone(), completed(11, 2), "Focus".into())], false, cx);
            assert!(!root.unread.thread(&key));
        });
        cx.deactivate_window();
        view.update(cx, |root, cx| {
            root.observe_thread_activity([(key.clone(), completed(12, 3), "Focus".into())], false, cx);
            assert!(root.unread.thread(&key));
        });
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        view.read_with(cx, |root, _| assert!(!root.unread.thread(&key)));
    }

    #[gpui::test]
    fn collapsed_workspace_section_badges_and_mark_all_read(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let mut first = super::super::tests::session("a", "First", TurnStatus::Completed);
        first.cwd = Some("/projects/main".into());
        let mut second = super::super::tests::session("b", "Second", TurnStatus::Completed);
        second.cwd = first.cwd.clone();
        let one = ThreadKey::of(&first);
        let two = ThreadKey::of(&second);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![first, second]);
            root.term_base = Some(home.path().to_owned());
            root.workspaces.put(hisyocode_core::project::workspaces::Workspace {
                name: "Main".into(), folder: "/projects/main".into(), ..Default::default()
            });
            root
        });
        let draw = |cx: &mut gpui::VisualTestContext| cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.simulate_resize(gpui::size(gpui::px(960.), gpui::px(720.)));
        view.update(cx, |root, cx| {
            root.mark_thread_unread(&one, true);
            root.mark_thread_unread(&two, true);
            cx.notify();
        });
        draw(cx);
        assert!(cx.debug_bounds("thread-unread-codex/a").is_some());

        let section = cx.debug_bounds("section-workspace:1/settled").unwrap().center();
        cx.simulate_click(section, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("unread-count-2").is_some());

        let group = cx.debug_bounds("section-workspace:1").unwrap().center();
        cx.simulate_click(group, gpui::Modifiers::default());
        draw(cx);
        assert!(cx.debug_bounds("unread-count-2").is_some());
        cx.simulate_mouse_down(group, gpui::MouseButton::Right, gpui::Modifiers::default());
        draw(cx);
        let mark_all = cx.debug_bounds("sidebar-mark-all-read").unwrap().center();
        cx.simulate_click(mark_all, gpui::Modifiers::default());
        draw(cx);
        view.read_with(cx, |root, _| {
            assert!(root.unread.threads().is_empty());
            assert_eq!(root.compute_sidebar_index().unread(&root.unread).total, 0);
        });
    }

    #[test]
    fn favicon_and_explicit_page_counts_update_without_repeating_notifications() {
        let mut reads = Unread::default();
        let plugin = "muse";
        let metadata = |title: &str, initial, title_changed, icon_changed| WebActivity::Metadata {
            title: title.into(), initial, title_changed, icon_changed,
        };
        assert!(!reads.web_update(plugin, metadata("Muse", true, false, false), false));
        assert!(reads.web_update(plugin, metadata("Muse", false, false, true), false));
        assert_eq!(reads.web_count(plugin), 1);
        assert!(!reads.web_has_number(plugin));
        assert!(!reads.web_update(plugin, WebActivity::Count { count: 3 }, false));
        assert!(reads.web_has_number(plugin));
        assert_eq!(reads.web_count(plugin), 3);
        reads.clear_web(plugin);
        assert!(!reads.web_update(plugin, WebActivity::Count { count: 3 }, false));
        assert_eq!(reads.web_count(plugin), 0);
        reads.web_update(plugin, WebActivity::Document, false);
        assert!(reads.web_update(plugin, WebActivity::Count { count: 4 }, false));
        assert!(!reads.web_update(plugin, metadata("Muse", true, false, false), false));
        assert_eq!(reads.web_total, 4);
        assert!(!reads.web_update(plugin, WebActivity::Count { count: 0 }, false));
        assert_eq!(reads.web_total, 0);
    }
}
