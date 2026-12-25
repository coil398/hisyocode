use super::*;

fn link_state(state: &str) -> hisyocode_core::git::prlink::PrState {
    use hisyocode_core::git::prlink::PrState;
    match state.to_ascii_lowercase().as_str() {
        "merged" => PrState::Merged,
        "closed" => PrState::Closed,
        _ => PrState::Open,
    }
}

pub(super) fn pull_thread_draft(repo: &Repository, detail: &github::PullDetail) -> String {
    let pr = &detail.pull;
    let reference = pull_reference(repo, pr.number);
    let kind = if repo.host == GitHost::GitLab { "MR" } else { "PR" };
    let mut body = detail.body.trim().chars();
    let mut excerpt: String = body.by_ref().take(1200).collect();
    if body.next().is_some() {
        excerpt.push('…');
    }
    format!("{kind} {reference} {}\n{}\nブランチ: {}\n\n{excerpt}", pr.title, pr.url, pr.head_ref_name)
}

pub(super) fn pull_link(pr: &Pull) -> hisyocode_core::git::prlink::PrLink {
    hisyocode_core::git::prlink::PrLink {
        kind: hisyocode_core::git::prlink::LinkKind::Pr,
        number: pr.number,
        url: pr.url.clone(),
        title: Some(pr.title.clone()),
        state: link_state(&pr.state),
    }
}

pub(super) fn issue_link(issue: &github::IssueDetail, url: String) -> hisyocode_core::git::prlink::PrLink {
    hisyocode_core::git::prlink::PrLink {
        kind: hisyocode_core::git::prlink::LinkKind::Issue,
        number: issue.number,
        url,
        title: Some(issue.title.clone()),
        state: link_state(&issue.state),
    }
}

pub(super) fn host_service(repo: &Repository) -> Option<hisyocode_core::providers::service_auth::Service> {
    use hisyocode_core::providers::service_auth::Service;
    match repo.host {
        GitHost::Bitbucket => Some(Service::Bitbucket),
        GitHost::Gitea | GitHost::Forgejo => repo.slug.split('/').next().map(|host| Service::Gitea(host.to_owned())),
        _ => None,
    }
}

pub(super) fn pull_number_in_repo(repo: &Repository, url: &str) -> Option<u64> {
    let url = if url
        .get(..7)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("http://"))
    {
        &url[7..]
    } else if url
        .get(..8)
        .is_some_and(|scheme| scheme.eq_ignore_ascii_case("https://"))
    {
        &url[8..]
    } else {
        url
    };
    let repo_prefix = format!("{}/", repo.slug);
    let path = url
        .get(..repo_prefix.len())
        .filter(|prefix| prefix.eq_ignore_ascii_case(&repo_prefix))
        .map(|_| &url[repo_prefix.len()..])?;
    let path = match repo.host {
        GitHost::GitHub => path.strip_prefix("pull/")?,
        GitHost::GitLab => path.strip_prefix("-/merge_requests/")?,
        _ => return None,
    };
    let digits_len = path.bytes().take_while(u8::is_ascii_digit).count();
    if digits_len == 0
        || !path
            .get(digits_len..)
            .is_some_and(|rest| rest.is_empty() || matches!(rest.as_bytes()[0], b'/' | b'?' | b'#'))
    {
        return None;
    }
    let number = path.get(..digits_len)?.parse::<u64>().ok()?;
    (number > 0).then_some(number)
}

pub(super) fn pull_reference(repo: &Repository, number: u64) -> String {
    let prefix = if repo.host == GitHost::GitLab {
        '!'
    } else {
        '#'
    };
    format!("{prefix}{number}")
}

pub(super) fn pull_item(repo: &Repository, pr: &Pull) -> LinkItem {
    if repo.host == GitHost::GitLab {
        let reference = pull_reference(repo, pr.number);
        let mut item = LinkItem::web(format!("MR {reference} {}", pr.title), pr.url.clone());
        item.reference = Some(reference);
        item
    } else {
        let url = github_web_url(&pr.url, || {
            format!("https://{}/pull/{}", repo.slug, pr.number)
        });
        LinkItem::github("PR", pr.number, &pr.title, url)
    }
}

pub(super) fn list_surface(rows: Vec<AnyElement>, theme: Theme) -> Div {
    div()
        .w_full()
        .flex()
        .flex_col()
        .when(!rows.is_empty(), |list| {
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
                    .children(rows),
            )
        })
}

pub(super) fn cached_item_count(cached: Option<&Cached>) -> usize {
    match cached.and_then(|entry| entry.data.as_ref()) {
        Some(Data::Issues(items)) => items.len(),
        Some(Data::Pulls(items)) => items.len(),
        Some(Data::Runs(items)) => items.len(),
        Some(Data::Projects(items)) => items.len(),
        _ => 0,
    }
}

pub(super) fn issue_row(
    repo: &Repository,
    issue: &github::Issue,
    index: usize,
    now_ms: u64,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let number = issue.number;
    let selector = format!("github-issue-{}", issue.number);
    let closed = issue.state.eq_ignore_ascii_case("CLOSED");
    let at = relative_time_label(&issue.updated_at, now_ms);
    let mut meta = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(theme::SP_2)
        .gap_y(theme::SP_1)
        .child(
            div()
                .font_family(theme::font_mono())
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[2]))
                .child(format!("#{}", issue.number)),
        );
    if let Some(author) = user(issue.author.as_ref()) {
        meta = meta.child(
            div()
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[1]))
                .child(author.to_owned()),
        );
    }
    for label in &issue.labels {
        meta = meta.child(quiet_pill(&label.name, theme));
    }
    let item = LinkItem::github("Issue", issue.number, &issue.title, issue_url(repo, issue.number, &issue.url));
    let row = div()
        .id(("github-issue", issue.number))
        .debug_selector(move || selector.clone())
        .flex()
        .items_start()
        .gap(theme::SP_2_5)
        .px(theme::SP_3)
        .py(theme::SP_2_5)
        .when(index > 0, |row| {
            row.border_t_1().border_color(rgb(theme.line))
        })
        .cursor_pointer()
        .hover(|row| row.bg(rgb(theme.bg[2])))
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .mt(theme::SP_HALF)
                .flex()
                .items_center()
                .justify_center()
                .child(if closed {
                    ui::icon(Icon::Check, px(14.), theme.done).into_any_element()
                } else {
                    theme::dot(theme.success).into_any_element()
                }),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme::SP_1_5)
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .justify_between()
                        .gap(theme::SP_3)
                        .child(
                            div()
                                .text_size(theme::TEXT_SM)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.fg[0]))
                                .whitespace_normal()
                                .line_height(gpui::relative(1.4))
                                .flex_1()
                                .min_w_0()
                                .child(issue.title.clone()),
                        )
                        .when_some(at.clone(), |line, (label, tip)| {
                            line.child(
                                div()
                                    .id(("github-issue-time", issue.number))
                                    .text_size(theme::TEXT_MICRO)
                                    .font_family(theme::font_mono())
                                    .text_color(rgb(theme.fg[2]))
                                    .whitespace_nowrap()
                                    .flex_shrink_0()
                                    .tooltip(theme::tooltip(tip))
                                    .child(label),
                            )
                        }),
                )
                .child(meta),
        )
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.show_github_detail(Query::Issue(number), cx)
        }));
    with_link_actions(row, item, false, cx).into_any_element()
}

pub(super) fn run_row(
    repo: &Repository,
    run: &Run,
    root: &RootView,
    index: usize,
    now_ms: u64,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let selector = format!("github-run-{}", run.database_id);
    let at = relative_time_label(&run.created_at, now_ms);
    let item = LinkItem::github_run(&run.workflow_name, run_url(repo, run));
    let (_, state) = run_state(&run.status, &run.conclusion);
    let id = run.database_id;
    let (glyph, color, _) = check_style(state, theme);
    let mut meta = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(theme::SP_2)
        .gap_y(theme::SP_1);
    if !run.head_branch.is_empty() {
        meta = meta.child(branch_chip(&run.head_branch, theme));
    }
    if !run.event.is_empty() {
        meta = meta.child(
            div()
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[1]))
                .child(run.event.clone()),
        );
    }
    let row = div()
        .id(("github-run", run.database_id))
        .debug_selector(move || selector.clone())
        .flex()
        .items_start()
        .gap(theme::SP_2_5)
        .px(theme::SP_3)
        .py(theme::SP_2_5)
        .when(index > 0, |row| {
            row.border_t_1().border_color(rgb(theme.line))
        })
        .cursor_pointer()
        .hover(|row| row.bg(rgb(theme.bg[2])))
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .mt(theme::SP_HALF)
                .flex()
                .items_center()
                .justify_center()
                .child(check_glyph(glyph, color)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme::SP_1_5)
                .child(
                    div()
                        .flex()
                        .items_baseline()
                        .justify_between()
                        .gap(theme::SP_3)
                        .child(
                            div()
                                .text_size(theme::TEXT_SM)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(theme.fg[0]))
                                .whitespace_normal()
                                .line_height(gpui::relative(1.4))
                                .flex_1()
                                .min_w_0()
                                .child(run.workflow_name.clone()),
                        )
                        .when_some(at.clone(), |line, (label, tip)| {
                            line.child(
                                div()
                                    .id(("github-run-time", run.database_id))
                                    .text_size(theme::TEXT_MICRO)
                                    .font_family(theme::font_mono())
                                    .text_color(rgb(theme.fg[2]))
                                    .whitespace_nowrap()
                                    .tooltip(theme::tooltip(tip))
                                    .child(label),
                            )
                        }),
                )
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_x(theme::SP_2)
                        .gap_y(theme::SP_1)
                        .child(meta)
                        .child(run_summary(run, root, theme)),
                ),
        )
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.show_github_detail(Query::Run(id), cx)
        }));
    with_link_actions(row, item, false, cx).into_any_element()
}

pub(super) fn branch_chip(branch: &str, theme: Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(theme::SP_1)
        .px(theme::SP_1_5)
        .py(theme::SP_HALF)
        .rounded(theme::R_XS)
        .bg(rgb(theme.log))
        .border_1()
        .border_color(rgb(theme.line))
        .font_family(theme::font_mono())
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .child(ui::icon(Icon::GitBranch, px(14.), theme.fg[2]))
        .child(branch.to_owned())
}

fn github_web_url(url: &str, fallback: impl FnOnce() -> String) -> String {
    if url.is_empty() {
        fallback()
    } else {
        url.to_owned()
    }
}

pub(super) fn issue_url(repo: &Repository, number: u64, url: &str) -> String {
    github_web_url(url, || {
        let path = if repo.host == GitHost::GitLab {
            "-/issues"
        } else {
            "issues"
        };
        format!("https://{}/{path}/{number}", repo.slug)
    })
}

pub(super) fn run_url(repo: &Repository, run: &Run) -> String {
    github_web_url(&run.url, || {
        format!("https://{}/actions/runs/{}", repo.slug, run.database_id)
    })
}

pub(super) fn detail_link_heading(
    id: (&'static str, u64),
    selector: String,
    title: String,
    item: LinkItem,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> gpui::Stateful<Div> {
    let tip = item.text.clone();
    with_link_actions(
        div()
            .id(id)
            .debug_selector(move || selector.clone())
            .rounded(crate::theme::R_SM)
            .px_1()
            .py(theme::SP_HALF)
            .cursor_pointer()
            .hover(|row| row.bg(rgb(theme.bg[2])))
            .tooltip(crate::theme::tooltip(tip))
            .child(
                div()
                    .text_size(theme::TEXT_XL)
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(theme.fg[0]))
                    .whitespace_normal()
                    .line_height(gpui::relative(1.35))
                    .child(title),
            ),
        item,
        false,
        cx,
    )
}

pub(super) fn pull_row(
    repo: &Repository,
    pr: &Pull,
    pinned: bool,
    index: usize,
    now_ms: u64,
    theme: Theme,
    cx: &mut Context<RootView>,
) -> AnyElement {
    let counts = pr.check_counts();
    let number = pr.number;
    let at = relative_time_label(&pr.updated_at, now_ms);
    let item = pull_item(repo, pr);
    let selector = format!("github-pr-{}", pr.number);
    let mut title = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(theme::SP_2)
        .gap_y(theme::SP_1)
        .flex_1()
        .min_w_0()
        .child(
            div()
                .text_size(theme::TEXT_SM)
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.fg[0]))
                .whitespace_normal()
                .line_height(gpui::relative(1.4))
                .child(pr.title.clone()),
        );
    if pr.is_draft {
        title = title.child(quiet_pill("ドラフト", theme));
    }
    if pinned {
        title = title.child(quiet_pill("現在のブランチ", theme));
    }
    if pr.auto_merge_waiting() {
        title = title.child(quiet_pill("自動マージ設定中", theme));
    }
    let mut meta = div()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x(theme::SP_2)
        .gap_y(theme::SP_1)
        .child(
            div()
                .font_family(theme::font_mono())
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[2]))
                .child(format!("#{}", pr.number)),
        );
    if !pr.head_ref_name.is_empty() {
        meta = meta.child(branch_chip(&pr.head_ref_name, theme));
    }
    if let Some(author) = user(pr.author.as_ref()) {
        meta = meta.child(
            div()
                .text_size(theme::TEXT_XS)
                .text_color(rgb(theme.fg[1]))
                .child(author.to_owned()),
        );
    }
    if pr.additions > 0 || pr.deletions > 0 {
        meta = meta.child(
            div()
                .flex()
                .items_center()
                .gap(theme::SP_1)
                .font_family(theme::font_mono())
                .text_size(theme::TEXT_MICRO)
                .child(
                    div()
                        .text_color(rgb(theme.success))
                        .child(format!("+{}", pr.additions)),
                )
                .child(
                    div()
                        .text_color(rgb(theme.danger))
                        .child(format!("−{}", pr.deletions)),
                ),
        );
    }
    if let Some(badge) = review_badge(pr, theme) {
        meta = meta.child(badge);
    }
    let row = div()
        .id(("github-pr", pr.number))
        .debug_selector(move || selector.clone())
        .flex()
        .items_start()
        .gap(theme::SP_2_5)
        .px(theme::SP_3)
        .py(theme::SP_2_5)
        .when(index > 0, |row| {
            row.border_t_1().border_color(rgb(theme.line))
        })
        .cursor_pointer()
        .hover(|row| row.bg(rgb(theme.bg[2])))
        .child(
            div()
                .w(px(14.))
                .h(px(14.))
                .mt(theme::SP_HALF)
                .flex()
                .items_center()
                .justify_center()
                .child(theme::dot(if pr.is_draft {
                    theme.idle
                } else {
                    theme.success
                })),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(theme::SP_1_5)
                .child(
                    div()
                        .flex()
                        .items_start()
                        .justify_between()
                        .gap(theme::SP_3)
                        .child(title)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(theme::SP_2)
                                .flex_shrink_0()
                                .when(counts.total() > 0, |right| {
                                    right.child(check_counts_badge(
                                        ("github-pr-checks", pr.number),
                                        counts,
                                        theme,
                                    ))
                                })
                                .when_some(at.clone(), |right, (label, tip)| {
                                    right.child(
                                        div()
                                            .id(("github-pr-time", pr.number))
                                            .text_size(theme::TEXT_MICRO)
                                            .font_family(theme::font_mono())
                                            .text_color(rgb(theme.fg[2]))
                                            .whitespace_nowrap()
                                            .tooltip(theme::tooltip(tip))
                                            .child(label),
                                    )
                                }),
                        ),
                )
                .child(meta),
        )
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            root.show_github_detail(Query::Pull(number), cx)
        }));
    with_link_actions(row, item, false, cx).into_any_element()
}

pub(super) fn fix_checkbox(
    id: &'static str, index: usize, selected: bool, pull: PullKey,
    check: Option<CheckKey>, review: Option<String>, theme: Theme, cx: &mut Context<RootView>,
) -> gpui::Stateful<Div> {
    let selector = format!("{id}-{index}");
    ui::compact_button((id, index), if selected { "☑" } else { "☐" },
        ButtonVariant::Ghost, selected, true, theme)
        .debug_selector(move || selector.clone())
        .tooltip(theme::tooltip(if selected { "選択を外す" } else { "修正する項目に選ぶ" }))
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            cx.stop_propagation();
            root.github.fix_selection.entry(pull.clone()).or_default().toggle(check.clone(), review.clone());
            cx.notify();
        }))
}

pub(super) fn render_pull_side(
    detail: &github::PullDetail, host: &str, avatars: &HashMap<String, Avatar>,
    fix_key: PullKey, selection: Option<&FixSelection>, theme: Theme, cx: &mut Context<RootView>,
) -> Div {
    let pr = &detail.pull;
    let mut reviewed = Vec::new();
    let mut latest_logins = Vec::new();
    for review in &detail.latest_reviews {
        if let Some(author) = review.author.as_ref() {
            if !latest_logins.contains(&author.login) {
                latest_logins.push(author.login.clone());
            }
            let (label, color) = match review.state.as_str() {
                "APPROVED" => ("承認", theme.success),
                "CHANGES_REQUESTED" => ("変更を依頼", theme.danger),
                "COMMENTED" => ("コメント", theme.fg[2]),
                "DISMISSED" => ("取り下げ", theme.fg[2]),
                _ => ("", theme.fg[2]),
            };
            reviewed.push(div().flex().items_center().justify_between().gap(theme::SP_2)
                .child(div().flex().items_center().gap(theme::SP_2).min_w_0().child(avatar(&author.login, px(18.), avatars.get(&format!("{host}/{}", author.login)), theme))
                    .child(div().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])).child(author.login.clone())))
                .child(div().text_size(theme::TEXT_MICRO).text_color(rgb(color)).flex_shrink_0().child(label)));
        }
    }
    for request in &detail.review_requests {
        if !latest_logins.contains(&request.login) {
            reviewed.push(div().flex().items_center().justify_between().gap(theme::SP_2)
                .child(div().flex().items_center().gap(theme::SP_2).min_w_0().child(avatar(&request.login, px(18.), avatars.get(&format!("{host}/{}", request.login)), theme))
                    .child(div().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])).child(request.login.clone())))
                .child(div().text_size(theme::TEXT_MICRO).text_color(rgb(theme.warn)).flex_shrink_0().child("依頼中")));
        }
    }
    let checks = if pr.checks.is_empty() {
        div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("なし").into_any_element()
    } else {
        div().rounded(theme::R_MD).border_1().border_color(rgb(theme.line)).bg(rgb(theme.card)).overflow_hidden()
            .children(sorted_checks(&pr.checks).into_iter().enumerate().map(|(index, check)| {
                let (symbol, color, label) = check_style(check.state, theme);
                let row = div().flex().items_center().justify_between().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_2)
                    .when(index > 0, |row| row.border_t_1().border_color(rgb(theme.line)))
                    .child(div().flex().items_center().gap(theme::SP_2).min_w_0().child(check_glyph(symbol, color))
                        .child(div().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])).child(check.name.clone())))
                    .child(div().text_size(theme::TEXT_MICRO).text_color(rgb(color)).flex_shrink_0().child(label))
                    .when(check.state == CheckState::Failed, |row| {
                        let key = check_key(check);
                        let selected = selection.is_some_and(|selection| selection.checks.contains(&key));
                        row.child(fix_checkbox("github-check-select", index, selected, fix_key.clone(), Some(key), None, theme, cx))
                    });
                let url = check.url.clone();
                row.id(("github-check", index)).when(url.is_some(), |row| row.cursor_pointer().hover(|row| row.bg(rgb(theme.bg[2]))))
                    .on_click(move |_, _, _| { if let Some(url) = url.as_deref().and_then(hisyocode_core::session::thread_details::browser_url) { let _ = hisyocode_core::sys::open_url(&url); } })
            })).into_any_element()
    };
    let section_title = |title: &'static str| {
        div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child(title)
    };
    let section = |title: &'static str, content: AnyElement| {
        div().flex().flex_col().gap(theme::SP_2).child(section_title(title)).child(content)
    };
    div().w(px(220.)).flex_shrink_0().flex().flex_col().gap(theme::SP_3)
        .child(section("レビュー担当", if reviewed.is_empty() {
            div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("なし").into_any_element()
        } else {
            div().flex().flex_col().gap(theme::SP_2).children(reviewed).into_any_element()
        }))
        .child(div().flex().flex_col().gap(theme::SP_2).border_t_1().border_color(rgb(theme.line)).pt(theme::SP_3)
            .child(div().flex().items_center().justify_between().child(section_title("チェック"))
                .child(check_counts_badge(("github-pr-side-checks", pr.number), pr.check_counts(), theme)))
            .child(checks))
        .child(div().flex().flex_col().gap(theme::SP_2).border_t_1().border_color(rgb(theme.line)).pt(theme::SP_3)
            .child(section_title("ラベル"))
            .child(if detail.labels.is_empty() {
                div().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[2])).child("なし").into_any_element()
            } else {
                div().flex().flex_wrap().gap(theme::SP_1).children(detail.labels.iter().map(|label| quiet_pill(&label.name, theme))).into_any_element()
            }))
}

pub(super) fn check_counts_badge(
    id: impl Into<gpui::ElementId>,
    counts: github::CheckCounts,
    theme: Theme,
) -> gpui::Stateful<Div> {
    let text = check_counts_summary(counts);
    let (bg, border) = if counts.failed > 0 {
        (Theme::mix(theme.danger, theme.card, 10), theme.danger)
    } else if counts.pending > 0 {
        (Theme::mix(theme.warn, theme.card, 10), theme.warn)
    } else {
        (rgb(theme.log), theme.line)
    };
    let mut badge = div()
        .id(id)
        .rounded(theme::R_SM)
        .border_1()
        .border_color(rgb(border))
        .bg(bg)
        .px(theme::SP_1_5)
        .py(theme::SP_HALF)
        .flex()
        .items_center()
        .gap(theme::SP_1_5)
        .font_family(theme::font_mono())
        .text_size(theme::TEXT_MICRO)
        .when(!text.is_empty(), |badge| {
            badge.tooltip(theme::tooltip(text))
        });
    for (count, icon, color) in [
        (counts.passed, Some(Icon::Check), theme.success),
        (counts.failed, Some(Icon::X), theme.danger),
        (counts.pending, None, theme.warn),
        (
            if counts.passed + counts.failed + counts.pending == 0 {
                counts.skipped
            } else {
                0
            },
            None,
            theme.fg[2],
        ),
    ] {
        if count > 0 {
            badge = badge.child(
                div()
                    .flex()
                    .items_center()
                    .gap(theme::SP_1)
                    .text_color(rgb(color))
                    .when_some(icon, |part, icon| {
                        part.child(ui::icon(icon, px(14.), color))
                    })
                    .when(icon.is_none(), |part| part.child(theme::dot(color)))
                    .child(count.to_string()),
            );
        }
    }
    badge
}

pub(super) fn check_counts_summary(counts: github::CheckCounts) -> String {
    [
        (counts.passed, "成功"),
        (counts.failed, "失敗"),
        (counts.pending, "待機中"),
        (counts.skipped, "スキップ"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, label)| format!("{label} {count}"))
    .collect::<Vec<_>>()
    .join(" · ")
}

pub(super) fn pull_state_badge(pr: &Pull, theme: Theme) -> Div {
    let (label, color) = if pr.state == "MERGED" {
        ("マージ", theme.done)
    } else if pr.state == "CLOSED" {
        ("クローズ", theme.danger)
    } else if pr.is_draft {
        ("ドラフト", theme.idle)
    } else {
        ("オープン", theme.success)
    };
    state_badge(label, color, theme)
}

pub(super) fn check_style(state: CheckState, theme: Theme) -> (Option<Icon>, u32, &'static str) {
    match state {
        CheckState::Passed => (Some(Icon::Check), theme.success, "成功"),
        CheckState::Failed => (Some(Icon::X), theme.danger, "失敗"),
        CheckState::Pending => (None, theme.warn, "待機中"),
        CheckState::Skipped => (None, theme.fg[2], "スキップ"),
    }
}

fn sorted_checks(
    checks: &[hisyocode_core::git::pr_open::Check],
) -> Vec<&hisyocode_core::git::pr_open::Check> {
    let mut checks = checks.iter().collect::<Vec<_>>();
    checks.sort_by_key(|check| match check.state {
        CheckState::Failed => 0,
        CheckState::Pending => 1,
        CheckState::Passed => 2,
        CheckState::Skipped => 3,
    });
    checks
}

pub(super) fn state_badge(label: &str, color: u32, theme: Theme) -> Div {
    div()
        .px(theme::SP_1_5)
        .py(theme::SP_HALF)
        .rounded(theme::R_FULL)
        .bg(Theme::mix(color, theme.card, 12))
        .border_1()
        .border_color(rgb(color))
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[0]))
        .child(label.to_owned())
}

pub(in crate::root) fn quiet_pill(label: &str, theme: Theme) -> Div {
    div()
        .px(theme::SP_1_5)
        .py(theme::SP_HALF)
        .rounded(theme::R_FULL)
        .bg(rgb(theme.bg[2]))
        .border_1()
        .border_color(rgb(theme.line))
        .text_size(theme::TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .whitespace_nowrap()
        .child(label.to_owned())
}

pub(in crate::root) fn icon_label_button(
    id: &'static str,
    label: &str,
    icon: Icon,
    variant: ButtonVariant,
    tooltip: Option<&str>,
    theme: Theme,
) -> gpui::Stateful<Div> {
    ui::button_shell(id, variant, false, true, theme)
        .h(theme::CONTROL_SM_H)
        .px(theme::SP_2)
        .flex()
        .items_center()
        .gap(theme::SP_1_5)
        .child(ui::icon(icon, px(14.), theme.fg[1]))
        .child(single_line(label.to_owned()).text_size(theme::TEXT_XS))
        .when_some(tooltip, |button, tip| {
            button.tooltip(theme::tooltip(tip.to_owned()))
        })
}

pub(super) fn check_glyph(glyph: Option<Icon>, color: u32) -> Div {
    div()
        .size(px(14.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .child(glyph.map_or_else(
            || crate::theme::dot(color),
            |glyph| div().child(crate::ui::icon(glyph, px(14.), color)),
        ))
}

fn review_state(pr: &Pull) -> Option<&str> {
    match pr.review_decision.as_deref()? {
        "APPROVED" => Some("承認"),
        "CHANGES_REQUESTED" => Some("修正依頼"),
        "REVIEW_REQUIRED" => Some("レビュー依頼"),
        _ => None,
    }
}

pub(super) fn review_badge(pr: &Pull, theme: Theme) -> Option<Div> {
    let label = review_state(pr)?;
    let (icon, color) = match pr.review_decision.as_deref()? {
        "APPROVED" => (Some(Icon::Check), theme.success),
        "CHANGES_REQUESTED" => (Some(Icon::CircleAlert), theme.danger),
        "REVIEW_REQUIRED" => (None, theme.warn),
        _ => return None,
    };
    Some(
        div()
            .flex()
            .items_center()
            .gap(theme::SP_1)
            .px(theme::SP_1_5)
            .py(theme::SP_HALF)
            .rounded(theme::R_FULL)
            .bg(Theme::mix(color, theme.card, 12))
            .border_1()
            .border_color(rgb(color))
            .text_size(theme::TEXT_MICRO)
            .text_color(rgb(theme.fg[0]))
            .when_some(icon, |badge, icon| {
                badge.child(ui::icon(icon, px(14.), color))
            })
            .when(icon.is_none(), |badge| badge.child(theme::dot(color)))
            .child(label.to_owned()),
    )
}

pub(super) fn run_state(status: &str, conclusion: &str) -> (&'static str, CheckState) {
    match status {
        "completed" => match conclusion {
            "success" => ("成功", CheckState::Passed),
            "failure" => ("失敗", CheckState::Failed),
            "timed_out" => ("タイムアウト", CheckState::Failed),
            "cancelled" => ("キャンセル", CheckState::Skipped),
            "skipped" => ("スキップ", CheckState::Skipped),
            "" => ("完了", CheckState::Skipped),
            _ => ("完了", CheckState::Skipped),
        },
        "in_progress" => ("実行中", CheckState::Pending),
        "queued" | "pending" | "waiting" | "requested" => ("待機中", CheckState::Pending),
        _ => ("", CheckState::Pending),
    }
}

pub(super) fn run_summary(run: &Run, root: &RootView, theme: Theme) -> Div {
    let (label, state) = run_state(&run.status, &run.conclusion);
    let (symbol, color, _) = check_style(state, theme);
    if let Some(start) = run.started_at_ms().filter(|_| run.status == "in_progress") {
        return div()
            .flex()
            .items_center()
            .gap_1()
            .text_color(rgb(color))
            .child(check_glyph(symbol, color))
            .child(
                div()
                    .flex()
                    .items_center()
                    .child(format!("{label} · "))
                    .child(root.elapsed_label(start, super::super::live_duration::Format::Minutes)),
            );
    }
    let elapsed = run
        .elapsed_seconds(root.sidebar.now_ms)
        .filter(|&seconds| seconds > 0)
        .map(|seconds| match (seconds / 60, seconds % 60) {
            (0, seconds) => format!("{seconds}秒"),
            (minutes, 0) => format!("{minutes}分"),
            (minutes, seconds) => format!("{minutes}分{seconds}秒"),
        });
    let summary = Some(label)
        .filter(|label| !label.is_empty())
        .into_iter()
        .chain(elapsed.as_deref())
        .collect::<Vec<_>>()
        .join(" · ");
    div()
        .flex()
        .items_center()
        .gap(theme::SP_1)
        .text_color(rgb(color))
        .child(check_glyph(symbol, color))
        .when(!summary.is_empty(), |row| row.child(summary))
}

pub(super) fn user(author: Option<&github::User>) -> Option<&str> {
    author
        .map(|user| user.login.as_str())
        .filter(|login| !login.is_empty())
}

pub(super) fn time(iso: &str) -> String {
    iso.strip_suffix('Z').map_or_else(
        || iso.into(),
        |value| format!("{} UTC", value.replace('T', " ")),
    )
}

pub(in crate::root) fn relative_time_label(iso: &str, now_ms: u64) -> Option<(String, String)> {
    if iso.trim().is_empty() {
        return None;
    }
    let tooltip = time(iso);
    let label = github::timestamp_ms(iso).map_or_else(
        || tooltip.clone(),
        |ms| {
            hisyocode_core::session::relative_time(
                ms,
                if now_ms == 0 {
                    hisyocode_core::sys::now_ms()
                } else {
                    now_ms
                },
            )
        },
    );
    Some((label, tooltip))
}

pub(in crate::root) fn message(text: &str, theme: Theme) -> Div {
    div()
        .px_1()
        .py_1()
        .text_color(rgb(theme.fg[1]))
        .child(text.to_owned())
}

pub(in crate::root) fn actions() -> Div {
    div().flex().flex_wrap().gap_1()
}

pub(in crate::root) fn browser(item: LinkItem, theme: Theme, cx: &mut Context<RootView>) -> gpui::Stateful<Div> {
    let url = match &item.kind {
        super::super::link_menu::LinkKind::Web { url } => url.clone(),
        super::super::link_menu::LinkKind::File { .. } => String::new(),
    };
    let button = icon_label_button(
        "github-browser",
        "ブラウザで開く",
        Icon::ExternalLink,
        ButtonVariant::Ghost,
        (!url.is_empty()).then_some(url.as_str()),
        theme,
    )
    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
        root.last_error = if let Some(url) = hisyocode_core::session::thread_details::browser_url(&url) {
            hisyocode_core::sys::open_url(&url).err()
        } else {
            Some("GitHub の URL がありません".into())
        };
        cx.notify();
    }));
    with_link_actions(button, item, false, cx)
}

pub(in crate::root) fn body(text: &str, theme: Theme, id_prefix: &str) -> Option<Div> {
    markdown_body(text, theme, id_prefix).map(|content| {
        div().w_full().min_w_0().child(content)
    })
}
