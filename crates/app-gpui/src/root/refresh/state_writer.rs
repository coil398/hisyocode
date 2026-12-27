use super::*;

#[derive(Default)]
pub(super) struct QueueWrites {
    pub(super) startup_holds: Vec<ThreadKey>,
    pub(super) deliveries: Vec<(QueueItem, bool)>,
}

impl QueueWrites {
    pub(super) fn update<T>(
        &mut self, home: &Path, apply: impl FnOnce(&mut QueueStore) -> Result<T, &'static str>,
    ) -> Result<(QueueStore, T), &'static str> {
        let result = QueueStore::update(home, |queue| {
            for key in &self.startup_holds {
                queue.hold(key);
            }
            for (item, sent) in &self.deliveries {
                queue.finish_delivery(item.clone(), *sent);
            }
            apply(queue)
        })?;
        self.startup_holds.clear();
        self.deliveries.clear();
        Ok(result)
    }
}

pub(super) enum QueueSave {
    Sync(Box<dyn FnOnce(&Path, &mut QueueWrites) + Send>),
    Async {
        generation: u64,
        apply: Box<dyn FnOnce(&mut QueueStore) -> Result<(), &'static str> + Send>,
        wakeup: Option<Arc<super::super::terminal_worker::Wakeup>>,
    },
    FinishDelivery {
        generation: u64,
        item: QueueItem,
        sent: bool,
        wakeup: Option<Arc<super::super::terminal_worker::Wakeup>>,
    },
}

#[derive(Default)]
struct PendingUnread {
    by_home: BTreeMap<
        PathBuf,
        BTreeMap<
            ThreadKey,
            (
                Option<hisyocode_core::ui_prefs::ThreadRead>,
                hisyocode_core::ui_prefs::ThreadRead,
            ),
        >,
    >,
    scheduled: bool,
}

fn flush_pending_unread(pending: &Mutex<PendingUnread>, errors: Option<&mpsc::Sender<String>>) {
    let batch = {
        let mut state = pending.lock().unwrap_or_else(|error| error.into_inner());
        state.scheduled = false;
        std::mem::take(&mut state.by_home)
    };
    for (home, entries) in batch {
        if entries.is_empty() {
            continue;
        }
        let deltas: Vec<_> = entries
            .into_iter()
            .map(|(key, (before, local))| (key, before, local))
            .collect();
        let _span = hisyocode_core::dlog::slow("unread.save");
        if let Err(error) = hisyocode_core::ui_prefs::ThreadReads::save_deltas(&home, &deltas) {
            hisyocode_core::dlog::err("unread.save", &error);
            if let Some(errors) = errors {
                let _ = errors.send(error);
            }
        }
    }
}

pub(super) enum StateSave {
    Preferences {
        prefs: Box<hisyocode_core::ui_prefs::UiPrefs>,
        settings_revision: u64,
        saved: Option<mpsc::Sender<Result<(), String>>>,
    },
    SidebarDimensions(u32, bool),
    Unread,
    File(&'static str, Box<dyn FnOnce() -> Result<(), String> + Send>),
    Barrier(mpsc::Sender<()>),
}

pub(in crate::root) struct StateWriter {
    pub(super) sender: Option<mpsc::Sender<StateSave>>,
    pub(super) queue_sender: Option<mpsc::Sender<QueueSave>>,
    pub(super) queue_updates: mpsc::Receiver<(u64, QueueStore)>,
    pub(super) queue_generation: std::cell::Cell<u64>,
    unread_pending: Arc<Mutex<PendingUnread>>,
    pub(super) errors: mpsc::Receiver<String>,
    pub(super) worker: Option<std::thread::JoinHandle<()>>,
    pub(super) queue_worker: Option<std::thread::JoinHandle<()>>,
    pub(super) queue_loaded: bool,
    pub(super) file_revision: std::cell::Cell<u64>,
}

impl StateWriter {
    pub(super) fn file_revision(&self) -> u64 {
        self.file_revision.get()
    }

    pub(super) fn after_pending_files(&self) -> Option<mpsc::Receiver<()>> {
        let (finished, ready) = mpsc::channel();
        self.sender.as_ref()?.send(StateSave::Barrier(finished)).ok()?;
        Some(ready)
    }

    pub(in crate::root) fn can_write_queue(&self) -> bool {
        self.queue_loaded && self.queue_sender.is_some()
    }

    fn next_queue_generation(&self) -> u64 {
        let next = self.queue_generation.get().wrapping_add(1);
        self.queue_generation.set(next);
        next
    }

    pub(in crate::root) fn update_queue<T: Send + 'static>(
        &self,
        apply: impl FnOnce(&mut QueueStore) -> Result<T, &'static str> + Send + 'static,
    ) -> Result<(QueueStore, T), &'static str> {
        let sender = self.queue_sender.as_ref().filter(|_| self.queue_loaded).ok_or("キューを保存できません")?;
        let _ = self.next_queue_generation();
        let (saved, result) = mpsc::channel();
        sender.send(QueueSave::Sync(Box::new(move |home, writes| {
            let _ = saved.send(writes.update(home, apply));
        }))).map_err(|_| "キューを保存できません")?;
        result.recv().map_err(|_| "キューを保存できません")?
    }

    pub(in crate::root) fn persist_queue_async(
        &self,
        apply: impl FnOnce(&mut QueueStore) -> Result<(), &'static str> + Send + 'static,
        wakeup: Option<Arc<super::super::terminal_worker::Wakeup>>,
    ) -> Result<(), &'static str> {
        let sender = self.queue_sender.as_ref().filter(|_| self.queue_loaded).ok_or("キューを保存できません")?;
        let generation = self.next_queue_generation();
        sender.send(QueueSave::Async { generation, apply: Box::new(apply), wakeup })
            .map_err(|_| "キューを保存できません")
    }

    pub(in crate::root) fn finish_queue_delivery_async(
        &self,
        item: QueueItem,
        sent: bool,
        wakeup: Option<Arc<super::super::terminal_worker::Wakeup>>,
    ) -> Result<(), &'static str> {
        let sender = self.queue_sender.as_ref().filter(|_| self.queue_loaded).ok_or("キューを保存できません")?;
        let generation = self.next_queue_generation();
        sender.send(QueueSave::FinishDelivery { generation, item, sent, wakeup })
            .map_err(|_| "キューを保存できません")
    }

    pub(in crate::root) fn finish_queue_delivery(&self, item: QueueItem, sent: bool) -> Result<QueueStore, &'static str> {
        let sender = self.queue_sender.as_ref().filter(|_| self.queue_loaded).ok_or("キューを保存できません")?;
        let _ = self.next_queue_generation();
        let (saved, result) = mpsc::channel();
        sender.send(QueueSave::Sync(Box::new(move |home, writes| {
            writes.deliveries.push((item, sent));
            let _ = saved.send(writes.update(home, |_| Ok(())).map(|(queue, ())| queue));
        }))).map_err(|_| "キューを保存できません")?;
        result.recv().map_err(|_| "キューを保存できません")?
    }
}

impl Drop for StateWriter {
    fn drop(&mut self) {
        self.queue_sender.take();
        self.sender.take();
        if let Some(worker) = self.queue_worker.take() {
            let _ = worker.join();
        }
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
        flush_pending_unread(&self.unread_pending, None);
    }
}

impl RootView {
    #[cfg(test)]
    pub(crate) fn start_state_writer(&mut self, home: PathBuf) {
        let queue = QueueStore::load(&home);
        self.start_loaded_state_writer(home, queue);
    }

    pub(in crate::root) fn start_loaded_state_writer(&mut self, home: PathBuf, queue: Result<QueueStore, &'static str>) {
        let mut queue_writes = QueueWrites::default();
        let queue_loaded = match queue {
            Ok(mut queue) => {
                queue_writes.startup_holds.extend(queue.threads.iter()
                    .filter(|(_, thread)| !thread.held && !thread.items.is_empty())
                    .map(|(key, _)| key.clone()));
                queue.hold_all();
                self.queue = queue;
                true
            }
            Err(error) => {
                hisyocode_core::dlog::err("queue.load", error);
                self.last_error = Some("キューを読めません".into());
                false
            }
        };
        let (sender, snapshots) = mpsc::channel();
        let (queue_sender, queue_snapshots) = mpsc::channel();
        let (queue_updates_tx, queue_updates) = mpsc::channel();
        let (errors, received_errors) = mpsc::channel();
        let queue_home = home.clone();
        let queue_errors = errors.clone();
        let queue_worker = std::thread::spawn(move || {
            while let Ok(save) = queue_snapshots.recv() {
                match save {
                    QueueSave::Sync(apply) => {
                        let _timer = hisyocode_core::dlog::slow("queue.update");
                        apply(&queue_home, &mut queue_writes);
                    }
                    QueueSave::Async { generation, apply, wakeup } => {
                        let _timer = hisyocode_core::dlog::slow("queue.update");
                        match queue_writes.update(&queue_home, apply) {
                            Ok((queue, ())) => { let _ = queue_updates_tx.send((generation, queue)); }
                            Err(error) => {
                                hisyocode_core::dlog::err("queue.update", error);
                                if error == "queue file" {
                                    let _ = queue_errors.send("キューを保存できません".into());
                                }
                            }
                        }
                        if let Some(wakeup) = wakeup { wakeup.signal(false); }
                    }
                    QueueSave::FinishDelivery { generation, item, sent, wakeup } => {
                        let _timer = hisyocode_core::dlog::slow("queue.delivery.save");
                        // Retain the delivery if saving fails so the next write still applies it.
                        queue_writes.deliveries.push((item, sent));
                        match queue_writes.update(&queue_home, |_| Ok(())) {
                            Ok((queue, ())) => { let _ = queue_updates_tx.send((generation, queue)); }
                            Err(error) => hisyocode_core::dlog::err("queue.delivery.save", error),
                        }
                        if let Some(wakeup) = wakeup { wakeup.signal(false); }
                    }
                }
            }
        });
        let unread_pending = Arc::new(Mutex::new(PendingUnread::default()));
        let worker_unread = unread_pending.clone();
        let worker = std::thread::spawn(move || {
            while let Ok(save) = snapshots.recv() {
                match save {
                    StateSave::Preferences { prefs, saved, settings_revision } => {
                        let result = hisyocode_core::settings_catalog::update(|| {
                            let mut prefs = *prefs;
                            let stored = hisyocode_core::ui_prefs::load(&home);
                            if settings_revision != hisyocode_core::settings_catalog::phone_revision() {
                                hisyocode_core::settings_catalog::sync_mcp_ui_prefs(&mut prefs, &stored);
                            } else {
                                prefs.show_working = stored.show_working;
                            }
                            hisyocode_core::ui_prefs::save(&home, &prefs)
                        });
                        if let Some(saved) = saved {
                            let _ = saved.send(result);
                        } else if let Err(error) = result {
                            let _ = errors.send(error);
                        }
                    }
                    StateSave::SidebarDimensions(width, collapsed) => {
                        let _span = hisyocode_core::dlog::slow("preferences.sidebar.save");
                        if let Err(error) = hisyocode_core::settings::sidebar_layout::save_dimensions(&home, width, collapsed) {
                            let _ = errors.send(error);
                        }
                    }
                    StateSave::Unread => {
                        flush_pending_unread(&worker_unread, Some(&errors));
                    }
                    StateSave::File(name, save) => {
                        let _span = hisyocode_core::dlog::slow(name);
                        if let Err(error) = save() {
                            hisyocode_core::dlog::err(name, &error);
                            let _ = errors.send(error);
                        }
                    }
                    StateSave::Barrier(ready) => {
                        flush_pending_unread(&worker_unread, Some(&errors));
                        let _ = ready.send(());
                    }
                }
            }
            flush_pending_unread(&worker_unread, Some(&errors));
        });
        self.state_writer = Some(StateWriter {
            sender: Some(sender),
            queue_sender: Some(queue_sender),
            queue_updates,
            queue_generation: Default::default(),
            unread_pending,
            errors: received_errors,
            worker: Some(worker),
            queue_worker: Some(queue_worker),
            queue_loaded,
            file_revision: Default::default(),
        });
    }

    pub(crate) fn save_state_file(&self, name: &'static str, save: impl FnOnce() -> Result<(), String> + Send + 'static) -> Result<(), String> {
        if let Some(writer) = self.state_writer.as_ref() {
            let sender = writer.sender.as_ref().ok_or("設定を保存できません")?;
            sender.send(StateSave::File(name, Box::new(save))).map_err(|_| "設定を保存できません")?;
            writer.file_revision.set(writer.file_revision() + 1);
            Ok(())
        } else {
            save()
        }
    }

    pub(in crate::root) fn save_unread_preferences(
        &self,
        home: &Path,
        deltas: Vec<hisyocode_core::ui_prefs::ThreadReadDelta>,
    ) -> Result<(), String> {
        if deltas.is_empty() {
            return Ok(());
        }
        if let Some(writer) = self.state_writer.as_ref() {
            let sender = writer.sender.as_ref().ok_or("未読を保存できません")?;
            let need_wake = {
                let mut state = writer.unread_pending.lock().unwrap_or_else(|error| error.into_inner());
                let entries = state.by_home.entry(home.to_owned()).or_default();
                for (key, before, local) in deltas {
                    hisyocode_core::ui_prefs::ThreadReads::coalesce_delta(entries, key, before, local);
                }
                if entries.is_empty() || state.scheduled {
                    false
                } else {
                    state.scheduled = true;
                    true
                }
            };
            if need_wake && sender.send(StateSave::Unread).is_err() {
                let mut state = writer.unread_pending.lock().unwrap_or_else(|error| error.into_inner());
                state.scheduled = false;
                return Err("未読を保存できません".into());
            }
            Ok(())
        } else {
            hisyocode_core::ui_prefs::ThreadReads::save_deltas(home, &deltas)
        }
    }

    pub(in crate::root) fn save_sidebar_layout(&self) -> Result<(), String> {
        let layout = &self.fill.sidebar;
        if let Some(sender) = self.state_writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
            sender.send(StateSave::SidebarDimensions(layout.width, layout.collapsed))
                .map_err(|_| "サイドバーを保存できません".into())
        } else {
            let base = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            hisyocode_core::settings::sidebar_layout::save_dimensions(&base, layout.width, layout.collapsed)
        }
    }

    pub(crate) fn save_ui_preferences(&self) -> Result<(), String> {
        self.save_ui_preferences_inner(false)
    }

    pub(crate) fn save_ui_preferences_before_launch(&self) -> Result<(), String> {
        self.save_ui_preferences_inner(true)
    }

    fn save_ui_preferences_inner(&self, wait: bool) -> Result<(), String> {
        let _span = ui_diagnostics::span("preferences.save");
        if let Some(sender) = self.state_writer.as_ref().and_then(|writer| writer.sender.as_ref()) {
            let (saved, result) = mpsc::channel();
            sender.send(StateSave::Preferences {
                prefs: Box::new(self.fill.prefs.clone()),
                saved: wait.then_some(saved),
                settings_revision: self.refresh.frame.phone_settings_revision,
            }).map_err(|_| "設定を保存できません".to_string())?;
            if wait {
                return result.recv().map_err(|_| "設定を保存できません".to_string())?;
            }
            Ok(())
        } else {
            hisyocode_core::ui_prefs::save(&self.refresh_home(), &self.fill.prefs)
        }
    }

    pub(in crate::root) fn poll_state_save(&mut self, cx: &mut Context<Self>) {
        let (error, queue_update) = match self.state_writer.as_ref() {
            Some(writer) => {
                let error = writer.errors.try_iter().last();
                let queue_update = writer.queue_updates.try_iter().last()
                    .filter(|(generation, _)| *generation == writer.queue_generation.get())
                    .map(|(_, queue)| queue);
                (error, queue_update)
            }
            None => (None, None),
        };
        let mut changed = false;
        if let Some(error) = error {
            self.last_error = Some(error);
            changed = true;
        }
        if let Some(queue) = queue_update {
            if self.queue != queue {
                self.queue = queue;
                changed = true;
            }
        }
        if changed {
            cx.notify();
        }
    }
}
