use super::*;

impl RootView {
    pub(crate) fn manual_command<T: Send + 'static>(
        &mut self, name: &'static str,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        apply: impl FnOnce(&mut Self, T) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        let key = self.displayed_key();
        let cwd = self.active_cwd();
        let generation = self.selection_revision;
        let palette = (self.palette.open, self.palette.argument, self.palette.query.clone());
        self.serial_command(name, work, move |root, result| {
            if root.selection_revision == generation && root.displayed_key() == key && root.active_cwd() == cwd
                && (!root.palette.open || (root.palette.open, root.palette.argument, &root.palette.query)
                    == (palette.0, palette.1, &palette.2))
            {
                apply(root, result?)?;
            }
            Ok(())
        })
    }

    pub(crate) fn serial_command<T: Send + 'static>(
        &mut self, name: &'static str,
        work: impl FnOnce() -> Result<T, String> + Send + 'static,
        complete: impl FnOnce(&mut Self, Result<T, String>) -> Result<(), String> + Send + 'static,
    ) -> Result<(), String> {
        if self.desktop_services {
            let owner = thread_scoped_command(name).then(|| self.displayed_key()).flatten();
            self.manual_jobs.push_back((name, Box::new(move || {
                let result = work();
                Ok(Box::new(move |root| complete(root, result).or_else(|error| root.thread_failed(owner, error))))
            })));
            Ok(())
        } else {
            complete(self, work())
        }
    }

    pub(super) fn drive_manual_jobs(&mut self, cx: &mut Context<Self>) {
        if self.manual_job_busy {
            return;
        }
        let Some((name, job)) = self.manual_jobs.pop_front() else { return };
        self.manual_job_busy = true;
        cx.spawn(async move |this, cx| {
            let result = cx.background_executor().spawn(async move {
                let _span = hisyocode_core::dlog::slow(name);
                job()
            }).await;
            let _ = this.update(cx, |root, cx| {
                root.manual_job_busy = false;
                if let Err(error) = result.and_then(|apply| apply(root)) {
                    root.fill.announce_error(&error);
                    root.last_error = Some(error);
                }
                if matches!(name, "worktree.showArchivedDiff" | "worktree.restore") {
                    root.notify_right_panel(cx);
                }
                if name.starts_with("thread.") || name == "events.rollback" {
                    root.refresh_live(cx);
                }
                cx.notify();
                root.drive_manual_jobs(cx);
            });
        }).detach();
    }

    pub(super) fn drive_local_jobs(&mut self, cx: &mut Context<Self>) {
        for (name, job) in std::mem::take(&mut self.local_jobs) {
            cx.spawn(async move |this, cx| {
                let result = cx.background_executor().spawn(async move {
                    let started = std::time::Instant::now();
                    let result = job();
                    hisyocode_core::dlog::kv("operation.done", &[
                        ("span", name), ("ms", &started.elapsed().as_millis().to_string()),
                    ]);
                    result
                }).await;
                let _ = this.update(cx, |root, cx| {
                    let _span = ui_diagnostics::span("operation.apply");
                    if let Err(error) = result.and_then(|finish| finish(root)) {
                        root.fill.announce_error(&error);
                        root.last_error = Some(error);
                    }
                    root.refresh_live(cx);
                    cx.notify();
                });
            }).detach();
        }
    }

    pub(super) fn wake_send_jobs(&self, drive: fn(&mut Self, &mut Context<Self>)) {
        let Some((root, cx)) = &self.send_job_context else { return };
        let root = root.clone();
        // Command handlers can enqueue without a Context. Drive after the
        // current entity update so all of the command's UI state is in place.
        cx.spawn(async move |cx| {
            let _ = root.update(cx, drive);
        }).detach();
    }
}
