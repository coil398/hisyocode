use super::*;

impl RootView {
    pub(in crate::root) fn diff_comment_cwd(&self) -> Result<std::path::PathBuf, String> {
        let project = self.terminal_project()?;
        hisyocode_core::project::project_files::filesystem_root(&project)
    }

    pub(in crate::root) fn cached_diff_comments(&self) -> &[hisyocode_core::git::diff_comments::DiffComment] {
        let frame = self.frame_data();
        if self.diff_comment_cwd().ok().as_ref() == frame.comment_cwd.as_ref() {
            &frame.comments
        } else {
            &[]
        }
    }

    fn update_diff_comments(
        &mut self, name: &'static str, cwd: std::path::PathBuf,
        update: impl FnOnce(&std::path::Path, &std::path::Path) -> Result<(), String> + Send + 'static,
        notice: Option<String>,
    ) -> Result<(), String> {
        let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
        self.serial_command(name, move || {
            update(&home, &cwd)?;
            let comments = hisyocode_core::git::diff_comments::list(&home, &cwd);
            Ok((cwd, comments))
        }, move |root, result| {
            let (cwd, comments) = result?;
            root.project_git.comments_revision += 1;
            root.settings.data_generation += 1;
            if root.diff_comment_cwd().as_ref() == Ok(&cwd) {
                root.refresh.frame.comment_cwd = Some(cwd);
                root.refresh.frame.comments = comments;
            }
            if let Some(notice) = notice {
                root.fill.note(notice);
            }
            Ok(())
        })
    }

    pub(in crate::root) fn add_diff_comment(&mut self) -> Result<(), String> {
        use hisyocode_core::git::diff_comments;
        let raw = self.palette_query();
        let cwd = self.diff_comment_cwd()?;
        let (file, line, end, side, excerpt, body) = if let Some(target) = self.diff_comment_target() {
            if self.terminal_project().as_ref() != Ok(&target.project) {
                return Err("作業場所が変わりました".into());
            }
            (hisyocode_core::project::project_files::relative_label(&target.path), target.start_line,
                target.end_line, target.side, target.excerpt.clone(), raw)
        } else {
            let (spec, body) = raw.split_once(char::is_whitespace).ok_or("本文を入力してください")?;
            let (file, range) = spec.rsplit_once(':').ok_or("行番号を確認してください")?;
            let (line, end) = diff_comments::parse_line_range(range).map_err(|_| "行番号を確認してください")?;
            (file.to_owned(), line, end, None, None, body.trim().to_owned())
        };
        if body.trim().is_empty() {
            return Err("本文を入力してください".into());
        }
        if file.trim().is_empty() {
            return Err("ファイルを入力してください".into());
        }
        self.update_diff_comments("diff.comment.add", cwd, move |home, cwd| {
            diff_comments::add_range(home, cwd, &file, line, end, side, excerpt.as_deref(), &body).map(|_| ())
        }, None)?;
        self.clear_diff_comment_target();
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn delete_diff_comment(&mut self) -> Result<(), String> {
        let cwd = self.diff_comment_cwd()?;
        let id = self.palette_query();
        self.update_diff_comments("diff.comment.remove", cwd, move |home, cwd| {
            hisyocode_core::git::diff_comments::remove(home, cwd, &id)
        }, None)?;
        self.palette.close();
        Ok(())
    }

    pub(in crate::root) fn clear_diff_comments(&mut self) -> Result<(), String> {
        let cwd = self.diff_comment_cwd()?;
        self.update_diff_comments("diff.comment.clear", cwd, |home, cwd| {
            hisyocode_core::git::diff_comments::clear(home, cwd).map(|_| ())
        }, None)?;
        self.palette.close();
        Ok(())
    }

    fn project_diff_comments(&self, cwd: &std::path::Path) -> Vec<hisyocode_core::git::diff_comments::DiffComment> {
        if self.desktop_services {
            self.cached_diff_comments().to_vec()
        } else {
            let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            hisyocode_core::git::diff_comments::list(&home, cwd)
        }
    }

    pub fn diff_comment_lines(&self) -> Vec<String> {
        let Ok(cwd) = self.diff_comment_cwd() else { return Vec::new() };
        self.project_diff_comments(&cwd).iter().map(|item| {
            format!("{} {} {}", item.id, hisyocode_core::git::diff_comments::location_label(item), item.body)
        }).collect()
    }

    fn diff_comment_batch(&self) -> Result<(DiffCommentBatch, String), String> {
        let cwd = self.diff_comment_cwd()?;
        let comments = if self.desktop_services && self.frame_data().comment_cwd.as_ref() == Some(&cwd) {
            self.frame_data().comments.clone()
        } else {
            let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            hisyocode_core::git::diff_comments::list(&home, &cwd)
        };
        let prompt = hisyocode_core::git::diff_comments::format_batch_prompt(&comments).ok_or("コメントがありません")?;
        Ok((DiffCommentBatch { cwd, comments, started: Instant::now() }, prompt))
    }

    pub(in crate::root) fn insert_diff_comments(&mut self) -> Result<(), String> {
        let (_, text) = self.diff_comment_batch()?;
        self.insert_diff_prompt(text, "コメントを入力欄へまとめました");
        Ok(())
    }

    pub(in crate::root) fn insert_diff_prompt(&mut self, text: String, notice: &str) {
        let draft = if self.composer.draft.is_empty() {
            text
        } else {
            format!("{}\n\n{text}", self.composer.draft)
        };
        self.composer.set_draft(draft);
        self.reset_composer_input();
        self.palette.close();
        self.show_conversation();
        self.focus_composer();
        self.fill.note(notice);
    }

    pub(in crate::root) fn send_diff_comments(&mut self) -> Result<(), String> {
        let (batch, text) = self.diff_comment_batch()?;
        self.send_diff_prompt(DiffPromptBatch::Comments(batch), text)
    }

    pub(in crate::root) fn send_diff_prompt(&mut self, batch: DiffPromptBatch, text: String) -> Result<(), String> {
        if !self.new_thread.open && (self.displaying_web_plugin() || self.displaying_hermes()
            || self.showing_external_thread() || self.composer_answers_question())
        {
            return Err("この会話には送信できません".into());
        }
        batch.log_result("started");
        self.palette.close();
        if self.new_thread.open {
            return self.send_fresh_diff_prompt(batch, text);
        }
        let key = self.selected_key().ok_or("送信先がありません")?;
        if self.fresh_launch_waiting(&key) {
            return Err("この会話にはまだ送信できません".into());
        }
        if self.desktop_services {
            self.schedule_local_send(text, Vec::new(), false, Some(batch), false)
        } else {
            self.send_local_prompt(&text, &[], "composer_send", false, None)
                .inspect_err(|_| batch.log_result("failed"))?;
            self.complete_diff_prompt_send(batch)
        }
    }

    pub(in crate::root) fn complete_diff_prompt_send(&mut self, batch: DiffPromptBatch) -> Result<(), String> {
        match batch {
            DiffPromptBatch::Comments(batch) => self.complete_diff_comment_send(batch),
            DiffPromptBatch::Review(batch) => { self.complete_diff_review_send(batch); Ok(()) }
            DiffPromptBatch::GithubFix(batch) => { self.complete_github_fix_send(batch); Ok(()) }
        }
    }

    fn complete_diff_comment_send(&mut self, batch: DiffCommentBatch) -> Result<(), String> {
        batch.log_result("sent");
        let DiffCommentBatch { cwd, comments, .. } = batch;
        let notice = format!("コメント {} 件を送信しました", comments.len());
        if self.refresh.frame.comment_cwd.as_ref() == Some(&cwd) {
            self.refresh.frame.comments.retain(|comment| !comments.contains(comment));
            self.project_git.comments_revision += 1;
        }
        self.update_diff_comments("diff.comment.sent", cwd, move |home, cwd| {
            hisyocode_core::git::diff_comments::remove_sent(home, cwd, &comments)
        }, Some(notice))
    }
}
