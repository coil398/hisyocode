//! Linear と Jira の課題を探して開き、そこから会話と作業場所を始める。OAuth の接続もここ。

use gpui::prelude::*;
use gpui::{div, rgb, AnyElement, ClickEvent, Context, Div, FontWeight};
use hisyocode_core::github::{worktree_branch_start, Comment, User};
use hisyocode_core::service_auth::{self, Service};
use hisyocode_core::tracker::{self, TrackerDetail, TrackerIssue};

use super::github_panel::{actions, body, browser, comments, icon_label_button, message, quiet_pill, relative_time_label};
use super::link_menu::LinkItem;
use super::right_panel::panel_scroll;
use super::{RootView, Theme};
use crate::{
    theme::{self, single_line},
    ui::{self, ButtonVariant, Icon},
};

#[derive(Default)]
pub(super) struct TrackerState {
    service: Service,
    connected: Option<bool>,
    /// サービスごとのクライアント登録の有無。描画で初めて見るときに一度だけ読む。
    has_client: std::cell::RefCell<std::collections::HashMap<String, bool>>,
    list: Option<Result<Vec<TrackerIssue>, String>>,
    detail: Option<Result<TrackerDetail, String>>,
    detail_key: Option<String>,
    loading: bool,
    connecting: bool,
    generation: u64,
    pub(super) submit: bool,
    refresh: bool,
}

impl TrackerState {
    fn reset(&mut self) {
        self.connected = None;
        self.list = None;
        self.detail = None;
        self.detail_key = None;
        self.generation += 1;
        self.loading = false;
    }
}

impl RootView {
    /// タブを開いている間の読み込み。接続の有無は開くたびに一度だけ確かめる。
    pub(super) fn sync_tracker(&mut self, cx: &mut Context<Self>) {
        let submit = std::mem::take(&mut self.github.tracker.submit);
        if self.panel_tab() != Some(super::right_panel::PanelTab::Tracker) {
            if self.github.tracker.connected.is_some() && !self.github.tracker.connecting {
                self.github.tracker.connected = None;
            }
            return;
        }
        let state = &mut self.github.tracker;
        if state.connected.is_none() {
            state.connected = Some(service_auth::connected(&state.service));
        }
        let refresh = std::mem::take(&mut state.refresh) || submit;
        if state.connected == Some(true) && !state.loading && (state.list.is_none() || refresh) {
            self.load_tracker(cx);
        }
    }

    fn load_tracker(&mut self, cx: &mut Context<Self>) {
        let search = self.github.draft("tracker-search").trim().to_owned();
        let service = self.github.tracker.service.clone();
        let state = &mut self.github.tracker;
        state.loading = true;
        let generation = state.generation;
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn({
                let service = service.clone();
                async move { tracker::list(&service, &search) }
            }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.github.tracker;
                if state.generation != generation {
                    return;
                }
                state.loading = false;
                if result.as_ref().is_err_and(|error| error == tracker::NEED_LOGIN) {
                    state.connected = Some(false);
                }
                state.list = Some(result);
                cx.notify();
            });
        })
        .detach();
    }

    fn open_tracker_issue(&mut self, key: String, cx: &mut Context<Self>) {
        let service = self.github.tracker.service.clone();
        let state = &mut self.github.tracker;
        state.detail_key = Some(key.clone());
        state.detail = None;
        let generation = state.generation;
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move { tracker::detail(&service, &key) }).await;
            let _ = view.update(cx, |root, cx| {
                let state = &mut root.github.tracker;
                if state.generation != generation {
                    return;
                }
                if result.as_ref().is_err_and(|error| error == tracker::NEED_LOGIN) {
                    state.connected = Some(false);
                }
                state.detail = Some(result);
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    /// 接続する。クライアントを入力済みならそれを保存してから許可画面を開く。
    pub(super) fn connect_service(&mut self, service: Service, cx: &mut Context<Self>) {
        let id = self.github.draft("svc-id").trim().to_owned();
        let secret = self.github.draft("svc-secret").trim().to_owned();
        if !id.is_empty() || !secret.is_empty() {
            if let Err(error) = service_auth::save_client(&service, &id, &secret) {
                self.last_error = Some(error);
                cx.notify();
                return;
            }
            self.github.tracker.has_client.borrow_mut().insert(service.key(), true);
        }
        hisyocode_core::oauth::reset_listen();
        self.github.tracker.connecting = true;
        cx.notify();
        let target = service.clone();
        cx.spawn(async move |view, cx| {
            let result = cx.background_executor().spawn(async move { service_auth::login(&target) }).await;
            let _ = view.update(cx, |root, cx| {
                root.github.tracker.connecting = false;
                match result {
                    Ok(()) => {
                        root.last_error = None;
                        root.github.drafts_remove("svc-id");
                        root.github.drafts_remove("svc-secret");
                        root.github.tracker.reset();
                        root.github.refresh_now = true;
                        root.fill.note("つながりました");
                    }
                    Err(error) if error == "やめました" => {}
                    Err(error) => root.last_error = Some(error),
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// クライアントの登録手順か、接続ボタン。
    pub(super) fn render_service_connect(&self, service: &Service, theme: Theme, cx: &mut Context<Self>) -> Div {
        let has_client = *self
            .github
            .tracker
            .has_client
            .borrow_mut()
            .entry(service.key())
            .or_insert_with(|| service_auth::client(service).is_some());
        let connecting = self.github.tracker.connecting;
        let target = service.clone();
        div()
            .flex()
            .flex_col()
            .gap(theme::SP_2)
            .p(theme::SP_3)
            .child(ui::section_heading(format!("{} につなぐ", service.label()), theme))
            .when(!has_client, |form| {
                form.children(service.guide().into_iter().enumerate().map(|(index, step)| {
                    div()
                        .text_size(theme::TEXT_XS)
                        .text_color(rgb(theme.fg[1]))
                        .whitespace_normal()
                        .child(format!("{}. {step}", index + 1))
                }))
                .child(self.draft_field("service-client-id-field", "svc-id", "クライアント ID", theme, cx))
                .child(self.draft_field("service-client-secret-field", "svc-secret", "クライアントシークレット", theme, cx))
            })
            .child(
                actions()
                    .child(
                        ui::compact_button(
                            "service-connect",
                            if connecting { "許可を待っています" } else { "つなぐ" },
                            ButtonVariant::Primary,
                            false,
                            !connecting,
                            theme,
                        )
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.connect_service(target.clone(), cx);
                        })),
                    )
                    .when(connecting, |bar| {
                        bar.child(
                            ui::compact_button("service-connect-cancel", "キャンセル", ButtonVariant::Ghost, false, true, theme)
                                .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                                    hisyocode_core::oauth::cancel_listen();
                                    cx.notify();
                                })),
                        )
                    }),
            )
    }

    fn start_tracker_thread(&mut self, detail: &TrackerDetail, worktree: bool, cx: &mut Context<Self>) {
        let project = match self.github.repo().map(|repo| repo.project.clone()) {
            Some(project) => project,
            None => match self.terminal_project() {
                Ok(project) => project,
                Err(error) => {
                    self.last_error = Some(error);
                    cx.notify();
                    return;
                }
            },
        };
        let issue = &detail.issue;
        let mut draft = format!("# {} {}\n\n{}", issue.key, issue.title, issue.url);
        if !detail.description.trim().is_empty() {
            draft.push_str("\n\n");
            draft.push_str(detail.description.trim());
        }
        if worktree {
            let branch = if detail.branch.is_empty() { issue.key.to_ascii_lowercase() } else { detail.branch.clone() };
            let start_project = project.clone();
            self.start_worktree_thread(project, move || worktree_branch_start(&start_project, &branch), draft, cx);
        } else {
            self.last_error = self.github_draft(&project, draft).err();
            cx.notify();
        }
    }

    pub(super) fn render_tracker_tab(&self, theme: Theme, cx: &mut Context<Self>) -> AnyElement {
        let state = &self.github.tracker;
        let services = ui::segment_control("tracker-services", theme);
        let connected = state.connected == Some(true);
        let current = state.service.clone();
        let mut panel = div().flex().flex_col().flex_1().min_h_0().min_w_0().text_size(theme::TEXT_SM).child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .gap(theme::SP_1)
                .px(theme::SP_3)
                .py(theme::SP_1_5)
                .flex_shrink_0()
                .border_b_1()
                .border_color(rgb(theme.line))
                .child(services.row([(Service::Linear, "Linear"), (Service::Jira, "Jira")].map(|(service, label)| {
                    services.item(label, label, current == service, true).on_click(cx.listener(
                        move |root, _: &ClickEvent, _, cx| {
                            if root.github.tracker.service != service {
                                root.github.tracker.service = service.clone();
                                root.github.tracker.reset();
                                root.github.drafts_remove("tracker-search");
                            }
                            cx.notify();
                        },
                    ))
                })))
                .child(
                    actions()
                        .when(connected, |bar| {
                            bar.child(
                                icon_label_button(
                                    "tracker-refresh",
                                    if state.loading { "更新中" } else { "更新" },
                                    Icon::RefreshCw,
                                    ButtonVariant::Ghost,
                                    None,
                                    theme,
                                )
                                .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                                    root.github.tracker.refresh = true;
                                    cx.notify();
                                })),
                            )
                            .child({
                                let service = current.clone();
                                ui::compact_button("tracker-disconnect", "切断", ButtonVariant::Ghost, false, true, theme)
                                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                        root.last_error = service_auth::disconnect(&service).err();
                                        root.github.tracker.reset();
                                        cx.notify();
                                    }))
                            })
                        }),
                ),
        );
        if state.connected.is_none() {
            return panel.into_any_element();
        }
        if !connected {
            return panel
                .child(panel_scroll("tracker-connect").child(self.render_service_connect(&current, theme, cx)))
                .into_any_element();
        }
        let mut scroll = panel_scroll("tracker-list").pt(theme::SP_3).pb(theme::SP_4);
        if let Some(key) = &state.detail_key {
            panel = panel.child(
                div().px(theme::SP_3).py(theme::SP_1_5).flex_shrink_0().border_b_1().border_color(rgb(theme.line)).child(
                    ui::icon_button("tracker-back", Icon::ArrowLeft, "一覧に戻る", ButtonVariant::Ghost, false, true, theme)
                        .on_click(cx.listener(|root, _: &ClickEvent, _, cx| {
                            root.github.tracker.detail_key = None;
                            root.github.tracker.detail = None;
                            cx.notify();
                        })),
                ),
            );
            scroll = match &state.detail {
                Some(Ok(detail)) => scroll.child(self.render_tracker_detail(detail, theme, cx)),
                Some(Err(error)) => scroll.child(message(error, theme).text_color(rgb(theme.danger))),
                None => scroll.child(message(&format!("{key} を読み込み中…"), theme)),
            };
        } else {
            panel = panel.child(
                div().px(theme::SP_3).py(theme::SP_2).flex_shrink_0().border_b_1().border_color(rgb(theme.line)).child(
                    self.draft_field("tracker-search-field", "tracker-search", "課題を検索", theme, cx),
                ),
            );
            scroll = match &state.list {
                Some(Ok(issues)) => scroll.child(self.render_tracker_list(issues, theme, cx)),
                Some(Err(error)) => scroll.child(message(error, theme).text_color(rgb(theme.danger))),
                None => scroll.child(message("読み込み中…", theme)),
            };
        }
        panel.child(scroll).into_any_element()
    }

    fn render_tracker_list(&self, issues: &[TrackerIssue], theme: Theme, cx: &mut Context<Self>) -> Div {
        div().w_full().max_w(gpui::px(960.)).flex().flex_col().when(!issues.is_empty(), |list| {
            list.child(
                div()
                    .w_full()
                    .flex()
                    .flex_col()
                    .rounded(theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .bg(rgb(theme.card))
                    .overflow_hidden()
                    .children(issues.iter().enumerate().map(|(index, issue)| {
                        let key = issue.key.clone();
                        let at = relative_time_label(&issue.updated_at, self.sidebar.now_ms);
                        div()
                            .id(("tracker-issue", index))
                            .flex()
                            .flex_col()
                            .gap(theme::SP_1_5)
                            .px(theme::SP_3)
                            .py(theme::SP_2_5)
                            .when(index > 0, |row| row.border_t_1().border_color(rgb(theme.line)))
                            .cursor_pointer()
                            .hover(|row| row.bg(rgb(theme.bg[2])))
                            .child(
                                div()
                                    .flex()
                                    .items_baseline()
                                    .gap(theme::SP_2)
                                    .child(
                                        div()
                                            .font_family(theme::font_mono())
                                            .text_size(theme::TEXT_XS)
                                            .text_color(rgb(theme.fg[2]))
                                            .child(issue.key.clone()),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .text_size(theme::TEXT_SM)
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(theme.fg[0]))
                                            .whitespace_normal()
                                            .child(issue.title.clone()),
                                    )
                                    .when_some(at, |line, (label, _)| {
                                        line.child(
                                            div()
                                                .text_size(theme::TEXT_MICRO)
                                                .font_family(theme::font_mono())
                                                .text_color(rgb(theme.fg[2]))
                                                .child(label),
                                        )
                                    }),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .items_center()
                                    .gap(theme::SP_2)
                                    .child(quiet_pill(&issue.status, theme))
                                    .when_some(issue.assignee.clone(), |row, name| {
                                        row.child(div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])).child(name))
                                    }),
                            )
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.open_tracker_issue(key.clone(), cx);
                            }))
                    })),
            )
        })
    }

    fn render_tracker_detail(&self, detail: &TrackerDetail, theme: Theme, cx: &mut Context<Self>) -> Div {
        let issue = &detail.issue;
        let item = LinkItem::web(format!("{} {}", issue.key, issue.title), issue.url.clone());
        let thread = detail.clone();
        let worktree = thread.clone();
        let converted: Vec<Comment> = detail
            .comments
            .iter()
            .map(|comment| Comment {
                author: Some(User { login: comment.author.clone() }),
                body: comment.body.clone(),
                created_at: Some(comment.created_at.clone()),
                ..Default::default()
            })
            .collect();
        div()
            .w_full()
            .max_w(theme::CHAT_W)
            .flex()
            .flex_col()
            .gap(theme::SP_4)
            .pt(theme::SP_1)
            .pb(theme::SP_4)
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(theme::SP_2)
                    .child(quiet_pill(&issue.status, theme))
                    .child(
                        div()
                            .font_family(theme::font_mono())
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[2]))
                            .child(issue.key.clone()),
                    )
                    .when_some(issue.assignee.clone(), |row, name| {
                        row.child(div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])).child(name))
                    }),
            )
            .child(
                single_line(issue.title.clone())
                    .text_size(theme::TEXT_BASE)
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(theme.fg[0])),
            )
            .child(
                actions()
                    .child(
                        icon_label_button("tracker-thread", "この課題で新規スレッド", Icon::MessageSquare, ButtonVariant::Secondary, None, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.start_tracker_thread(&thread, false, cx);
                            })),
                    )
                    .child(
                        icon_label_button("tracker-worktree", "worktree で新規スレッド", Icon::GitBranch, ButtonVariant::Secondary, None, theme)
                            .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                root.start_tracker_thread(&worktree, true, cx);
                            })),
                    )
                    .child(browser(item, theme, cx)),
            )
            .children(body(&detail.description, theme, "tracker-description"))
            .child(comments("コメント", &converted.iter().collect::<Vec<_>>(), self.sidebar.now_ms, theme, None))
    }
}

