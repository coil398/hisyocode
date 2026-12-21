use super::*;

const TIMEOUT: Duration = Duration::from_secs(8);

#[derive(Default)]
pub(super) struct Prediction {
    observed: Option<(ThreadKey, Option<(u32, TurnStatus)>)>,
    candidate: Option<Candidate>,
}

struct Candidate {
    started: Instant,
    draft_revision: u64,
    state: State,
}

enum State {
    WaitingForHistory,
    Generating,
    Ready(String),
}

impl RootView {
    fn prediction_thread(&self) -> Option<(&Session, ThreadKey)> {
        let summary = self.list.sessions.get(self.list.selected?)?;
        let key = ThreadKey::of(summary);
        if !self.frame_data().features.predict_next_sentence
            || !hisyocode_core::titles::supported(&summary.agent)
            || self.showing_external_thread()
            || self.displayed_key().as_ref() != Some(&key)
        {
            return None;
        }
        Some((summary, key))
    }

    pub(super) fn refresh_next_sentence(&mut self, cx: &mut Context<Self>) {
        if !self.desktop_services {
            return;
        }
        let Some((summary, key)) = self.prediction_thread() else {
            self.next_sentence = Prediction::default();
            return;
        };
        let latest = summary
            .turns
            .last()
            .map(|turn| (turn.index, turn.status.clone()));
        let previous = self
            .next_sentence
            .observed
            .replace((key.clone(), latest.clone()));
        let Some((index, TurnStatus::Completed)) = latest else {
            self.dismiss_next_sentence();
            return;
        };
        if previous.as_ref().is_none_or(|(old, _)| old != &key) {
            self.dismiss_next_sentence();
            return;
        }
        if previous != self.next_sentence.observed {
            self.next_sentence.candidate = Some(Candidate {
                started: Instant::now(),
                draft_revision: self.composer.draft_revision,
                state: State::WaitingForHistory,
            });
        }
        if !self.prediction_candidate_current() {
            self.dismiss_next_sentence();
            return;
        }
        let Some(candidate) = self.next_sentence.candidate.as_ref() else {
            return;
        };
        if !matches!(candidate.state, State::WaitingForHistory) {
            return;
        }
        let started = candidate.started;
        if started.elapsed() >= TIMEOUT {
            self.dismiss_next_sentence();
            return;
        }
        let Some(session) = self.list.selected_session() else {
            return;
        };
        if session.turns.last().is_none_or(|turn| turn.index != index) {
            return;
        }
        let Some(prompt) = hisyocode_core::prompt_suggest::prediction_prompt(session) else {
            return;
        };
        let agent = session.agent.clone();
        let location = session.location.clone().unwrap_or(Location::Native);
        let thread = session.id.0.clone();
        let home = self.refresh_home();
        self.next_sentence.candidate.as_mut().unwrap().state = State::Generating;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let account = hisyocode_core::event_replay::load_meta(&home, &thread)
                        .and_then(|meta| meta.account_profile);
                    let seconds = TIMEOUT.saturating_sub(started.elapsed()).as_secs();
                    let result = if seconds < 4 {
                        Err("timeout")
                    } else {
                        hisyocode_core::titles::TitleCli
                            .complete(
                                &home,
                                &agent,
                                &location,
                                account.as_deref(),
                                &prompt,
                                seconds,
                                1024,
                            )
                            .and_then(|output| {
                                hisyocode_core::prompt_suggest::parse_prediction(&output)
                                    .ok_or("invalid_output")
                            })
                    };
                    hisyocode_core::dlog::kv(
                        "composer.next_sentence",
                        &[
                            ("thread", &thread),
                            ("provider", session_list::runtime_name(&agent)),
                            ("turn", &index.to_string()),
                            ("elapsed_ms", &started.elapsed().as_millis().to_string()),
                            (
                                "result",
                                result.as_ref().map_or_else(|error| *error, |_| "ok"),
                            ),
                        ],
                    );
                    result.ok()
                })
                .await;
            let _ = this.update(cx, |root, cx| {
                if !root
                    .next_sentence
                    .candidate
                    .as_ref()
                    .is_some_and(|candidate| candidate.started == started)
                {
                    return;
                }
                if let Some(text) = result
                    .filter(|_| started.elapsed() < TIMEOUT && root.prediction_candidate_current())
                {
                    root.next_sentence.candidate.as_mut().unwrap().state = State::Ready(text);
                } else {
                    root.dismiss_next_sentence();
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn prediction_candidate_current(&self) -> bool {
        let Some(candidate) = self.next_sentence.candidate.as_ref() else {
            return false;
        };
        if candidate.draft_revision != self.composer.draft_revision
            || !self.composer.draft.is_empty()
            || !self.composer.attachments.is_empty()
            || self.composer.reply.is_some()
            || self.is_composing()
            || self.queue_editing.is_some()
            || self.composer_secret()
            || self.composer_answers_question()
        {
            return false;
        }
        self.prediction_thread().is_some_and(|(summary, key)| {
            !self.thread_send_pending(&key)
                && self
                    .next_sentence
                    .observed
                    .as_ref()
                    .is_some_and(|(owner, turn)| {
                        owner == &key
                            && summary.turns.last().is_some_and(|latest| {
                                latest.status == TurnStatus::Completed
                                    && turn.as_ref() == Some(&(latest.index, TurnStatus::Completed))
                            })
                    })
        })
    }

    pub(super) fn has_next_sentence_candidate(&self) -> bool {
        self.next_sentence.candidate.is_some()
    }

    pub(super) fn dismiss_next_sentence(&mut self) -> bool {
        self.next_sentence.candidate.take().is_some()
    }

    pub(super) fn next_sentence_text(&self) -> Option<&str> {
        let State::Ready(text) = &self.next_sentence.candidate.as_ref()?.state else {
            return None;
        };
        self.prediction_candidate_current().then_some(text)
    }

    pub(super) fn accept_next_sentence(&mut self) -> bool {
        let Some(text) = self.next_sentence_text().map(str::to_owned) else {
            return false;
        };
        self.dismiss_next_sentence();
        let len = text.len();
        self.commit_input(InputField::Composer, text, len);
        true
    }

    pub(super) fn render_next_sentence(&self, cx: &mut Context<Self>) -> Option<gpui::AnyElement> {
        let text = SharedString::from(self.next_sentence_text()?.to_owned());
        let theme = Theme::current();
        Some(
            div()
                .px(crate::theme::SP_4)
                .pb(crate::theme::SP_1)
                .child(
                    crate::ui::button_shell(
                        "next-sentence",
                        ButtonVariant::Secondary,
                        false,
                        true,
                        theme,
                    )
                    .debug_selector(|| "next-sentence".into())
                    .max_w_full()
                    .gap(crate::theme::SP_1)
                    .child(div().min_w_0().truncate().child(text))
                    .when(self.slash_keys_active(), |chip| {
                        chip.child(crate::ui::kbd_badge("Tab", theme))
                    })
                    .on_click(cx.listener(
                        |root, _: &ClickEvent, window, cx| {
                            if root.accept_next_sentence() {
                                root.ensure_focus(cx).focus(window);
                                root.notify_text_input(Some(InputField::Composer), cx);
                                cx.notify();
                            }
                        },
                    )),
                )
                .into_any(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ready(root: &mut RootView) {
        let row = root.list.selected_session().unwrap();
        let turn = row.turns.last().unwrap();
        root.next_sentence.observed =
            Some((ThreadKey::of(row), Some((turn.index, turn.status.clone()))));
        root.next_sentence.candidate = Some(Candidate {
            started: Instant::now(),
            draft_revision: root.composer.draft_revision,
            state: State::Ready("テストはどうなった？".into()),
        });
    }

    #[gpui::test]
    fn clicking_the_prediction_only_fills_the_composer(cx: &mut gpui::TestAppContext) {
        let (view, cx) = cx.add_window_view(|_, _| {
            let row = super::super::test_session("prediction-click", "会話", TurnStatus::Completed);
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root.focus = Focus::Composer;
            ready(&mut root);
            root
        });
        cx.simulate_resize(size(px(960.), px(720.)));
        cx.update(|window, cx| window.draw(cx).clear());
        let chip = cx.debug_bounds("next-sentence").unwrap();
        cx.simulate_click(chip.center(), gpui::Modifiers::default());
        view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "テストはどうなった？");
            assert!(root.queue.threads.is_empty());
            assert!(root.next_sentence_text().is_none());
        });
    }

    #[test]
    fn prediction_keys_edit_the_draft_and_discard_stale_results() {
        let row = super::super::test_session("prediction", "会話", TurnStatus::Completed);
        let mut root = RootView::with_sessions(vec![row]);
        root.list.select(0);
        root.focus = Focus::Composer;

        ready(&mut root);
        assert!(root.next_sentence_text().is_some());
        root.handle_key("tab").unwrap();
        assert_eq!(root.composer.draft, "テストはどうなった？");
        assert!(root.queue.threads.is_empty());

        root.composer.set_draft("");
        ready(&mut root);
        root.handle_key("escape").unwrap();
        assert!(root.next_sentence_text().is_none());
        assert!(root.composer.draft.is_empty());

        ready(&mut root);
        root.commit_input(InputField::Composer, "x".into(), 1);
        root.commit_input(InputField::Composer, String::new(), 0);
        assert!(!root.accept_next_sentence());

        ready(&mut root);
        root.list
            .selected_session_mut()
            .unwrap()
            .turns
            .last_mut()
            .unwrap()
            .status = TurnStatus::Running;
        assert!(!root.accept_next_sentence());
    }
}
