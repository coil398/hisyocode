use super::*;

impl RootView {
    pub(super) fn displayed_child_approval<'a, 'b>(
        &self,
        children: &'b [Child<'a>],
    ) -> Option<(&'b Child<'a>, &'a ApprovalRequest)> {
        let pending = children
            .iter()
            .flat_map(|child| child.approvals.iter().map(move |request| (child, *request)));
        self.child_controls
            .active_approval
            .as_ref()
            .and_then(|(key, id)| {
                pending.clone().find(|(child, request)| {
                    &Self::child_approval_key(&child.target) == key && &request.id == id
                })
            })
            .or_else(|| pending.into_iter().next())
    }

    fn child_request(&self, target: &ChildTarget, id: &str) -> Result<ApprovalRequest, String> {
        self.children()
            .into_iter()
            .find(|child| &child.target == target)
            .and_then(|child| child.approvals.into_iter().find(|request| request.id == id))
            .cloned()
            .ok_or_else(|| "子スレッドの確認はありません".into())
    }

    pub(super) fn child_approval_key(target: &ChildTarget) -> ThreadKey {
        if target.remote_id.is_some() {
            target.key.clone()
        } else {
            ThreadKey(target.thread.0.clone())
        }
    }

    pub(super) fn decide_child_approval(
        &mut self,
        target: &ChildTarget,
        id: &str,
        decision: ApprovalDecision,
    ) -> Result<(), String> {
        let request = self.child_request(target, id)?;
        let client = self.child_client(target)?;
        let thread = target.thread.clone();
        let end_plan = (matches!(
            decision,
            ApprovalDecision::Accept | ApprovalDecision::AcceptForSession
        ) && hisyocode_core::session::plan_doc::is_exit_plan(&request))
        .then(|| target.key.clone());
        self.submit_approval(
            Self::child_approval_key(target),
            request.id,
            None,
            end_plan,
            self.child_parent_key(),
            move |id| client.approve(&thread, id, decision),
        )?;
        if self.focus == Focus::ChildApprovalAnswer {
            self.focus_composer();
        }
        self.sync_child_answer_target();
        Ok(())
    }

    pub(super) fn choose_child_answer(
        &mut self,
        target: &ChildTarget,
        id: &str,
        index: usize,
        option: usize,
    ) -> Result<(), String> {
        let request = self.child_request(target, id)?;
        let key = (Self::child_approval_key(target), request.id);
        let ApprovalKind::UserInput { questions, .. } = request.kind else {
            return Err("質問はありません".into());
        };
        if self.input_answers.get(&key).map_or(0, BTreeMap::len) != index {
            return Err("質問が変わりました".into());
        }
        let question = questions.get(index).ok_or("質問はありません")?;
        let label = question
            .options
            .get(option)
            .ok_or("選択肢はありません")?
            .label
            .clone();
        if !question.multi_select {
            return self.answer_child(target, id, Some(vec![label]));
        }
        let choices = self.input_choices.entry(key).or_default();
        if choices.0 != index {
            *choices = (index, BTreeSet::new());
        }
        if !choices.1.remove(&option) {
            choices.1.insert(option);
        }
        Ok(())
    }

    pub(super) fn answer_child(
        &mut self,
        target: &ChildTarget,
        id: &str,
        picked: Option<Vec<String>>,
    ) -> Result<(), String> {
        let request = self.child_request(target, id)?;
        let ApprovalKind::UserInput { questions, .. } = request.kind else {
            return Err("質問はありません".into());
        };
        let key = (Self::child_approval_key(target), request.id.clone());
        let index = self.input_answers.get(&key).map_or(0, BTreeMap::len);
        let values = picked.unwrap_or_else(|| {
            let options = questions
                .get(index)
                .map_or(&[][..], |question| &question.options[..]);
            let typed = self.child_controls.answer_draft.trim();
            self.input_choices
                .get(&key)
                .filter(|(at, _)| *at == index)
                .into_iter()
                .flat_map(|(_, choice)| choice)
                .filter_map(|option| options.get(*option))
                .map(|option| option.label.clone())
                .chain(
                    (self.child_controls.answer_target.as_ref() == Some(&key) && !typed.is_empty())
                        .then(|| typed.to_owned()),
                )
                .collect()
        });
        if values.is_empty() {
            return Err("回答を入力してください".into());
        }
        let saved = self.input_answers.entry(key.clone()).or_default();
        let Some(answers) = collect_input_answer(saved, &questions, values)? else {
            self.input_choices.remove(&key);
            self.child_controls.answer_draft.clear();
            self.reset_child_text_input(InputField::ChildApprovalAnswer);
            return Ok(());
        };
        let client = self.child_client(target)?;
        let thread = target.thread.clone();
        self.submit_approval(
            Self::child_approval_key(target),
            request.id,
            None,
            None,
            self.child_parent_key(),
            move |id| client.answer_input(&thread, id, &answers),
        )?;
        if self.focus == Focus::ChildApprovalAnswer {
            self.focus_composer();
        }
        self.sync_child_answer_target();
        Ok(())
    }

    pub(super) fn current_child_question(&self) -> Option<(ChildTarget, &ApprovalRequest)> {
        let children = self.children();
        let (child, request) = self.displayed_child_approval(&children)?;
        matches!(request.kind, ApprovalKind::UserInput { .. })
            .then(|| (child.target.clone(), request))
    }

    pub(in crate::root) fn sync_child_answer_target(&mut self) {
        let (active, next) = self.displayed_child_approval(&self.children()).map_or(
            (None, None),
            |(child, request)| {
                let active = (Self::child_approval_key(&child.target), request.id.clone());
                let next =
                    matches!(request.kind, ApprovalKind::UserInput { .. }).then(|| active.clone());
                (Some(active), next)
            },
        );
        self.child_controls.active_approval = active;
        if self.child_controls.answer_target != next {
            self.clear_child_answer();
            self.child_controls.answer_target = next;
            if self.focus == Focus::ChildApprovalAnswer {
                self.child_controls.returned_to_list = true;
                self.focus = Focus::List;
            }
        }
    }

    pub(in crate::root) fn child_answer_open(&self) -> bool {
        self.child_controls.answer_target.is_some() && self.child_parent_key().is_some()
    }

    pub(in crate::root) fn child_answer_secret(&self) -> bool {
        let Some((target, request)) = self.current_child_question() else {
            return self.child_controls.answer_target.is_some();
        };
        let key = (Self::child_approval_key(&target), request.id.clone());
        if self.child_controls.answer_target.as_ref() != Some(&key) {
            return self.child_controls.answer_target.is_some();
        }
        let ApprovalKind::UserInput { questions, .. } = &request.kind else {
            return false;
        };
        let index = self.input_answers.get(&key).map_or(0, BTreeMap::len);
        questions
            .get(index)
            .is_some_and(|question| question.is_secret)
    }

    pub(in crate::root) fn child_input_returned_to_list(&self) -> bool {
        self.focus == Focus::List && self.child_controls.returned_to_list
    }

    pub(in crate::root) fn clear_child_input_list_focus(&mut self) {
        self.child_controls.returned_to_list = false;
    }

    pub(in crate::root) fn block_parent_composer_command(&self, command: &str) -> bool {
        matches!(
            self.focus,
            Focus::ChildFollowUp | Focus::ChildApprovalAnswer
        ) && self.is_parent_composer_command(command)
    }

    pub(in crate::root) fn is_parent_composer_command(&self, command: &str) -> bool {
        command.starts_with("composer.")
            || (command == "confirm" && self.pending_confirm.is_none() && !self.palette.open)
    }

    pub(in crate::root) fn child_input_key(&mut self, stroke: &str) -> Option<Result<(), String>> {
        let field = match self.input_target() {
            Some(InputField::ChildFollowUp) => InputField::ChildFollowUp,
            Some(InputField::ChildApprovalAnswer) => InputField::ChildApprovalAnswer,
            _ if matches!(
                self.focus,
                Focus::ChildFollowUp | Focus::ChildApprovalAnswer
            ) && matches!(
                stroke,
                "enter" | "ctrl-enter" | "cmd-enter" | "shift-enter" | "backspace"
            ) =>
            {
                return Some(Ok(()));
            }
            _ => return None,
        };
        Some(match stroke {
            "escape" => {
                if field == InputField::ChildFollowUp {
                    self.close_child_followup();
                } else {
                    self.clear_child_answer();
                    self.focus_composer();
                }
                Ok(())
            }
            "shift-enter" => {
                self.insert_input(field, "\n");
                Ok(())
            }
            "enter" | "ctrl-enter" | "cmd-enter" if field == InputField::ChildFollowUp => {
                self.send_child_followup()
            }
            "enter" | "ctrl-enter" | "cmd-enter" => {
                self.sync_child_answer_target();
                if self.focus != Focus::ChildApprovalAnswer {
                    return Some(Ok(()));
                }
                let Some((target, request)) = self.current_child_question() else {
                    return Some(Err("質問はありません".into()));
                };
                let id = request.id.clone();
                self.answer_child(&target, &id, None)
            }
            _ => return None,
        })
    }
}
