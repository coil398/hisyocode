use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use hisyocode_core::subagents::external::{Call, Child, Index, Reader};

use super::*;

pub(super) struct ShellSubagents {
    watcher: Option<hisyocode_core::watch::ScanWatcher>,
    index: Arc<Mutex<Arc<Index>>>,
    reader: Arc<Mutex<Reader>>,
    parents: BTreeMap<ThreadKey, Cached>,
    reading: bool,
}

impl Default for ShellSubagents {
    fn default() -> Self {
        Self {
            watcher: None,
            index: Default::default(),
            reader: Arc::new(Mutex::new(Reader::with_item_text(session_list::item_text))),
            parents: BTreeMap::new(),
            reading: false,
        }
    }
}

struct Cached {
    checked_at: Instant,
    revision: (u64, u64),
    children: Vec<Child>,
}

impl RootView {
    pub(in crate::root) fn showing_external_thread(&self) -> bool {
        self.remote_selected.is_none()
            && !self.displaying_web_plugin()
            && !self.displaying_hermes()
            && self
                .selected_key()
                .is_some_and(|key| !self.local_thread_accepts_send(&key))
    }

    pub(in crate::root) fn local_thread_accepts_send(&self, key: &ThreadKey) -> bool {
        !self.list.is_opened_external(key)
    }

    pub(in crate::root) fn sync_shell_subagents(&mut self, cx: &mut Context<Self>) {
        if self.panel_tab() != Some(PanelTab::Subagents) || self.panel_remote().is_some() {
            return;
        }
        let (Some(key), Some(home)) = (self.panel_key(), self.term_base.clone()) else {
            return;
        };
        let revision = (self.refresh.revision, self.list.detail_revision);
        let state = &self.right_panel.shell;
        if state.reading
            || state.parents.get(&key).is_some_and(|entry| {
                entry.revision == revision && entry.checked_at.elapsed() < Duration::from_secs(2)
            })
        {
            return;
        }
        let Some(parent) = self.panel_session() else {
            return;
        };
        let calls = self.history_shell_calls(&key);
        let transcript = if calls.is_some() {
            None
        } else if self.displaying_web_plugin() {
            self.plugins.context_session.clone()
        } else {
            self.list.selected_snapshot()
        };
        let mut parent = session_list::session_metadata(parent);
        parent.location = Some(self.live.session_location(&parent));
        let native_id = self
            .live
            .thread_info(&parent.id.0)
            .and_then(|info| info.native_session_id.clone());

        let state = &mut self.right_panel.shell;
        state.reading = true;
        let reader = state.reader.clone();
        let index = state.index.clone();
        cx.spawn(async move |view, cx| {
            let watch_home = home.clone();
            let (has_calls, children) = cx
                .background_executor()
                .spawn(async move {
                    let calls = calls.map(|load| load()).unwrap_or_else(|| {
                        transcript
                            .iter()
                            .flat_map(|session| &session.turns)
                            .flat_map(Call::in_turn)
                            .collect::<Vec<_>>()
                            .into()
                    });
                    if calls.is_empty() {
                        return (false, Vec::new());
                    }
                    let id = native_id.or_else(|| {
                        hisyocode_core::event_replay::native_session_id(&home, &parent.id.0)
                    });
                    let index = index.lock().unwrap().clone();
                    let rates = crate::usage_pricing::rates();
                    let children = reader.lock().unwrap().read(
                        &home,
                        &parent,
                        id.as_deref().unwrap_or(&parent.id.0),
                        &calls,
                        &index,
                        rates.as_deref(),
                    );
                    (true, children)
                })
                .await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.right_panel.shell;
                state.reading = false;
                if has_calls && state.watcher.is_none() {
                    let index = state.index.clone();
                    state.watcher = Some(hisyocode_core::watch::start_external(
                        watch_home,
                        move |next| {
                            *index.lock().unwrap() = Arc::new(next);
                        },
                    ));
                }
                let visible = root.panel_key();
                let state = &mut root.right_panel.shell;
                let mut changed = visible.as_ref() == Some(&key)
                    && state
                        .parents
                        .get(&key)
                        .is_none_or(|entry| entry.children != children);
                for (other, entry) in &mut state.parents {
                    if other != &key {
                        let before = entry.children.len();
                        entry
                            .children
                            .retain(|row| !children.iter().any(|child| child.same_session(row)));
                        changed |=
                            visible.as_ref() == Some(other) && entry.children.len() != before;
                    }
                }
                state.parents.insert(
                    key,
                    Cached {
                        checked_at: Instant::now(),
                        revision,
                        children,
                    },
                );
                if changed {
                    root.notify_right_panel(cx);
                }
            });
        })
        .detach();
    }

    pub(in crate::root) fn shell_children(&self, key: &ThreadKey) -> &[Child] {
        self.right_panel
            .shell
            .parents
            .get(key)
            .map_or(&[], |entry| &entry.children)
    }

    pub(in crate::root) fn open_shell_child(&mut self, child: Child, cx: &mut Context<Self>) {
        let (Some(parent), Some(home)) = (self.panel_key(), self.term_base.clone()) else {
            return;
        };
        let selection_revision = self.selection_revision;
        let provider = child.source.provider().to_owned();
        cx.spawn(async move |view, cx| {
            let (owned, session) = cx
                .background_executor()
                .spawn(async move {
                    let owned = hisyocode_core::event_replay::thread_id_for(&home, &child.id);
                    let session = child.source.read();
                    (owned, session)
                })
                .await;
            let _ = view.update(cx, |root, cx| {
                if root.selection_revision != selection_revision
                    || root.panel_key().as_ref() != Some(&parent)
                {
                    return;
                }
                let key = owned
                    .and_then(|id| {
                        root.list
                            .sessions
                            .iter()
                            .find(|session| {
                                session.id.0 == id
                                    && session_list::runtime_name(&session.agent) == provider
                            })
                            .map(ThreadKey::of)
                    })
                    .or_else(|| session.map(|session| root.list.open_external(session)));
                if let Some(key) = key {
                    root.select_key(&key);
                } else {
                    root.last_error = Some("会話を読めません".into());
                }
                cx.notify();
            });
        })
        .detach();
    }
}
