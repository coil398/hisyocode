use super::*;

#[derive(PartialEq, Eq)]
pub(in crate::root) struct AttachmentTarget {
    pub(super) scope: super::super::file_preview::FileTabScope,
    pub(super) location: Location,
    pub(super) remote: Option<String>,
    pub(super) epoch: u64,
    pub(super) queue_edit: Option<String>,
}

#[derive(Default)]
pub(in crate::root) struct AttachmentJobs {
    pub(super) target: Option<AttachmentTarget>,
    pub(super) next_id: u64,
    pub(super) pending: std::collections::VecDeque<(u64, Option<AttachmentResult>)>,
    pub(super) deferred_send: Option<(&'static str, String, Option<super::super::conversation_windows::ApprovalTarget>)>,
}

#[derive(Default)]
pub(super) struct AttachmentResult {
    pub(super) attachments: Vec<Attachment>,
    pub(super) error: Option<String>,
    pub(super) clear_error: bool,
    /// 失敗したときに入力欄へ入れる文。
    pub(super) insert_on_error: Option<String>,
    #[cfg(windows)]
    pub(super) fallback: Option<(String, String)>,
}

impl AttachmentResult {
    pub(super) fn picker_error(error: impl std::fmt::Display) -> Self {
        Self { error: Some(format!("ファイルを選べませんでした\n{error}")), ..Self::default() }
    }
}

impl AttachmentJobs {
    pub(in crate::root) fn has_deferred_send(&self) -> bool {
        self.deferred_send.is_some()
    }

    pub(super) fn reset(&mut self) {
        self.target = None;
        self.pending.clear();
        self.deferred_send = None;
    }

    pub(super) fn begin(&mut self, target: AttachmentTarget) -> u64 {
        if self.target.as_ref() != Some(&target) {
            self.reset();
            self.target = Some(target);
        }
        self.next_id += 1;
        self.pending.push_back((self.next_id, None));
        self.next_id
    }

    pub(super) fn finish(&mut self, id: u64, target: &AttachmentTarget, result: AttachmentResult) -> Vec<AttachmentResult> {
        if self.target.as_ref() != Some(target) {
            return Vec::new();
        }
        let Some((_, slot)) = self.pending.iter_mut().find(|(pending, _)| *pending == id) else {
            return Vec::new();
        };
        *slot = Some(result);
        let mut ready = Vec::new();
        while self.pending.front().is_some_and(|(_, slot)| slot.is_some()) {
            if let Some((_, Some(result))) = self.pending.pop_front() {
                ready.push(result);
            }
        }
        ready
    }
}

impl RootView {
    pub(in crate::root) fn attachment_target(&self) -> AttachmentTarget {
        AttachmentTarget {
            scope: self.file_tab_scope(),
            location: self.composer_location(),
            remote: self.composer_remote().map(|remote| remote.remote.id.clone()),
            epoch: self.composer.attachment_epoch,
            queue_edit: self.queue_editing.as_ref().map(|edit| edit.id.clone()),
        }
    }

    pub(in crate::root) fn sync_composer_attachments(&mut self) {
        if self.attachment_jobs.target.is_some()
            && self.attachment_jobs.target.as_ref() != Some(&self.attachment_target())
        {
            self.attachment_jobs.reset();
        }
    }

    pub(in crate::root) fn defer_send_for_attachments(&mut self, command: &'static str) -> bool {
        self.defer_send_for_attachments_to(command, None)
    }

    pub(in crate::root) fn defer_send_for_attachments_to(
        &mut self, command: &'static str, target: Option<super::super::conversation_windows::ApprovalTarget>,
    ) -> bool {
        self.sync_composer_attachments();
        if self.attachment_jobs.pending.is_empty() {
            return false;
        }
        self.attachment_jobs.deferred_send = Some((command, self.composer.draft.clone(), target));
        true
    }

    pub(super) fn apply_attachment_job(&mut self, id: u64, result: AttachmentResult) {
        let target = self.attachment_target();
        for result in self.attachment_jobs.finish(id, &target, result) {
            let AttachmentResult { attachments, error, clear_error, insert_on_error, #[cfg(windows)] fallback } = result;
            for attachment in attachments {
                self.composer.apply_attachment(attachment);
            }
            if error.is_some() {
                self.attachment_jobs.deferred_send = None;
                if let Some(text) = insert_on_error {
                    self.insert_input(InputField::Composer, &text);
                }
            }
            if error.is_some() || clear_error {
                self.last_error = error;
            }
            #[cfg(windows)]
            if let Some((_, text)) = fallback.filter(|(draft, _)| *draft == self.composer.draft) {
                self.paste_composer_text(&text);
            }
        }
        if self.attachment_jobs.pending.is_empty() {
            self.attachment_jobs.target = None;
            if let Some((command, _, target)) = self.attachment_jobs.deferred_send.take()
                .filter(|(_, draft, _)| *draft == self.composer.draft)
            {
                if self.companion.is_some() {
                    self.queue_companion_send(target);
                } else {
                    let _ = self.dispatch(command);
                }
            }
        }
    }

    pub(super) fn check_attachment_paths(paths: Vec<PathBuf>, images_supported: bool, dropped: bool) -> AttachmentResult {
        let _span = hisyocode_core::dlog::slow("composer.attach.paths");
        let mut result = AttachmentResult { clear_error: dropped, ..Default::default() };
        for path in paths.iter() {
            match Attachment::read(path, images_supported) {
                Ok(attachment) => result.attachments.push(attachment),
                Err(error) => result.error = Some(error),
            }
        }
        result
    }

    pub(crate) fn attach_dropped_paths(&mut self, paths: &[PathBuf], cx: &mut Context<Self>) {
        let paths = paths.to_vec();
        let images_supported = self.composer_supports_images();
        self.schedule_attachment(cx, move || Self::check_attachment_paths(paths, images_supported, true));
    }

    #[cfg(test)]
    pub(in crate::root) fn hold_test_attachment(&mut self, attachment: Attachment) -> impl FnOnce(&mut Self) {
        let id = self.attachment_jobs.begin(self.attachment_target());
        move |root| root.apply_attachment_job(id, AttachmentResult {
            attachments: vec![attachment],
            ..Default::default()
        })
    }

    pub(in crate::root) fn attach_recording(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.schedule_attachment(cx, move || {
            let result = Self::check_attachment_paths(vec![path.clone()], true, false);
            if result.attachments.is_empty() {
                let _ = std::fs::remove_file(&path);
            }
            result
        });
    }

    pub(super) fn schedule_attachment(
        &mut self, cx: &mut Context<Self>, work: impl FnOnce() -> AttachmentResult + Send + 'static,
    ) {
        let target = self.attachment_target();
        let id = self.attachment_jobs.begin(target);
        cx.spawn(async move |root, cx| {
            let result = cx.background_executor().spawn(async move { work() }).await;
            let _ = root.update(cx, |root, cx| {
                root.apply_attachment_job(id, result);
                cx.notify();
            });
        }).detach();
    }

    pub(in crate::root) fn attach_clipboard_image(&mut self, image: gpui::Image, cx: &mut Context<Self>) {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let supported = self.composer_supports_images();
        self.schedule_attachment(cx, move || {
            match Attachment::save_image(&home, image.format, image.bytes, supported) {
                Ok(attachment) => AttachmentResult { attachments: vec![attachment], clear_error: true, ..Default::default() },
                Err(error) => AttachmentResult { error: Some(error), ..Default::default() },
            }
        });
    }

    /// 貼り付けた Issue・PR の URL の件名と本文を読み、文字ファイルにして添える。読めなければ URL を文のまま入れる。
    pub(in crate::root) fn attach_link(&mut self, url: String, cx: &mut Context<Self>) {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let cwd = self.active_cwd().unwrap_or_else(|| home.clone());
        let project = hisyocode_core::terminal::ProjectDirectory::new(&cwd, self.composer_location());
        self.schedule_attachment(cx, move || {
            let read = project.and_then(|project| hisyocode_core::git::github::read_link(&project, &url));
            match read.and_then(|link| Attachment::save_text(&home, &format!("{}.md", link.label), &link.text)) {
                Ok(attachment) => AttachmentResult { attachments: vec![attachment], clear_error: true, ..Default::default() },
                Err(error) => AttachmentResult {
                    error: Some(format!("Issue・PR を読み込めませんでした\n{error}")),
                    insert_on_error: Some(url),
                    ..Default::default()
                },
            }
        });
    }

    /// 長い貼り付けを文字ファイルにして添える。
    pub(in crate::root) fn attach_pasted_text(&mut self, text: String, cx: &mut Context<Self>) {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        self.schedule_attachment(cx, move || {
            match Attachment::save_text(&home, "貼り付け.txt", &text) {
                Ok(attachment) => AttachmentResult { attachments: vec![attachment], clear_error: true, ..Default::default() },
                Err(error) => AttachmentResult { error: Some(error), insert_on_error: Some(text), ..Default::default() },
            }
        });
    }

    #[cfg(windows)]
    pub(in crate::root) fn attach_windows_clipboard_image(
        &mut self, raw: crate::windows_clipboard::RawImage, fallback: Option<String>, cx: &mut Context<Self>,
    ) {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        let supported = self.composer_supports_images();
        let draft = self.composer.draft.clone();
        self.schedule_attachment(cx, move || {
            let Some(bytes) = raw.into_png() else {
                return AttachmentResult { fallback: fallback.map(|text| (draft, text)), ..Default::default() };
            };
            match Attachment::save_image(&home, gpui::ImageFormat::Png, bytes, supported) {
                Ok(attachment) => AttachmentResult { attachments: vec![attachment], clear_error: true, ..Default::default() },
                Err(error) => AttachmentResult { error: Some(error), ..Default::default() },
            }
        });
    }
}
