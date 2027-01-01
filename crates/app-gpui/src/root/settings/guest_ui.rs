use super::*;
use crate::ui::{self, ButtonVariant};
use gpui::ClipboardItem;
use hisyocode_core::remote::guest_links::{self, GuestLink, Lifetime, PendingGuestReply};

const SHARE: &str = "ゲストリンクを共有";
const READ_ONLY: &str = "閲覧のみ";
const REPLIES: &str = "確認してから返信を受け取る";

#[derive(Default)]
pub(in crate::root) struct GuestUi {
    pub(in crate::root) dialog: Option<ShareDialog>,
    pending: Vec<PendingGuestReply>,
    next_poll: Option<Instant>,
    pending_thread: Option<ThreadKey>,
    poll: Option<gpui::Task<()>>,
}

pub(in crate::root) struct ShareDialog {
    thread: ThreadKey,
    title: String,
    lifetime: Lifetime,
    allow_replies: bool,
    url: Option<String>,
    links: Vec<GuestLink>,
    error: Option<&'static str>,
}

impl RootView {
    pub(in crate::root) fn can_share_guest(&self, key: &ThreadKey) -> bool {
        self.list.index_of(key).is_some()
            && !self.list.is_opened_external(key)
            && !threads::is_deleted(self.sidebar.store.threads.get(key))
    }

    pub(in crate::root) fn open_guest_share(&mut self, key: &ThreadKey) -> Result<(), String> {
        if !self.can_share_guest(key) {
            return Err(self.label("この会話は共有できません").to_string());
        }
        let thread = self.provider_switch.store.resolve_anchor(key);
        let session = self
            .sidebar_session(&thread)
            .ok_or_else(|| self.guest_error("スレッドが見つかりません"))?;
        let links = guest_links::list(&self.worktree_home())
            .map_err(|error| self.guest_error(error))?;
        let title = self.presented_title(session).to_owned();
        self.thread_actions_open = false;
        self.guest.dialog = Some(ShareDialog {
            links: links
                .into_iter()
                .filter(|link| link.thread_id == thread.0)
                .collect(),
            thread,
            title,
            lifetime: Lifetime::Day,
            allow_replies: false,
            url: None,
            error: None,
        });
        Ok(())
    }

    fn guest_error(&self, error: &str) -> String {
        i18n::format_error(self.fill.prefs.language, error)
    }

    fn close_guest_share(&mut self) {
        self.guest.dialog = None;
        self.focus_composer();
    }

    fn create_guest_link(&mut self, origin: &str) -> Result<String, &'static str> {
        let home = self.worktree_home();
        let dialog = self.guest.dialog.as_mut().ok_or("未選択")?;
        let (link, token) = guest_links::issue(
            &home,
            &dialog.thread.0,
            Some(dialog.title.clone()),
            dialog.lifetime,
            dialog.allow_replies,
            hisyocode_core::sys::now_ms(),
        )?;
        let url = format!("{origin}/guest/#g={token}");
        dialog.links.push(link);
        dialog.url = Some(url.clone());
        Ok(url)
    }

    fn change_guest_link(&mut self, id: &str, allow: Option<bool>) -> Result<(), &'static str> {
        let home = self.worktree_home();
        let dialog = self.guest.dialog.as_mut().ok_or("未選択")?;
        let now = hisyocode_core::sys::now_ms();
        match allow {
            Some(allow) => guest_links::set_allow_replies(&home, id, allow, now)?,
            None => {
                guest_links::revoke(&home, id, now)?;
                if dialog.links.last().is_some_and(|link| link.id == id) {
                    dialog.url = None;
                }
            }
        }
        dialog.links = guest_links::list(&home)?
            .into_iter()
            .filter(|link| link.thread_id == dialog.thread.0)
            .collect();
        Ok(())
    }

    pub(in crate::root) fn poll_guest_replies(&mut self, now: Instant, cx: &mut Context<Self>) {
        let thread = self
            .displayed_key()
            .filter(|key| self.can_share_guest(key))
            .map(|key| self.provider_switch.store.resolve_anchor(&key));
        if thread != self.guest.pending_thread {
            self.guest.poll = None;
            self.guest.pending_thread = thread.clone();
            if !self.guest.pending.is_empty() {
                self.guest.pending.clear();
                cx.notify();
            }
        } else if self.guest.poll.is_some() || self.guest.next_poll.is_some_and(|next| now < next) {
            return;
        }
        self.guest.next_poll = Some(now + Duration::from_secs(2));
        if self.guest.dialog.is_some() {
            cx.notify();
        }
        let Some(thread) = thread else { return };
        let home = self.worktree_home();
        self.guest.poll = Some(cx.spawn(async move |root, cx| {
            let result = cx.background_executor().spawn(async move {
                let _span = hisyocode_core::dlog::slow("guest.replies");
                guest_links::list_pending_replies(&home, &thread.0)
            }).await;
            let _ = root.update(cx, |root, cx| {
                root.guest.poll = None;
                match result {
                    Ok(replies) if replies != root.guest.pending => {
                        root.guest.pending = replies;
                        cx.notify();
                    }
                    Ok(_) => {}
                    Err(error) => hisyocode_core::dlog::err("guest.replies", error),
                }
            });
        }));
    }

    fn decide_guest_reply(
        &mut self,
        reply: &PendingGuestReply,
        approve: bool,
    ) -> Result<(), String> {
        let key = self
            .queue_key()
            .filter(|key| self.can_share_guest(key))
            .ok_or_else(|| self.guest_error("未選択"))?;
        let anchor = self.provider_switch.store.resolve_anchor(&key);
        if anchor.0 != reply.thread_id {
            return Err(self.label("この会話の返信を開いてください").to_string());
        }
        let guest_label = self.label("ゲスト");
        let home = self.worktree_home();
        let mut updated_queue = None;
        let result = guest_links::decide_reply(
            &home,
            &anchor.0,
            &reply.id,
            approve,
            |pending| {
                if !approve {
                    if QueueStore::load(&home)?.has_guest_reply(&pending.id) {
                        return Err("この返信はすでに送信キューに入りました");
                    }
                    return Ok(());
                }
                let writer = self.state_writer.as_ref().ok_or("キューを保存できません")?;
                // Start with the author label so even text starting with '/' is a prompt.
                let author = if pending.author.is_empty() {
                    guest_label.to_owned()
                } else {
                    format!("{guest_label} ({})", pending.author)
                };
                let reply_id = pending.id.clone();
                let text = format!("{author}\n\n{}", pending.text);
                let (queue, ()) = writer.update_queue(move |queue| {
                    queue.enqueue_guest_reply(&reply_id, key, &text, hisyocode_core::sys::now_ms())
                })?;
                updated_queue = Some(queue);
                Ok(())
            },
        );
        if let Some(mut queue) = updated_queue {
            if result.is_ok() {
                let reply_id = reply.id.clone();
                if let Some(writer) = &self.state_writer {
                    match writer.update_queue(move |queue| {
                        queue.finish_guest_reply(&reply_id);
                        Ok(())
                    }) {
                        Ok((updated, ())) => queue = updated,
                        Err(error) => hisyocode_core::dlog::err("guest.reply.receipt_cleanup", error),
                    }
                }
                queue.finish_guest_reply(&reply.id);
            }
            self.queue = queue;
        }
        if let Err(error) = result {
            hisyocode_core::dlog::kv("guest.reply.decide_failed", &[("reply", &reply.id), ("error", error)]);
            return Err(self.guest_error(error));
        }
        hisyocode_core::dlog::kv(
            "guest.reply.decide",
            &[
                ("reply", &reply.id),
                ("status", if approve { "approved" } else { "rejected" }),
            ],
        );
        // A read started before the decision can still contain this reply.
        self.guest.poll = None;
        self.guest.pending.retain(|pending| pending.id != reply.id);
        Ok(())
    }

    pub(in crate::root) fn render_guest_replies(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let displayed = self
            .displayed_key()
            .map(|key| self.provider_switch.store.resolve_anchor(&key));
        let visible = displayed.is_some() && displayed == self.guest.pending_thread;
        div().when(visible, |area| {
            area.flex()
                .flex_col()
                .gap(crate::theme::SP_2)
                .children(self.guest.pending.iter().map(|reply| {
                    let approve = reply.clone();
                    let reject = reply.clone();
                    let author = if reply.author.is_empty() {
                        self.label("ゲスト")
                    } else {
                        reply.author.as_str()
                    };
                    ui::popover_surface(theme)
                        .p(crate::theme::SP_3)
                        .flex()
                        .flex_col()
                        .gap(crate::theme::SP_2)
                        .child(div().child(self.label("ゲストからの返信")))
                        .child(div().text_size(crate::theme::TEXT_SM).child(format!(
                            "{author} · {} {}",
                            hisyocode_core::sys::local_date(reply.created_at_ms),
                            hisyocode_core::sys::local_clock(reply.created_at_ms),
                        )))
                        .child(div().whitespace_normal().child(reply.text.clone()))
                        .child(
                            div()
                                .flex()
                                .gap(crate::theme::SP_2)
                                .child(
                                    ui::compact_button(
                                        SharedString::from(format!("guest-approve-{}", reply.id)),
                                        self.label("会話に送る"),
                                        ButtonVariant::Primary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "guest-approve".into())
                                    .on_click(cx.listener(
                                        move |root, _: &ClickEvent, _, cx| {
                                            root.last_error =
                                                root.decide_guest_reply(&approve, true).err();
                                            cx.notify();
                                        },
                                    )),
                                )
                                .child(
                                    ui::compact_button(
                                        SharedString::from(format!("guest-reject-{}", reply.id)),
                                        self.label("却下"),
                                        ButtonVariant::Secondary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "guest-reject".into())
                                    .on_click(cx.listener(
                                        move |root, _: &ClickEvent, _, cx| {
                                            root.last_error =
                                                root.decide_guest_reply(&reject, false).err();
                                            cx.notify();
                                        },
                                    )),
                                ),
                        )
                }))
        })
    }

    pub(in crate::root) fn render_guest_dialog(
        &self,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Option<impl IntoElement> {
        let dialog = self.guest.dialog.as_ref()?;
        let origin = self.settings.guest_share_origin();
        let expires = ui::segment_control("guest-lifetime", theme);
        let replies = ui::segment_control("guest-reply-mode", theme);
        let now = hisyocode_core::sys::now_ms();
        Some(
            div()
                .id("guest-dialog")
                .absolute()
                .inset_0()
                .flex()
                .items_center()
                .justify_center()
                .child(
                    ui::scrim("guest-scrim", theme)
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(
                            gpui::MouseButton::Left,
                            cx.listener(|root, _, _, cx| {
                                root.close_guest_share();
                                cx.notify();
                            }),
                        ),
                )
                .child(
                    ui::modal_surface(theme)
                        .id("guest-dialog-body")
                        .w(crate::theme::SHEET_W)
                        .max_w_full()
                        .max_h_full()
                        .overflow_y_scroll()
                        .occlude()
                        .p(crate::theme::SP_4)
                        .gap(crate::theme::SP_3)
                        .child(
                            div()
                                .text_size(crate::theme::TEXT_BASE)
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(self.label(SHARE)),
                        )
                        .child(div().child(dialog.title.clone()))
                        .child(div().child(self.label("有効期限")))
                        .child(
                            expires.row(
                                [
                                    (Lifetime::Hour, "guest-hour", "1 時間"),
                                    (Lifetime::Day, "guest-day", "24 時間"),
                                    (Lifetime::Week, "guest-week", "7 日間"),
                                ]
                                .map(|(lifetime, id, label)| {
                                    expires
                                        .item(
                                            id,
                                            self.label(label),
                                            lifetime == dialog.lifetime,
                                            true,
                                        )
                                        .on_click(cx.listener(
                                            move |root, _: &ClickEvent, _, cx| {
                                                if let Some(dialog) = &mut root.guest.dialog {
                                                    dialog.lifetime = lifetime;
                                                }
                                                cx.notify();
                                            },
                                        ))
                                }),
                            ),
                        )
                        .child(
                            replies.row(
                                [
                                    (false, "guest-readonly", READ_ONLY),
                                    (true, "guest-replies", REPLIES),
                                ]
                                .map(|(allow, id, label)| {
                                    replies
                                        .item(
                                            id,
                                            self.label(label),
                                            allow == dialog.allow_replies,
                                            true,
                                        )
                                        .on_click(cx.listener(
                                            move |root, _: &ClickEvent, _, cx| {
                                                if let Some(dialog) = &mut root.guest.dialog {
                                                    dialog.allow_replies = allow;
                                                }
                                                cx.notify();
                                            },
                                        ))
                                }),
                            ),
                        )
                        .when(origin.is_none(), |body| {
                            body.child(div().child(self.label(
                                "「スマホ・他の PC」で、ほかの端末からの接続を受け付けてください",
                            )))
                        })
                        .child(
                            ui::compact_button(
                                "guest-create",
                                self.label("リンクを作成してコピー"),
                                ButtonVariant::Primary,
                                false,
                                origin.is_some(),
                                theme,
                            )
                            .debug_selector(|| "guest-create".into())
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    let Some(origin) = &origin else { return };
                                    let error = match root.create_guest_link(origin) {
                                        Ok(url) => {
                                            cx.write_to_clipboard(ClipboardItem::new_string(url));
                                            None
                                        }
                                        Err(error) => Some(error),
                                    };
                                    if let Some(dialog) = &mut root.guest.dialog {
                                        dialog.error = error;
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                        .when_some(dialog.url.clone(), |body, url| {
                            let copy = url.clone();
                            let lan = url.starts_with("http://");
                            body.child(div().whitespace_normal().child(url)).when(lan, |body| {
                                body.child(
                                    div()
                                        .text_size(crate::theme::TEXT_SM)
                                        .text_color(rgb(theme.fg[1]))
                                        .child(self.label("同じネットワーク内で使えます")),
                                )
                            }).child(
                                ui::compact_button(
                                    "guest-copy",
                                    self.label("リンクをコピー"),
                                    ButtonVariant::Secondary,
                                    false,
                                    true,
                                    theme,
                                )
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                                }),
                            )
                        })
                        .when_some(dialog.error.clone(), |body, error| {
                            body.child(ui::error_banner_shell(theme).child(self.guest_error(error)))
                        })
                        .when(!dialog.links.is_empty(), |body| {
                            body.child(div().child(self.label("発行したリンク")))
                        })
                        .children(
                            dialog
                                .links
                                .iter()
                                .rev()
                                .map(|link| self.render_guest_link(link, now, theme, cx)),
                        )
                        .child(
                            ui::compact_button(
                                "guest-close",
                                self.label("閉じる"),
                                ButtonVariant::Ghost,
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(
                                |root, _: &ClickEvent, _, cx| {
                                    root.close_guest_share();
                                    cx.notify();
                                },
                            )),
                        ),
                ),
        )
    }

    fn render_guest_link(
        &self,
        link: &GuestLink,
        now: u64,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let id = link.id.clone();
        let revoke = id.clone();
        let allow = !link.allow_replies;
        let status = if link.revoked_at_ms.is_some() {
            "無効"
        } else if link.active(now) {
            "有効"
        } else {
            "期限切れ"
        };
        ui::popover_surface(theme)
            .p(crate::theme::SP_2)
            .flex()
            .flex_col()
            .gap(crate::theme::SP_2)
            .child(div().child(format!(
                "{} · {} · {} {}",
                self.label(status),
                self.label(if link.allow_replies {
                    REPLIES
                } else {
                    READ_ONLY
                }),
                hisyocode_core::sys::local_date(link.expires_at_ms),
                hisyocode_core::sys::local_clock(link.expires_at_ms),
            )))
            .when(link.active(now), |row| {
                row.child(
                    div()
                        .flex()
                        .gap(crate::theme::SP_2)
                        .child(
                            ui::compact_button(
                                SharedString::from(format!("guest-toggle-{id}")),
                                self.label(if allow {
                                    "返信を受け取る"
                                } else {
                                    "返信を受け取らない"
                                }),
                                ButtonVariant::Secondary,
                                false,
                                true,
                                theme,
                            )
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    let error = root.change_guest_link(&id, Some(allow)).err();
                                    if let Some(dialog) = &mut root.guest.dialog {
                                        dialog.error = error;
                                    }
                                    cx.notify();
                                },
                            )),
                        )
                        .child(
                            ui::compact_button(
                                SharedString::from(format!("guest-revoke-{revoke}")),
                                self.label("リンクを無効にする"),
                                ButtonVariant::Secondary,
                                false,
                                true,
                                theme,
                            )
                            .debug_selector(|| "guest-revoke".into())
                            .on_click(cx.listener(
                                move |root, _: &ClickEvent, _, cx| {
                                    let error = root.change_guest_link(&revoke, None).err();
                                    if let Some(dialog) = &mut root.guest.dialog {
                                        dialog.error = error;
                                    }
                                    cx.notify();
                                },
                            )),
                        ),
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hisyocode_core::{
        agent::{AgentEvent, FakeScript, ItemKind, StartParams, Supervisor},
        remote::guest_links::GuestReplyStatus,
    };

    fn draw(cx: &mut gpui::VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear());
    }

    fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
        let center = cx
            .debug_bounds(selector)
            .unwrap_or_else(|| panic!("missing {selector}"))
            .center();
        cx.simulate_click(center, gpui::Modifiers::default());
        draw(cx);
    }

    #[gpui::test]
    fn guest_share_ui_copies_and_revokes_current_conversation_link(cx: &mut gpui::TestAppContext) {
        let home = tempfile::tempdir().unwrap();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![super::super::tests::session(
                "share",
                "Shared conversation",
                TurnStatus::Completed,
            )]);
            root.set_worktree_test_home(home.path());
            root.settings = Settings::with_pairing_file(home.path().join("pairing"));
            root.settings
                .start_on("127.0.0.1:0", Supervisor::new(vec![]))
                .unwrap();
            root.settings.lan = true;
            assert!(root.settings.guest_share_origin().is_some());
            root.list.select(0);
            root
        });
        cx.simulate_resize(gpui::size(px(1100.), px(900.)));
        draw(cx);
        click(cx, "thread-actions");
        click(cx, "thread.shareGuest");
        click(cx, "guest-create");
        let token = view.read_with(cx, |root, cx| {
            let dialog = root.guest.dialog.as_ref().unwrap();
            let url = dialog.url.as_deref().unwrap();
            assert_eq!(
                cx.read_from_clipboard()
                    .and_then(|item| item.text())
                    .as_deref(),
                Some(url)
            );
            let (origin, token) = url.split_once("/guest/#g=").unwrap();
            assert_eq!(Some(origin), root.settings.guest_share_origin().as_deref());
            token.to_owned()
        });
        let (cookie, session, _) = guest_links::open_browser(home.path(), &token, None, hisyocode_core::sys::now_ms).unwrap();
        let (link, _) = guest_links::browser_view(home.path(), &cookie, &session, hisyocode_core::sys::now_ms).unwrap();
        assert_eq!(
            link.thread_id,
            view.read_with(cx, |root, _| root.selected_key().unwrap().0)
        );
        assert!(!link.allow_replies);
        assert_eq!(link.expires_at_ms - link.created_at_ms, 86_400_000);
        click(cx, "guest-revoke");
        assert!(guest_links::open_browser(home.path(), &token, None, hisyocode_core::sys::now_ms).is_err());
        assert!(view.read_with(cx, |root, _| root
            .guest
            .dialog
            .as_ref()
            .unwrap()
            .url
            .is_none()));
    }

    #[gpui::test]
    fn guest_reply_cards_require_host_click_and_only_send_approved_reply(
        cx: &mut gpui::TestAppContext,
    ) {
        let home = tempfile::tempdir().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut script = FakeScript::new("guest-test-native");
            script.provider_id = Some("codex".into());
            let mut root = RootView::with_sessions(vec![super::super::tests::session(
                "h-guest-test",
                "Shared conversation",
                TurnStatus::Completed,
            )]);
            root.live = LivePanel::fake(script);
            let supervisor = root.live.supervisor_handle().unwrap();
            supervisor
                .resume_owned(
                    &ProviderId("codex".into()),
                    StartParams {
                        project: None,
                        side_session: false,
                        account_profile: None,
                        cwd: home.path().to_owned(),
                        additional_folders: Vec::new(),
                        model: None,
                        permission_mode: hisyocode_core::session::PermissionMode::Supervised,
                        initial_prompt: None,
                        resume_native_id: Some("guest-test-native".into()),
                        fork_from_native_id: None,
                        service_tier: None,
                        effort: None,
                        location: Location::Native,
                    },
                    ThreadId("h-guest-test".into()),
                    0,
                )
                .unwrap();
            supervisor.subscribe(std::sync::Arc::new(move |event| {
                if let AgentEvent::Item {
                    kind: ItemKind::UserMessage,
                    text,
                    ..
                } = &event.event
                {
                    let _ = tx.send(text.clone());
                }
            }));
            root.set_worktree_test_home(home.path());
            root.start_state_writer(home.path().to_owned());
            root.list.select(0);
            root.composer.set_draft("Host draft");
            root
        });
        let key = view.read_with(cx, |root, _| root.selected_key().unwrap());
        let now = hisyocode_core::sys::now_ms();
        let (_, token) =
            guest_links::issue(home.path(), &key.0, None, Lifetime::Hour, true, now).unwrap();
        let (cookie, session, _) =
            guest_links::open_browser(home.path(), &token, None, || now).unwrap();
        let send_reply = |text| {
            guest_links::submit_reply(home.path(), &cookie, &session, "Taylor", text, || now).unwrap()
        };
        send_reply("Reject me");
        let refresh = |cx: &mut gpui::VisualTestContext, seconds| {
            view.update(cx, |root, cx| {
                root.poll_guest_replies(Instant::now() + Duration::from_secs(seconds), cx);
            });
            cx.run_until_parked();
            draw(cx);
        };
        cx.simulate_resize(gpui::size(px(1100.), px(1200.)));
        refresh(cx, 0);
        assert!(rx.try_recv().is_err());
        click(cx, "guest-reject");
        assert!(rx.try_recv().is_err());
        assert!(view.read_with(cx, |root, _| root.queue.list(&key).is_empty()));

        let reply = send_reply("/reply as prompt");
        refresh(cx, 3);
        assert!(rx.try_recv().is_err());
        let queue_path = hisyocode_core::queue::queue_path(home.path());
        std::fs::create_dir(&queue_path).unwrap();
        click(cx, "guest-approve");
        view.read_with(cx, |root, _| {
            assert!(root.last_error.is_some());
            assert!(root.queue.list(&key).is_empty());
        });
        assert_eq!(guest_links::list_pending_replies(home.path(), &key.0).unwrap(), vec![reply.clone()]);
        assert!(rx.try_recv().is_err());
        std::fs::remove_dir(&queue_path).unwrap();

        let rpc_key = ThreadKey("codex/other-thread".into());
        let (_, rpc_item) = QueueStore::update(home.path(), |queue| {
            queue.enqueue(rpc_key.clone(), "RPC item", now)
        }).unwrap();
        click(cx, "guest-approve");
        let queue = QueueStore::load(home.path()).unwrap();
        assert_eq!(queue.list(&key).len(), 1);
        assert_eq!(queue.list(&rpc_key), vec![rpc_item.clone()]);
        assert!(!queue.has_guest_reply(&reply.id));
        let (_, late_rpc_item) = QueueStore::update(home.path(), |queue| {
            queue.enqueue(key.clone(), "RPC item after guest approval", now)
        }).unwrap();
        view.update(cx, |root, _| {
            assert_eq!(root.queue.list(&rpc_key), vec![rpc_item]);
            assert!(root.last_error.is_none());
            assert_eq!(root.composer.draft, "Host draft");
            assert_eq!(root.queue.list(&key).len(), 1);
            root.flush_queue();
        });
        let delivered = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(delivered.ends_with("(Taylor)\n\n/reply as prompt"));
        assert!(rx.try_recv().is_err());
        assert_eq!(QueueStore::load(home.path()).unwrap().list(&key), vec![late_rpc_item.clone()]);
        view.read_with(cx, |root, _| assert_eq!(root.queue.list(&key), vec![late_rpc_item]));
        let (_, replies) = guest_links::browser_view(home.path(), &cookie, &session, || now).unwrap();
        assert_eq!(
            replies.iter().map(|reply| reply.status).collect::<Vec<_>>(),
            [GuestReplyStatus::Rejected, GuestReplyStatus::Approved]
        );
    }
}
