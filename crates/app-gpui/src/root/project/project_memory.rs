use hisyocode_core::{
    agent_projects::memory::{self, Memory},
    sys::{local_clock, local_date},
    project::work_split::UuidString,
};

use super::*;
use crate::{theme, ui};

pub(in crate::root) const REMOVE_CONFIRM: &str = "projectMemory.remove";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Field {
    Title,
    Body,
}

struct Draft {
    id: Option<UuidString>,
    title: String,
    body: String,
}

#[derive(Clone, PartialEq, Eq)]
enum Target {
    Input(Field),
    Note(UuidString),
    Source(UuidString),
    Add,
    Close,
    Remove,
    Cancel,
    Save,
}

pub(in crate::root) struct Dialog {
    project: UuidString,
    notes: Memory,
    draft: Option<Draft>,
    target: Target,
    list_scroll: gpui::ScrollHandle,
    load_failed: bool,
    error: Option<&'static str>,
}

impl Dialog {
    pub(in crate::root) fn field(&self) -> Option<Field> {
        match self.target {
            Target::Input(field) => Some(field),
            _ => None,
        }
    }

    pub(in crate::root) fn focus_field(&mut self, field: Field) {
        self.target = Target::Input(field);
    }

    pub(in crate::root) fn text(&self, field: Field) -> &str {
        self.draft.as_ref().map_or("", |draft| match field {
            Field::Title => &draft.title,
            Field::Body => &draft.body,
        })
    }

    pub(in crate::root) fn set_text(&mut self, field: Field, text: String) {
        if let Some(draft) = &mut self.draft {
            match field {
                Field::Title => draft.title = text,
                Field::Body => draft.body = text,
            }
        }
    }
}

impl RootView {
    pub(in crate::root) fn open_project_memory(&mut self, project: UuidString) {
        self.sidebar_context = None;
        self.focus_composer();
        self.reset_project_memory_input();
        self.project_memory = Some(Dialog {
            project,
            notes: Memory::default(),
            draft: None,
            target: Target::Add,
            list_scroll: gpui::ScrollHandle::new(),
            load_failed: false,
            error: None,
        });
        self.reload_project_memory();
    }

    fn close_project_memory(&mut self) {
        self.reset_project_memory_input();
        self.project_memory = None;
        self.focus_composer();
    }

    pub(in crate::root) fn project_memory_request(&self) -> Option<(UuidString, u64)> {
        self.project_memory
            .as_ref()
            .map(|dialog| (dialog.project.clone(), self.project_memory_revision))
    }

    pub(in crate::root) fn apply_project_memory(
        &mut self,
        project: &UuidString,
        revision: u64,
        loaded: Result<Memory, String>,
    ) -> bool {
        let Some(dialog) = &mut self.project_memory else {
            return false;
        };
        if &dialog.project != project || self.project_memory_revision != revision {
            return false;
        }
        match loaded {
            Ok(notes) => {
                self.set_project_memory_count(project, notes.notes.len());
                let dialog = self.project_memory.as_mut().unwrap();
                // Deleting a note changes the count without advancing the revision.
                let changed = dialog.load_failed
                    || dialog.notes.revision != notes.revision
                    || dialog.notes.notes.len() != notes.notes.len();
                dialog.load_failed = false;
                dialog.notes = notes;
                changed
            }
            Err(error) => {
                let changed = !dialog.load_failed;
                if changed {
                    hisyocode_core::dlog::err("project_memory.load_ui", &error);
                }
                dialog.load_failed = true;
                changed
            }
        }
    }

    fn reload_project_memory(&mut self) {
        self.project_memory_revision += 1;
        if let Some((project, revision)) = self.project_memory_request() {
            let loaded = memory::load(&self.refresh_home(), &project);
            self.apply_project_memory(&project, revision, loaded);
        }
    }

    fn edit_project_memory_note(&mut self, id: Option<UuidString>) {
        self.reset_project_memory_input();
        let Some(dialog) = &mut self.project_memory else {
            return;
        };
        let (title, body) = if let Some(id) = &id {
            let Some(note) = dialog.notes.notes.iter().find(|note| &note.id == id) else {
                return;
            };
            (note.title.clone(), note.body.clone())
        } else {
            (String::new(), String::new())
        };
        dialog.draft = Some(Draft { id, title, body });
        dialog.focus_field(Field::Title);
        dialog.error = None;
    }

    fn close_project_memory_draft(&mut self) {
        self.reset_project_memory_input();
        if let Some(dialog) = &mut self.project_memory {
            dialog.target = dialog
                .draft
                .take()
                .and_then(|draft| draft.id)
                .map_or(Target::Add, Target::Note);
            dialog.error = None;
        }
    }

    fn dismiss_project_memory(&mut self) {
        if self
            .project_memory
            .as_ref()
            .is_some_and(|dialog| dialog.draft.is_some())
        {
            self.close_project_memory_draft();
        } else {
            self.close_project_memory();
        }
    }

    fn save_project_memory_note(&mut self) {
        let Some(dialog) = &self.project_memory else {
            return;
        };
        let Some(draft) = &dialog.draft else { return };
        match memory::save(
            &self.refresh_home(),
            &dialog.project,
            draft.id.clone(),
            draft.title.clone(),
            draft.body.clone(),
            None,
        ) {
            Ok(_) => {
                self.close_project_memory_draft();
                self.reload_project_memory();
            }
            Err(error) => self.project_memory_error(
                "project_memory.save_ui",
                &error,
                "記憶を保存できませんでした",
            ),
        }
    }

    fn project_memory_error(&mut self, event: &str, error: &str, message: &'static str) {
        hisyocode_core::dlog::err(event, error);
        if let Some(dialog) = &mut self.project_memory {
            dialog.error = Some(match error {
                "記憶が見つかりません" => "記憶が見つかりません",
                "プロジェクトが見つかりません" => "プロジェクトが見つかりません",
                "見出しを入力してください" => "見出しを入力してください",
                _ => message,
            });
        }
    }

    fn request_project_memory_remove(&mut self) {
        self.pending_confirm = Some(PendingConfirm {
            command: REMOVE_CONFIRM.into(),
            title: self.label("記憶を削除").into(),
            detail: self.label("選んだ記憶を削除します。").into(),
            thread_keys: Vec::new(),
        });
    }

    pub(in crate::root) fn confirm_project_memory_remove(&mut self) -> Result<(), String> {
        let Some(dialog) = &self.project_memory else {
            return Ok(());
        };
        let Some(id) = dialog.draft.as_ref().and_then(|draft| draft.id.as_ref()) else {
            return Ok(());
        };
        match memory::delete(&self.refresh_home(), &dialog.project, id) {
            Ok(()) => {
                self.close_project_memory_draft();
                self.reload_project_memory();
            }
            Err(error) => self.project_memory_error(
                "project_memory.remove_ui",
                &error,
                "記憶を削除できませんでした",
            ),
        }
        Ok(())
    }

    fn project_memory_source(&self, note: &memory::Note) -> Option<(ThreadKey, &str)> {
        let key = self.thread_anchor(note.source.as_ref()?);
        if threads::is_deleted(self.sidebar.store.threads.get(&key)) {
            return None;
        }
        Some((
            key.clone(),
            self.presented_title(self.sidebar_session(&key)?),
        ))
    }

    fn activate_project_memory_target(&mut self, target: Target) {
        match target {
            Target::Input(field) => {
                if let Some(dialog) = &mut self.project_memory {
                    dialog.focus_field(field);
                }
            }
            Target::Note(id) => self.edit_project_memory_note(Some(id)),
            Target::Source(id) => {
                let key = self
                    .project_memory
                    .as_ref()
                    .and_then(|dialog| dialog.notes.notes.iter().find(|note| note.id == id))
                    .and_then(|note| self.project_memory_source(note))
                    .map(|(key, _)| key);
                if let Some(key) = key {
                    self.close_project_memory();
                    self.project_editor = None;
                    self.select_key(&key);
                    self.show_conversation();
                }
            }
            Target::Add => self.edit_project_memory_note(None),
            Target::Close => self.close_project_memory(),
            Target::Remove => self.request_project_memory_remove(),
            Target::Cancel => self.close_project_memory_draft(),
            Target::Save => self.save_project_memory_note(),
        }
    }

    fn project_memory_tabs(&self, dialog: &Dialog) -> Vec<Target> {
        if let Some(draft) = &dialog.draft {
            let mut targets = vec![Target::Input(Field::Title), Target::Input(Field::Body)];
            targets.extend(draft.id.as_ref().map(|_| Target::Remove));
            targets.extend([Target::Cancel, Target::Save]);
            targets
        } else {
            let mut targets = Vec::new();
            for note in &dialog.notes.notes {
                targets.push(Target::Note(note.id.clone()));
                if self.project_memory_source(note).is_some() {
                    targets.push(Target::Source(note.id.clone()));
                }
            }
            targets.extend([Target::Close, Target::Add]);
            targets
        }
    }

    pub(in crate::root) fn project_memory_key(&mut self, stroke: &str) -> bool {
        let Some(dialog) = &self.project_memory else {
            return false;
        };
        match stroke {
            "escape" => self.dismiss_project_memory(),
            "tab" | "shift-tab" => {
                let targets = self.project_memory_tabs(dialog);
                let current = targets.iter().position(|target| *target == dialog.target);
                let index = match (current, stroke) {
                    (Some(index), "tab") => (index + 1) % targets.len(),
                    (Some(index), _) => (index + targets.len() - 1) % targets.len(),
                    (None, "tab") => 0,
                    (None, _) => targets.len() - 1,
                };
                let target = targets[index].clone();
                if let Target::Note(id) | Target::Source(id) = &target {
                    if let Some(row) = dialog.notes.notes.iter().position(|note| &note.id == id) {
                        dialog.list_scroll.scroll_to_item(row);
                    }
                }
                self.project_memory.as_mut().unwrap().target = target;
            }
            "enter" if dialog.field() == Some(Field::Title) => self.save_project_memory_note(),
            "enter" | "space" if dialog.field().is_none() => {
                self.activate_project_memory_target(dialog.target.clone());
            }
            _ => return false,
        }
        true
    }

    pub(in crate::root) fn render_project_memory(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<gpui::AnyElement> {
        let dialog = self.project_memory.as_ref()?;
        let theme = Theme::current();
        let viewport = window.viewport_size();
        let button = |id: &'static str, label, target: Target, cx: &mut Context<Self>| {
            let focused = self.keyboard_navigation && dialog.target == target;
            let variant = match target {
                Target::Add | Target::Save if !focused => ui::ButtonVariant::Primary,
                _ => ui::ButtonVariant::Secondary,
            };
            ui::compact_button(id, self.label(label), variant, focused, true, theme)
                .debug_selector(move || id.into())
                .on_click(cx.listener(move |root, _: &ClickEvent, window, cx| {
                    root.activate_project_memory_target(target.clone());
                    root.ensure_focus(cx).focus(window);
                    cx.notify();
                }))
        };
        let editing = dialog.draft.is_some();
        let content = if let Some(draft) = &dialog.draft {
            let input = |field, id: &'static str, label, cx: &mut Context<Self>| {
                let input = InputField::ProjectMemory(field);
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .flex_shrink_0()
                    .child(
                        div()
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .child(self.label(label)),
                    )
                    .child(
                        ui::input_shell(id, self.input_target() == Some(input), true, theme)
                            .debug_selector(move || id.into())
                            .px(theme::SP_2)
                            .py(theme::SP_1)
                            .child(input_field(
                                &self.text_input,
                                input,
                                dialog.text(field),
                                "",
                                cx,
                            )),
                    )
            };
            div()
                .flex()
                .flex_col()
                .gap_3()
                .child(input(Field::Title, "project-memory-title", "見出し", cx))
                .child(input(Field::Body, "project-memory-body", "本文", cx))
                .when_some(dialog.error, |form, error| {
                    form.child(ui::error_banner_shell(theme).child(self.label(error)))
                })
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .flex_shrink_0()
                        .when(draft.id.is_some(), |row| {
                            row.child(button("project-memory-remove", "削除", Target::Remove, cx))
                        })
                        .child(button(
                            "project-memory-cancel",
                            "キャンセル",
                            Target::Cancel,
                            cx,
                        ))
                        .child(button("project-memory-save", "保存", Target::Save, cx)),
                )
        } else {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .when(dialog.load_failed, |list| {
                    list.child(
                        ui::error_banner_shell(theme)
                            .child(self.label("記憶を読み込めませんでした")),
                    )
                })
                .when(
                    !dialog.load_failed && dialog.notes.notes.is_empty(),
                    |list| {
                        list.child(
                            ui::empty_message(
                                Some(self.label("記憶はまだありません").into()),
                                theme,
                            )
                            .id("project-memory-empty")
                            .debug_selector(|| "project-memory-empty".into()),
                        )
                    },
                )
                .child(
                    div()
                        .id("project-memory-rows")
                        .flex()
                        .flex_col()
                        .max_h(viewport.height * 0.60)
                        .overflow_y_scroll()
                        .track_scroll(&dialog.list_scroll)
                        .children(dialog.notes.notes.iter().map(|note| {
                            let id = note.id.clone();
                            let selector = format!("project-memory-note-{id}");
                            let updated = format!(
                                "{} {}",
                                local_date(note.updated_at),
                                &local_clock(note.updated_at)[..5]
                            );
                            let target = Target::Note(id.clone());
                            div()
                                .flex()
                                .flex_col()
                                .items_start()
                                .flex_shrink_0()
                                .child(
                                    ui::button_shell(
                                        SharedString::from(selector.clone()),
                                        ui::ButtonVariant::Ghost,
                                        self.keyboard_navigation && dialog.target == target,
                                        true,
                                        theme,
                                    )
                                    .w_full()
                                    .justify_between()
                                    .debug_selector(move || selector)
                                    .child(theme::single_line(note.title.clone()).min_w_0())
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .text_size(theme::TEXT_XS)
                                            .text_color(rgb(theme.fg[2]))
                                            .child(updated),
                                    )
                                    .on_click(cx.listener(
                                        move |root, _: &ClickEvent, window, cx| {
                                            root.activate_project_memory_target(target.clone());
                                            root.ensure_focus(cx).focus(window);
                                            cx.notify();
                                        },
                                    )),
                                )
                                .when_some(self.project_memory_source(note), |row, (_, title)| {
                                    let selector = format!("project-memory-source-{id}");
                                    let target = Target::Source(id);
                                    row.child(
                                        ui::compact_button(
                                            SharedString::from(selector.clone()),
                                            title.to_owned(),
                                            ui::ButtonVariant::Ghost,
                                            self.keyboard_navigation && dialog.target == target,
                                            true,
                                            theme,
                                        )
                                        .max_w_full()
                                        .debug_selector(move || selector)
                                        .on_click(
                                            cx.listener(move |root, _: &ClickEvent, window, cx| {
                                                root.activate_project_memory_target(target.clone());
                                                root.ensure_focus(cx).focus(window);
                                                cx.notify();
                                            }),
                                        ),
                                    )
                                })
                        })),
                )
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .flex_shrink_0()
                        .child(button("project-memory-close", "閉じる", Target::Close, cx))
                        .child(button("project-memory-add", "記憶を追加", Target::Add, cx)),
                )
        };
        Some(
            div()
                .id("project-memory-dialog")
                .absolute()
                .inset_0()
                .occlude()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ui::scrim("project-memory-scrim", theme)
                        .absolute()
                        .inset_0(),
                )
                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                    root.dismiss_project_memory();
                    cx.notify();
                }))
                .child(ui::surface_motion(
                    "project-memory-motion",
                    ui::modal_surface(theme)
                        .id(if editing {
                            "project-memory-form"
                        } else {
                            "project-memory-list"
                        })
                        .debug_selector(move || {
                            if editing {
                                "project-memory-form".into()
                            } else {
                                "project-memory-list".into()
                            }
                        })
                        .occlude()
                        .flex()
                        .flex_col()
                        .gap_3()
                        .w(theme::DIALOG_W)
                        .max_w(viewport.width * 0.94)
                        .max_h(viewport.height * 0.92)
                        .overflow_y_scroll()
                        .on_click(|_, _, cx| cx.stop_propagation())
                        .child(
                            div()
                                .flex_shrink_0()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(self.label("記憶")),
                        )
                        .child(content),
                    theme::MOTION_BASE,
                    theme::MOTION_SHIFT,
                ))
                .into_any_element(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::agent_projects;

    fn draw(cx: &mut gpui::VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    fn click(cx: &mut gpui::VisualTestContext, id: &'static str) {
        draw(cx);
        let bounds = cx
            .debug_bounds(id)
            .unwrap_or_else(|| panic!("missing {id}"));
        cx.simulate_mouse_move(bounds.center(), None, gpui::Modifiers::default());
        cx.simulate_click(bounds.center(), gpui::Modifiers::default());
    }

    #[gpui::test]
    fn project_memory_opens_from_editor_and_heading_and_saves_changes(
        cx: &mut gpui::TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(
            home.path(),
            "Release".into(),
            String::new(),
            String::new(),
            vec![],
        )
        .unwrap();
        let group = projects::Projects::group(&project).0;
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![]);
            root.refresh.home = Some(home.path().to_owned());
            root.apply_agent_projects(projects::Projects::load(home.path()));
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        click(cx, "project-create");
        draw(cx);
        assert!(cx.debug_bounds("project-memory-open").is_none());
        click(cx, "project-cancel");

        draw(cx);
        let heading = cx
            .debug_bounds(format!("section-{group}").leak())
            .unwrap()
            .center();
        cx.simulate_mouse_move(heading, None, gpui::Modifiers::default());
        click(cx, format!("project-edit-{}", project.id).leak());
        click(cx, "project-memory-open");
        draw(cx);
        assert!(cx.debug_bounds("project-memory-empty").is_some());
        click(cx, "project-memory-add");
        cx.simulate_input("First");
        cx.simulate_keystrokes("tab a enter b");
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |root, _| {
            let dialog = root.project_memory.as_ref().unwrap();
            assert!(dialog.draft.is_none());
        });
        click(cx, "project-memory-add");
        cx.simulate_input("First");
        cx.simulate_keystrokes("tab a enter b");
        click(cx, "project-memory-save");

        let stored = memory::load(home.path(), &project.id).unwrap();
        let [note] = stored.notes.as_slice() else {
            panic!("expected one saved memory")
        };
        assert_eq!((&*note.title, &*note.body), ("First", "a\nb"));
        let row: &str = format!("project-memory-note-{}", note.id).leak();
        cx.simulate_keystrokes("escape");
        view.read_with(cx, |root, _| {
            assert!(root.project_editor.is_some());
            assert!(root.project_memory.is_none());
        });
        click(cx, "project-cancel");

        draw(cx);
        let heading = cx
            .debug_bounds(format!("section-{group}").leak())
            .unwrap()
            .center();
        cx.simulate_mouse_down(
            heading,
            gpui::MouseButton::Right,
            gpui::Modifiers::default(),
        );
        click(cx, "project-memory-menu");
        click(cx, row);
        cx.simulate_keystrokes("tab cmd-a");
        cx.simulate_input("Updated");
        click(cx, "project-memory-save");
        let stored = memory::load(home.path(), &project.id).unwrap();
        assert_eq!(
            (&*stored.notes[0].title, &*stored.notes[0].body),
            ("First", "Updated")
        );

        click(cx, row);
        click(cx, "project-memory-remove");
        click(cx, "confirm-no");
        assert_eq!(
            memory::load(home.path(), &project.id).unwrap().notes.len(),
            1
        );
        click(cx, "project-memory-remove");
        click(cx, "confirm-yes");
        assert!(memory::load(home.path(), &project.id)
            .unwrap()
            .notes
            .is_empty());
        view.read_with(cx, |root, _| {
            assert!(root.project_memory.as_ref().unwrap().draft.is_none())
        });
    }

    #[gpui::test]
    fn project_memory_refresh_keeps_draft_and_reports_deleted_note(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let project = agent_projects::create(
            home.path(),
            "Release".into(),
            String::new(),
            String::new(),
            vec![],
        )
        .unwrap();
        let session =
            super::super::tests::session("memory-source", "Source", TurnStatus::Completed);
        let source = ThreadKey::of(&session);
        let current =
            super::super::tests::session("memory-current", "Current", TurnStatus::Completed);
        let save = |id, title: &str, body: &str| {
            memory::save(
                home.path(),
                &project.id,
                id,
                title.into(),
                body.into(),
                Some(source.clone()),
            )
            .unwrap()
        };
        let original = save(None, "Original", "Original body");
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![current, session]);
            root.list.select(0);
            root.refresh.home = Some(home.path().to_owned());
            root.apply_agent_projects(projects::Projects::load(home.path()));
            root.open_project_memory(project.id.clone());
            root
        });
        cx.simulate_resize(gpui::size(px(1200.), px(800.)));
        let row: &str = format!("project-memory-note-{original}").leak();
        click(cx, row);
        cx.simulate_keystrokes("tab cmd-a");
        cx.simulate_input("Keep my draft");

        save(Some(original.clone()), "Original", "AI edited this too");
        let new = save(None, "Another note", "Written by AI");
        cx.update(|_, app| view.update(app, |root, cx| root.refresh_frame(cx)));
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let dialog = root.project_memory.as_ref().unwrap();
            assert_eq!(dialog.notes.notes[0].id, new);
            assert_eq!(dialog.text(Field::Body), "Keep my draft");
        });
        click(cx, "project-memory-save");
        let stored = memory::load(home.path(), &project.id).unwrap();
        assert_eq!(stored.notes[0].body, "Keep my draft");
        assert_eq!(stored.notes[1].id, new);
        draw(cx);
        assert!(cx
            .debug_bounds(format!("project-memory-note-{new}").leak())
            .is_some());

        click(cx, row);
        memory::delete(home.path(), &project.id, &original).unwrap();
        click(cx, "project-memory-save");
        view.read_with(cx, |root, _| {
            let dialog = root.project_memory.as_ref().unwrap();
            assert_eq!(dialog.error, Some("記憶が見つかりません"));
            assert_eq!(dialog.text(Field::Body), "Keep my draft");
        });
        click(cx, "project-memory-cancel");
        click(cx, format!("project-memory-source-{new}").leak());
        view.read_with(cx, |root, _| {
            assert!(root.project_memory.is_none());
            assert_eq!(root.displayed_key().as_ref(), Some(&source));
        });
    }
}
