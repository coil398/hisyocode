use super::*;

impl RootView {
    pub(in crate::root) fn answer_user_input(&mut self) -> Result<(), String> {
        let _span = ui_diagnostics::span("approval.input");
        if self.displaying_web_plugin() {
            return Err("入力の要求がありません".into());
        }
        if self.displaying_hermes() {
            let text = self.composer.draft.clone();
            if text.trim().is_empty() {
                return Err("空".into());
            }
            if !matches!(self.hermes.approval().map(|request| &request.kind), Some(ApprovalKind::UserInput { .. })) {
                return Err("入力の要求がありません".into());
            }
            return self.respond_hermes(text);
        }
        self.submit_input_answer(None)
    }

    /// 開いている質問。（スレッド, 依頼元, 依頼, 他PC）。
    fn pending_user_input(&mut self) -> Result<(ThreadKey, ThreadId, ApprovalRequest, Option<RemoteAgent>), String> {
        if self.displaying_web_plugin() || self.displaying_hermes() {
            return Err("入力の要求がありません".into());
        }
        if !self.desktop_services && self.remote_selected.is_none() { self.live.refresh(); }
        let (key, owner, request, remote) = if let Some((remote, thread)) = self.selected_remote() {
            let request = self.remote_approvals().next().ok_or("入力の要求がありません")?;
            (remote.key(thread), thread.clone(), request.clone(), Some(remote.agent()))
        } else {
            let (owner, request) = self.local_approvals().next().ok_or("入力の要求がありません")?;
            (ThreadKey(owner.0.clone()), owner.clone(), request.clone(), None)
        };
        if !matches!(request.kind, ApprovalKind::UserInput { .. }) { return Err("入力の要求がありません".into()); }
        Ok((key, owner, request, remote))
    }

    /// 質問の選択肢を押した。1 つだけ選ぶ質問はそのまま答え、複数選べる質問は選択を切り替える。
    pub(in crate::root) fn choose_input_option(&mut self, approval_id: &str, question: usize, option: usize) -> Result<(), String> {
        if self.choose_companion_option(approval_id, question, option) { return Ok(()); }
        let (key, _, request, _) = self.pending_user_input()?;
        let ApprovalKind::UserInput { questions, .. } = &request.kind else { return Err("入力の要求がありません".into()); };
        let target = (key, request.id.clone());
        let current = self.input_answers.get(&target).map_or(0, BTreeMap::len);
        if request.id != approval_id || current != question {
            return Err("質問が変わりました".into());
        }
        let item = questions.get(question).ok_or("質問がありません")?;
        let label = item.options.get(option).ok_or("選択肢がありません")?.label.clone();
        if !item.multi_select {
            return self.submit_input_answer(Some(vec![label]));
        }
        let choices = self.input_choices.entry(target).or_default();
        if choices.0 != question { *choices = (question, BTreeSet::new()); }
        if !choices.1.remove(&option) { choices.1.insert(option); }
        Ok(())
    }

    /// `picked` は押した選択肢。無ければ複数選択の選択と送信欄の文を答えにする。送信欄の添付はどちらにも付く。
    pub(in crate::root) fn submit_input_answer(&mut self, picked: Option<Vec<String>>) -> Result<(), String> {
        let (key, owner, request, remote) = self.pending_user_input()?;
        let ApprovalKind::UserInput { questions, .. } = &request.kind else { return Err("入力の要求がありません".into()); };
        let target = (key.clone(), request.id.clone());
        let index = self.input_answers.get(&target).map_or(0, BTreeMap::len);
        let draft = self.composer.draft.clone();
        let attached = self.composer.attachment_text();
        let typed = picked.is_none() && (!draft.trim().is_empty() || !attached.is_empty());
        let attach_only = picked.is_some() && !attached.is_empty();
        let text = [draft.trim(), attached.as_str()].into_iter().filter(|part| !part.is_empty())
            .collect::<Vec<_>>().join("\n\n");
        let mut values = picked.unwrap_or_else(|| {
            let chosen = self.input_choices.get(&target).filter(|(question, _)| *question == index)
                .map(|(_, options)| options.clone()).unwrap_or_default();
            let options = questions.get(index).map_or(&[][..], |question| &question.options[..]);
            chosen.iter().filter_map(|option| options.get(*option)).map(|option| option.label.clone())
                .chain(typed.then(|| text.clone())).collect()
        });
        if attach_only {
            values.push(attached);
        }
        if values.is_empty() {
            return Err("空".into());
        }
        let secret = questions.get(index).is_some_and(|question| question.is_secret);
        let sent = (typed || attach_only).then(|| (draft, typed));
        let saved = self.input_answers.entry(target.clone()).or_default();
        let Some(answers) = collect_input_answer(saved, questions, values)? else {
            self.input_choices.remove(&target);
            if let Some((_, typed)) = sent { self.clear_answered_input(typed); }
            return Ok(());
        };
        if secret {
            self.clear_secret_input();
        }
        if let Some(agent) = remote {
            return self.submit_approval(key, request.id, sent, None, None, move |id| agent.answer_input(&owner, id, &answers));
        }
        if self.desktop_services {
            let client = self.live.client();
            return self.submit_approval(key, request.id, sent, None, None, move |id| client.answer_input(&owner, id, &answers));
        }
        self.live.answer_input(&owner, &request.id, &answers)?;
        self.input_answers.remove(&target);
        self.input_choices.remove(&target);
        if let Some((_, typed)) = sent { self.clear_answered_input(typed); }
        Ok(())
    }

    /// 答えに使った送信欄の文と添付を空にする。
    pub(in crate::root) fn clear_answered_input(&mut self, typed: bool) {
        if typed {
            self.composer.set_draft("");
        }
        self.composer.attachments.clear();
        self.composer.attachment_epoch += 1;
    }

    /// 選んでいるスレッドで、入力欄が質問の答えを受け付けるか。
    pub(crate) fn composer_answers_question(&self) -> bool {
        let request = if self.displaying_web_plugin() {
            None
        } else if self.displaying_hermes() {
            self.hermes.approval()
        } else if self.remote_selected.is_some() {
            self.remote_approvals().next()
        } else {
            self.local_approvals().next().map(|(_, request)| request)
        };
        matches!(request.map(|request| &request.kind), Some(ApprovalKind::UserInput { .. }))
    }

    /// 答えを待っている今の質問。（スレッド, 依頼, 質問の番号）も返す。
    pub(in crate::root) fn current_input_position(&self) -> Option<(ThreadKey, String, usize, &hisyocode_core::agent::InputQuestion)> {
        if self.displaying_hermes() || self.displaying_web_plugin() {
            return None;
        }
        let (key, request) = if let Some((remote, thread)) = self.selected_remote() {
            (remote.key(thread), self.remote_approvals().next()?)
        } else {
            let (owner, request) = self.local_approvals().next()?;
            (ThreadKey(owner.0.clone()), request)
        };
        let ApprovalKind::UserInput { questions, .. } = &request.kind else { return None };
        let index = self.input_answers.get(&(key.clone(), request.id.clone())).map_or(0, BTreeMap::len);
        Some((key, request.id.clone(), index, questions.get(index)?))
    }

    fn current_input_question(&self) -> Option<&hisyocode_core::agent::InputQuestion> {
        self.current_input_position().map(|(_, _, _, question)| question)
    }

    /// 秘密の質問が答え以外の形で閉じたら、入力欄に残った値を消す。
    pub(in crate::root) fn drop_closed_secret_input(&mut self) {
        let now = self.current_input_position()
            .filter(|(_, _, _, question)| question.is_secret)
            .and_then(|(_, id, index, _)| Some((self.displayed_key()?, id, index)));
        let previous = std::mem::replace(&mut self.secret_question, now.clone());
        if let Some(previous) = previous {
            if now.as_ref() != Some(&previous) && self.displayed_key().as_ref() == Some(&previous.0) {
                self.clear_secret_input();
            }
        }
    }

    pub(in crate::root) fn clear_secret_input(&mut self) {
        if let Some(edit) = &mut self.queue_editing {
            if edit.previous_was_secret {
                edit.previous = PromptStash::default();
                return;
            }
        }
        self.composer.set_draft("");
        self.composer.attachments.clear();
        self.composer.attachment_epoch += 1;
    }

    /// 秘密の値を聞かれている間は、送信欄を伏せ字にして下書きに残さない。
    pub(crate) fn composer_secret(&self) -> bool {
        !self.new_thread.open && self.current_input_question().is_some_and(|question| question.is_secret)
    }
}

pub(in crate::root) fn collect_input_answer(
    saved: &mut BTreeMap<String, Vec<String>>, questions: &[hisyocode_core::agent::InputQuestion], values: Vec<String>,
) -> Result<Option<BTreeMap<String, Vec<String>>>, String> {
    let question = questions.get(saved.len()).ok_or("質問がありません")?;
    if saved.len() + 1 < questions.len() {
        saved.insert(question.id.clone(), values);
        return Ok(None);
    }
    // The final reply can be retried without losing the earlier replies.
    let mut complete = saved.clone();
    complete.insert(question.id.clone(), values);
    Ok(Some(complete))
}
