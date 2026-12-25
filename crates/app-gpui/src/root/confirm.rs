use super::*;

impl RootView {
    pub fn confirm_pending(&mut self) -> Result<(), String> {
        let Some(pending) = self.pending_confirm.take() else {
            return Err("確認するものがありません".into());
        };
        let worktree = self.pending_child_worktree.take();
        if pending.command == "thread.archive" {
            return self.archive_keys_now(&pending.thread_keys);
        }
        if pending.command == project_git::DISCARD_CONFIRM { return self.confirm_diff_discard(); }
        if pending.command == projects::REMOVE_CONFIRM { return self.confirm_project_remove(); }
        if pending.command == project_memory::REMOVE_CONFIRM { return self.confirm_project_memory_remove(); }
        if pending.command == "worktree.inspect" {
            return Ok(());
        }
        if pending.command == "worktree.remove" {
            let project = worktree.ok_or("worktree が見つかりません")?;
            let supervisor = self.live.supervisor_handle().ok_or("worktree を削除できません")?;
            return self.serial_command("worktree.remove", move || {
                if Self::child_worktree_in_use(&supervisor, &project) {
                    return Err("エージェントが作業中".into());
                }
                delegate::remove_child_worktree(&project)
            }, |root, result| {
                result?;
                root.fill.note("worktree を削除しました");
                Ok(())
            });
        }
        if pending.command == "action.trust" { return self.record_action_permission(true); }
        if pending.command == "resource.stop" { return self.confirm_resource_stop(); }
        if pending.command == "github.rerun" {
            return self.confirm_github_rerun();
        }
        if pending.command == github_panel::AUTO_MERGE_CONFIRM {
            return self.confirm_github_auto_merge();
        }
        if matches!(pending.command.as_str(), github_panel::STACK_REBASE_CONFIRM | github_panel::STACK_MERGE_CONFIRM) {
            return self.confirm_github_stack();
        }
        if pending.command == "github.merge" {
            return self.confirm_github_merge();
        }
        if pending.command == "thread.rollback" {
            let key = pending.thread_keys.first().ok_or("未選択")?;
            if self.displayed_key().as_ref() != Some(key) {
                self.select_key(key);
            }
            if self.displayed_key().as_ref() != Some(key) { return Err("スレッドが見つかりません".into()); }
            return self.rollback_thread();
        }
        if pending.command == "provider.account.delete" {
            self.focus = Focus::Settings;
            self.settings.focus_nav = true;
            return self.confirm_account_delete();
        }
        if pending.command == "storage.cleanup" {
            let plan = self.pending_storage_plan.take().ok_or("整理対象がありません")?;
            let home = self.term_base.clone().unwrap_or_else(hisyocode_core::sys::home_dir);
            return self.manual_command("storage.cleanup", move || {
                plan.execute(&home)
            }, |root, result| {
                root.storage_freed = Some(result.bytes);
                root.settings.data_generation = root.settings.data_generation.wrapping_add(1);
                root.fill.announce(format!("{} を整理しました", format_storage_bytes(result.bytes)));
                Ok(())
            });
        }
        if pending.command == "folder.remove" {
            self.sidebar.delete_many(&pending.thread_keys);
            return Ok(());
        }
        if let Some(value) = pending.command.strip_prefix("merge:") {
            let (method, expected_head) = value.split_once(':').ok_or_else(|| "マージ対象がありません".to_string())?;
            let project = self.pending_merge_project.take().ok_or("マージ対象がありません")?;
            let method = hisyocode_core::git::pr_open::MergeMethod::parse(method)?;
            let expected_head = expected_head.to_owned();
            let strip_ai = self.fill.prefs.strip_ai_coauthors;
            return self.manual_command("gh.pr.merge", move || {
                hisyocode_core::git::pr_open::merge_in(&project, method, &expected_head, strip_ai)
            }, Self::report_pr);
        }
        Err("確認するものがありません".into())
    }

    pub(crate) fn request_storage_cleanup(&mut self, plan: Arc<hisyocode_core::storage::CleanupPlan>) {
        if plan.items.is_empty() {
            self.fill.announce("整理するデータはありません");
            return;
        }
        let mut detail = plan.items.iter().map(|item| format!("{} · {}", item.label, format_storage_bytes(item.bytes))).collect::<Vec<_>>().join("\n");
        detail.push_str(&format!("\n\n合計 {} · {} 件", format_storage_bytes(plan.bytes), plan.items.len()));
        self.pending_confirm = Some(PendingConfirm {
            command: "storage.cleanup".into(),
            title: format!("{}のストレージを整理", plan.location_label()),
            detail,
            thread_keys: Vec::new(),
        });
        self.pending_storage_plan = Some(plan);
    }
}

fn confirm_is_destructive(command: &str) -> bool {
    matches!(command, "thread.rollback" | project_git::DISCARD_CONFIRM) || ["storage.cleanup", "delete", "remove", "drop", "stop", "purge"]
        .iter().any(|action| command.contains(action))
}

pub(super) fn confirm_ignores_enter(command: &str) -> bool {
    confirm_is_destructive(command) || matches!(command,
        github_panel::AUTO_MERGE_CONFIRM | github_panel::STACK_REBASE_CONFIRM | github_panel::STACK_MERGE_CONFIRM)
}

impl RootView {
    pub(super) fn render_confirm(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = Theme::current();
        if let Some(pending) = &self.pending_confirm {
            div()
                .id("confirm-dialog")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(crate::ui::scrim("confirm-scrim-motion", theme).absolute().inset_0()
                    .when(matches!(pending.command.as_str(), projects::REMOVE_CONFIRM | project_memory::REMOVE_CONFIRM | project_git::DISCARD_CONFIRM | "thread.archive" | github_panel::AUTO_MERGE_CONFIRM
                        | github_panel::STACK_REBASE_CONFIRM | github_panel::STACK_MERGE_CONFIRM), |scrim| scrim.occlude()))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    let _ = this.dispatch("palette.close");
                    cx.notify();
                }))
                .child(
                    crate::ui::surface_motion("confirm-dialog-motion", crate::ui::modal_surface(theme)
                        .id("confirm-dialog-body")
                        .w(crate::theme::SHEET_W)
                        .gap_2()
                        .rounded(crate::theme::R_LG)
                        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| cx.stop_propagation()))
                        .child(
                            div()
                                .text_size(crate::theme::TEXT_BASE)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(SharedString::from(pending.title.clone())),
                        )
                        .child(div().id(if pending.command == "storage.cleanup" { "storage-cleanup-detail" } else { "confirm-detail" })
                            .text_color(rgb(theme.fg[1]))
                            .when(matches!(pending.command.as_str(), "storage.cleanup" | "thread.archive" | github_panel::STACK_REBASE_CONFIRM | github_panel::STACK_MERGE_CONFIRM), |detail|
                                detail.max_h(px(280.)).overflow_y_scroll())
                            .child(SharedString::from(pending.detail.clone())))
                        .child({
                            let destructive = confirm_is_destructive(&pending.command);
                            let yes_variant = if destructive {
                                crate::ui::ButtonVariant::Danger
                            } else {
                                crate::ui::ButtonVariant::Primary
                            };
                            div()
                                .flex()
                                .justify_end()
                                .gap_2()
                                .mt_2()
                                .child(
                                    crate::ui::button_shell(
                                        "confirm-no",
                                        crate::ui::ButtonVariant::Secondary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "confirm-no".into())
                                    .child(i18n::ui_label(self.fill.prefs.language, match pending.command.as_str() {
                                        "action.trust" => "動かさない",
                                        "worktree.inspect" => "閉じる",
                                        _ => "キャンセル",
                                    }))
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        let _ = this.dispatch("palette.close");
                                        cx.notify();
                                    })),
                                )
                                .when(pending.command != "worktree.inspect", |row| row.child(
                                    crate::ui::button_shell(
                                        "confirm-yes",
                                        yes_variant,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "confirm-yes".into())
                                    .child(i18n::ui_label(self.fill.prefs.language, match pending.command.as_str() {
                                        "action.trust" => "許可する",
                                        "thread.rollback" => "巻き戻す",
                                        "thread.archive" => "アーカイブ",
                                        project_git::DISCARD_CONFIRM => "破棄",
                                        "worktree.remove" | "provider.account.delete" | projects::REMOVE_CONFIRM | project_memory::REMOVE_CONFIRM => "削除",
                                        github_panel::AUTO_MERGE_CONFIRM => "設定",
                                        _ => "実行",
                                    }))
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        let _ = this.dispatch("confirm");
                                        cx.notify();
                                    })),
                                ))
                        }), crate::theme::MOTION_BASE, crate::theme::MOTION_SHIFT),
                )
        } else {
            div().id("confirm-dialog-empty")
        }
    }
}
