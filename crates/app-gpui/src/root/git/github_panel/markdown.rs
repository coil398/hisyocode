use super::*;

pub(super) fn markdown_body(text: &str, theme: Theme, id_prefix: &str) -> Option<Div> {
    let visible = html_to_markdown(&strip_html_comments(text));
    if session_list::markdown_visible_text(&visible)
        .trim()
        .is_empty()
    {
        return None;
    }
    let doc = crate::transcript::markdown::parse(&visible);
    Some(
        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(theme::SP_2)
            .children(render_markdown_blocks(&doc.blocks, theme, id_prefix)),
    )
}

#[cfg(test)]
pub(super) fn visible_markdown(text: &str) -> String {
    session_list::markdown_visible_text(&html_to_markdown(&strip_html_comments(text)))
}

pub(super) fn html_to_markdown(source: &str) -> String {
    use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};

    let options = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_MATH;
    let mut html_blocks = Vec::new();
    let mut inline_html = Vec::new();
    let mut block_start = None;
    let mut block_depth = 0usize;

    for (event, range) in Parser::new_ext(source, options).into_offset_iter() {
        match event {
            Event::Start(Tag::HtmlBlock) => {
                if block_depth == 0 {
                    block_start = Some(range.start);
                }
                block_depth += 1;
            }
            Event::End(TagEnd::HtmlBlock) => {
                block_depth = block_depth.saturating_sub(1);
                if block_depth == 0 {
                    if let Some(start) = block_start.take() {
                        html_blocks.push(start..range.end);
                    }
                }
            }
            Event::InlineHtml(_) if block_depth == 0 => inline_html.push(range),
            _ => {}
        }
    }

    if html_blocks.is_empty() && inline_html.is_empty() {
        return source.to_owned();
    }

    let mut merged_blocks: Vec<std::ops::Range<usize>> = Vec::new();
    for range in html_blocks {
        if let Some(previous) = merged_blocks.last_mut() {
            if source[previous.end..range.start].trim().is_empty() {
                previous.end = range.end;
                continue;
            }
        }
        merged_blocks.push(range);
    }

    let mut replacements = Vec::new();
    for range in &merged_blocks {
        let html = &source[range.clone()];
        if let Ok(markdown) = htmd::convert(html) {
            replacements.push((range.clone(), format!("\n\n{}\n\n", markdown.trim())));
        }
    }
    for range in inline_html {
        if merged_blocks
            .iter()
            .any(|block| block.start <= range.start && range.end <= block.end)
        {
            continue;
        }
        replacements.push((range.clone(), inline_html_to_markdown(&source[range])));
    }
    replacements.sort_by_key(|(range, _)| range.start);

    let mut output = String::with_capacity(source.len());
    let mut cursor = 0;
    for (range, replacement) in replacements {
        if range.start < cursor {
            continue;
        }
        output.push_str(&source[cursor..range.start]);
        output.push_str(&replacement);
        cursor = range.end;
    }
    output.push_str(&source[cursor..]);
    output
}

fn inline_html_to_markdown(html: &str) -> String {
    let mut output = String::new();
    let mut rest = html;
    while let Some(open) = rest.find('<') {
        let Some(close_rel) = rest[open..].find('>') else {
            break;
        };
        let close = open + close_rel + 1;
        let tag = &rest[open..close];
        match html_tag_name(tag).as_deref() {
            Some("br") => output.push_str("  \n"),
            Some("img") => {
                if let Ok(markdown) = htmd::convert(tag) {
                    output.push_str(markdown.trim());
                }
            }
            _ => {}
        }
        rest = &rest[close..];
    }
    output
}

fn html_tag_name(tag: &str) -> Option<String> {
    let mut inner = tag.strip_prefix('<')?.strip_suffix('>')?.trim_start();
    if let Some(closing) = inner.strip_prefix('/') {
        inner = closing.trim_start();
    }
    let name: String = inner
        .chars()
        .take_while(|character| character.is_ascii_alphanumeric())
        .collect();
    (!name.is_empty()).then(|| name.to_ascii_lowercase())
}

fn strip_html_comments(text: &str) -> String {
    // GitHub templates can include instructions hidden inside HTML comments.
    let mut visible = String::new();
    let mut in_comment = false;
    let mut in_code = false;
    for mut line in text.split_inclusive('\n') {
        if in_code {
            visible.push_str(line);
            in_code = line.trim_end() != "```";
            continue;
        }
        if !in_comment && line.starts_with("```") {
            visible.push_str(line);
            in_code = true;
            continue;
        }
        loop {
            if in_comment {
                let Some((_, after)) = line.split_once("-->") else {
                    break;
                };
                in_comment = false;
                line = after;
            } else if let Some((before, after)) = line.split_once("<!--") {
                visible.push_str(before);
                in_comment = true;
                line = after;
            } else {
                visible.push_str(line);
                break;
            }
        }
    }
    visible
}

pub(super) fn line_highlights(
    line: &crate::transcript::markdown::Line,
    theme: Theme,
) -> Vec<(std::ops::Range<usize>, gpui::HighlightStyle)> {
    let boundary = |mut offset: usize| {
        offset = offset.min(line.text.len());
        while !line.text.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    };
    let mut boundaries = vec![0, line.text.len()];
    for (range, _) in &line.styles {
        boundaries.extend([boundary(range.start), boundary(range.end)]);
    }
    for (range, _) in &line.links {
        boundaries.extend([boundary(range.start), boundary(range.end)]);
    }
    boundaries.sort_unstable();
    boundaries.dedup();
    boundaries
        .windows(2)
        .filter_map(|pair| {
            let (start, end) = (pair[0], pair[1]);
            if start == end {
                return None;
            }
            let mut highlight = gpui::HighlightStyle::default();
            for (range, style) in &line.styles {
                if boundary(range.start) <= start && boundary(range.end) >= end {
                    if style.bold {
                        highlight.font_weight = Some(FontWeight::BOLD);
                    }
                    if style.italic {
                        highlight.font_style = Some(gpui::FontStyle::Italic);
                    }
                    if style.strike {
                        highlight.strikethrough = Some(gpui::StrikethroughStyle::default());
                    }
                    if style.code {
                        highlight.background_color = Some(rgb(theme.log).into());
                    }
                }
            }
            if line.links.iter().any(|(range, target)| {
                matches!(target, crate::transcript::link::Target::Web(url)
                    if hisyocode_core::session::thread_details::browser_url(url).is_some())
                    && boundary(range.start) <= start
                    && boundary(range.end) >= end
            }) {
                highlight.color = Some(rgb(theme.accent).into());
                highlight.underline = Some(gpui::UnderlineStyle { thickness: px(1.), ..Default::default() });
            }
            let styled = highlight.font_weight.is_some()
                || highlight.font_style.is_some()
                || highlight.strikethrough.is_some()
                || highlight.background_color.is_some()
                || highlight.color.is_some()
                || highlight.underline.is_some();
            styled.then_some((start..end, highlight))
        })
        .collect()
}

fn render_markdown_line(
    id: String,
    line: &crate::transcript::markdown::Line,
    theme: Theme,
) -> AnyElement {
    let clickable = line
        .links
        .iter()
        .filter_map(|(range, target)| match target {
            crate::transcript::link::Target::Web(url) => {
                hisyocode_core::session::thread_details::browser_url(url).map(|url| (range.clone(), url))
            }
            crate::transcript::link::Target::File { .. } => None,
        })
        .collect::<Vec<_>>();
    let text = gpui::StyledText::new(if line.text.is_empty() {
        " ".into()
    } else {
        line.text.clone()
    })
    .with_highlights(line_highlights(line, theme));
    if clickable.is_empty() {
        text.into_any_element()
    } else {
        let ranges = clickable.iter().map(|(range, _)| range.clone()).collect();
        let urls = clickable
            .into_iter()
            .map(|(_, url)| url)
            .collect::<Vec<_>>();
        InteractiveText::new(gpui::SharedString::from(id), text)
            .on_click(ranges, move |clicked, _, _| {
                if let Some(url) = urls.get(clicked) {
                    let _ = hisyocode_core::sys::open_url(url);
                }
            })
            .into_any_element()
    }
}

fn render_markdown_blocks(
    blocks: &[crate::transcript::markdown::Block],
    theme: Theme,
    prefix: &str,
) -> Vec<AnyElement> {
    use crate::transcript::markdown::Block;
    blocks
        .iter()
        .enumerate()
        .map(|(index, block)| {
            let id = format!("{prefix}-{index}");
            match block {
                Block::Text { heading, lines } => {
                    let (size, weight, color, margin) = match heading {
                        1 => (
                            theme::TEXT_XL,
                            FontWeight::SEMIBOLD,
                            theme.fg[0],
                            theme::SP_4,
                        ),
                        2 => (
                            theme::TEXT_LG,
                            FontWeight::SEMIBOLD,
                            theme.fg[0],
                            theme::SP_4,
                        ),
                        3.. => (
                            theme::TEXT_BASE,
                            FontWeight::SEMIBOLD,
                            theme.fg[0],
                            theme::SP_3,
                        ),
                        _ => (theme::TEXT_SM, FontWeight::NORMAL, theme.fg[0], theme::SP_1),
                    };
                    div()
                        .id(gpui::SharedString::from(id.clone()))
                        .flex()
                        .flex_col()
                        .gap(theme::SP_1)
                        .mt(margin)
                        .text_size(size)
                        .font_weight(weight)
                        .text_color(rgb(color))
                        .children(lines.iter().enumerate().map(|(line_index, line)| {
                            div()
                                .w_full()
                                .min_w_0()
                                .whitespace_normal()
                                .line_height(gpui::relative(1.65))
                                .child(render_markdown_line(
                                    format!("{id}-line-{line_index}"),
                                    line,
                                    theme,
                                ))
                        }))
                        .into_any_element()
                }
                Block::Quote(quote) => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .rounded(theme::R_SM)
                    .bg(rgb(theme.log))
                    .px(theme::SP_3)
                    .py(theme::SP_2)
                    .text_color(rgb(theme.fg[1]))
                    .flex()
                    .flex_col()
                    .gap(theme::SP_1)
                    .children(render_markdown_blocks(
                        quote,
                        theme,
                        &format!("{prefix}-quote-{index}"),
                    ))
                    .into_any_element(),
                Block::List(items) => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .flex()
                    .flex_col()
                    .gap(theme::SP_1)
                    .children(items.iter().enumerate().map(|(item_index, item)| {
                        let marker: AnyElement = match item.checked {
                            Some(true) => {
                                ui::icon(Icon::Check, px(14.), theme.success).into_any_element()
                            }
                            Some(false) => div()
                                .size(px(12.))
                                .rounded(theme::R_XS)
                                .border_1()
                                .border_color(rgb(theme.line))
                                .into_any_element(),
                            None if item
                                .marker
                                .chars()
                                .all(|ch| ch.is_ascii_digit() || ch == '.') =>
                            {
                                div()
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[2]))
                                    .child(item.marker.clone())
                                    .into_any_element()
                            }
                            None => theme::dot(theme.fg[2]).into_any_element(),
                        };
                        div()
                            .id(gpui::SharedString::from(format!("{id}-item-{item_index}")))
                            .flex()
                            .items_start()
                            .gap(theme::SP_2)
                            .child(
                                div()
                                    .flex_shrink_0()
                                    .mt(theme::SP_1)
                                    .h(gpui::Rems(theme::TEXT_SM.0 * 1.65))
                                    .flex()
                                    .items_center()
                                    .child(marker),
                            )
                            .child(div().flex_1().min_w_0().flex().flex_col().children(
                                render_markdown_blocks(
                                    &item.blocks,
                                    theme,
                                    &format!("{id}-item-{item_index}"),
                                ),
                            ))
                    }))
                    .into_any_element(),
                Block::Code {
                    language, lines, ..
                } => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .rounded(theme::R_MD)
                    .border_1()
                    .border_color(rgb(theme.line))
                    .bg(rgb(theme.log))
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .when_some(
                        language.as_ref().filter(|language| !language.is_empty()),
                        |code, language| {
                            code.child(
                                div()
                                    .h(theme::CODE_HEADER_H)
                                    .px(theme::SP_3)
                                    .border_b_1()
                                    .border_color(rgb(theme.line))
                                    .text_size(theme::TEXT_XS)
                                    .text_color(rgb(theme.fg[2]))
                                    .flex()
                                    .items_center()
                                    .child(language.clone()),
                            )
                        },
                    )
                    .child(
                        ui::HorizontalScroll::new(gpui::SharedString::from(format!("{id}-scroll")), theme).content(
                            div()
                                .flex()
                                .flex_col()
                                .whitespace_nowrap()
                                .font_family(theme::font_mono())
                                .text_size(theme::TEXT_XS)
                                .px(theme::SP_3)
                                .py(theme::SP_2)
                                .children(lines.iter().map(|line| {
                                    div().child(if line.text.is_empty() {
                                        " ".into()
                                    } else {
                                        line.text.clone()
                                    })
                                })),
                        ),
                    )
                    .into_any_element(),
                Block::Table {
                    align,
                    rows,
                    widths,
                    numeric,
                } => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .w_full()
                    .min_w_0()
                    .debug_selector(|| "github-markdown-table-scroll".into())
                    .child(
                        ui::HorizontalScroll::new(gpui::SharedString::from(format!("{id}-scroll")), theme).content(
                            div().flex().child(div()
                                .debug_selector(|| "github-markdown-table-grid".into())
                                .flex()
                                .flex_col()
                                .flex_shrink_0()
                                .rounded(theme::R_MD)
                                .overflow_hidden()
                                .border_1()
                                .border_color(rgb(theme.line))
                                .children(
                            rows.iter().enumerate().map(|(row_index, row)| {
                                div()
                                    .flex()
                                    .when(row_index == 0, |header| {
                                        header
                                            .bg(rgb(theme.bg[2]))
                                            .font_weight(FontWeight::SEMIBOLD)
                                    })
                                    .when(row_index > 0, |body| {
                                        body.border_t_1().border_color(rgb(theme.line))
                                    })
                                    .children(row.iter().enumerate().map(|(column, cell)| {
                                        let width = widths.get(column).copied().unwrap_or(80.);
                                        let selector = format!("{id}-cell-{row_index}-{column}");
                                        div()
                                            .debug_selector(move || selector.clone())
                                            .w(px(width))
                                            .flex_shrink_0()
                                            .px(theme::SP_3)
                                            .py(theme::SP_1)
                                            .flex()
                                            .items_center()
                                            .when(column + 1 < row.len(), |cell| {
                                                cell.border_r_1().border_color(rgb(theme.line))
                                            })
                                            .when(
                                                numeric.get(column).copied().unwrap_or(false)
                                                    || align.get(column)
                                                        == Some(&pulldown_cmark::Alignment::Right),
                                                |cell| cell.justify_end(),
                                            )
                                            .when(
                                                !numeric.get(column).copied().unwrap_or(false)
                                                    && align.get(column)
                                                        == Some(&pulldown_cmark::Alignment::Center),
                                                |cell| cell.justify_center(),
                                            )
                                            .when(
                                                numeric.get(column).copied().unwrap_or(false)
                                                    && row_index > 0,
                                                |cell| cell.font_family(theme::font_mono()),
                                            )
                                            .child(div().min_w_0().child(render_markdown_line(
                                                format!("{id}-cell-{row_index}-{column}"),
                                                cell,
                                                theme,
                                            )))
                                    }))
                            }),
                        )),
                        ),
                    )
                    .into_any_element(),
                Block::Rule => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .my(theme::SP_2)
                    .h(px(1.))
                    .bg(rgb(theme.line))
                    .into_any_element(),
                Block::Math { text, .. } => {
                    session_list::display_math(text, theme).into_any_element()
                }
                Block::Images(images) => div()
                    .id(gpui::SharedString::from(id.clone()))
                    .flex()
                    .flex_wrap()
                    .gap(theme::SP_2)
                    .children(images.iter().map(|image| {
                        div()
                            .text_size(theme::TEXT_XS)
                            .text_color(rgb(theme.fg[1]))
                            .child(image.label.clone())
                    }))
                    .into_any_element(),
            }
        })
        .collect()
}

pub(super) fn comment_heading(comment: &Comment) -> String {
    let path = comment.path.as_ref().map(|path| {
        comment
            .line
            .map_or_else(|| path.clone(), |line| format!("{path}:{line}"))
    });
    let at = comment
        .created_at
        .as_deref()
        .filter(|at| !at.is_empty())
        .map(time);
    user(comment.author.as_ref())
        .into_iter()
        .chain(path.as_deref())
        .chain(at.as_deref())
        .collect::<Vec<_>>()
        .join(" · ")
}

pub(in crate::root) fn comments(
    section: &str,
    comments: &[&Comment],
    now_ms: u64,
    theme: Theme,
    react: Option<&mut Context<RootView>>,
) -> Div {
    comments_with_avatars(section, comments, now_ms, theme, react, "", &HashMap::new())
}

pub(super) fn comments_with_avatars(
    section: &str,
    comments: &[&Comment],
    now_ms: u64,
    theme: Theme,
    mut react: Option<&mut Context<RootView>>,
    host: &str,
    avatars: &HashMap<String, Avatar>,
) -> Div {
    if comments.is_empty() {
        return crate::ui::empty_message(None, theme);
    }
    div()
        .flex()
        .flex_col()
        .gap(theme::SP_2)
        .pt(theme::SP_2)
        .child(activity_heading(section, comments.len(), theme))
        .children(comments.iter().enumerate().map(|(index, comment)| {
            comment_card(section, index, comment, host, avatars, now_ms, theme, None, react.as_deref_mut())
        }))
}

pub(super) fn render_activity(
    detail: &github::PullDetail,
    repo: &Repository,
    avatars: &HashMap<String, Avatar>,
    now_ms: u64,
    theme: Theme,
    reaction_menu: Option<&str>,
    selection: Option<&FixSelection>,
    cx: &mut Context<RootView>,
) -> Div {
    let items = activity(detail);
    let fix_key = (RepoKey::from(repo), detail.pull.number);
    let host = repo.slug.split_once('/').map_or("", |(host, _)| host);
    let kind = if repo.host == GitHost::GitLab { "MR" } else { "PR" };
    let mut comment_index = 0;
    div().flex().flex_col().gap(theme::SP_2).pt(theme::SP_2)
        .child(activity_heading("アクティビティ", items.len(), theme))
        .children(items.iter().enumerate().map(|(index, item)| match item {
            Activity::Created => {
                let author = detail.pull.author.as_ref();
                let time = relative_time_label(&detail.created_at, now_ms);
                let mut row = div().id("github-activity-created").debug_selector(|| "github-activity-created".into())
                    .flex().items_center().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_1_5)
                    .rounded(theme::R_MD).border_1().border_color(rgb(theme.line));
                if let Some(author) = author {
                    row = row.child(avatar(&author.login, px(16.), avatars.get(&format!("{host}/{}", author.login)), theme))
                        .child(div().text_size(theme::TEXT_XS).font_weight(FontWeight::MEDIUM).text_color(rgb(theme.fg[0])).child(author.login.clone()));
                }
                row = row.child(div().flex_1().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[1])).child(format!("がこの {kind} を作成しました")));
                row.when_some(time, |row, (label, tip)| row.child(div().id("github-activity-created-time")
                    .text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).text_color(rgb(theme.fg[2]))
                    .whitespace_nowrap().tooltip(theme::tooltip(tip)).child(label)))
            }
            Activity::Commit(commit) => {
                let time = relative_time_label(&commit.committed_date, now_ms);
                let author = commit.authors.first();
                let short_oid: String = commit.oid.chars().take(7).collect();
                let mut row = div().id(("github-activity-commit", index))
                    .flex().items_center().gap(theme::SP_2).px(theme::SP_3).py(theme::SP_1_5)
                    .rounded(theme::R_MD).border_1().border_color(rgb(theme.line))
                    .child(theme::dot(theme.fg[2]));
                if let Some(author) = author {
                    row = row.child(avatar(&author.login, px(16.), avatars.get(&format!("{host}/{}", author.login)), theme));
                }
                row = row.child(div().flex_1().min_w_0().text_size(theme::TEXT_XS).text_color(rgb(theme.fg[0])).overflow_hidden().text_ellipsis().child(commit.message_headline.clone()));
                row = row.child(div().flex().items_center().gap(theme::SP_2).flex_shrink_0()
                    .child(div().font_family(theme::font_mono()).text_size(theme::TEXT_MICRO).text_color(rgb(theme.fg[2])).child(short_oid)));
                row.when_some(time, |row, (label, tip)| row.child(div().id(("github-activity-commit-time", index)).text_size(theme::TEXT_MICRO)
                    .font_family(theme::font_mono()).text_color(rgb(theme.fg[2])).whitespace_nowrap()
                    .tooltip(theme::tooltip(tip)).child(label)))
            }
            Activity::Comment(comment, is_review) => {
                let current = comment_index;
                comment_index += 1;
                comment_card("アクティビティ", current, comment, host, avatars, now_ms, theme,
                    reaction_menu, (repo.host == GitHost::GitHub).then_some(&mut *cx))
                    .when(*is_review && !comment.body.trim().is_empty(), |card| {
                        let key = review_key(comment);
                        let selected = selection.is_some_and(|selection| selection.reviews.contains(&key));
                        card.child(div().flex().px(theme::SP_3).pb(theme::SP_2)
                            .child(fix_checkbox("github-review-select", current, selected, fix_key.clone(), None, Some(key), theme, cx)))
                    })
            }
        }))
}

fn activity_heading(title: &str, count: usize, theme: Theme) -> Div {
    div()
        .flex()
        .items_center()
        .gap(theme::SP_2)
        .child(div().text_size(theme::TEXT_LG).font_weight(FontWeight::SEMIBOLD).text_color(rgb(theme.fg[0])).child(title.to_owned()))
        .child(div().text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).text_color(rgb(theme.fg[2])).child(format!("{count} 件")))
}

fn comment_card(
    section: &str,
    index: usize,
    comment: &Comment,
    host: &str,
    avatars: &HashMap<String, Avatar>,
    now_ms: u64,
    theme: Theme,
    reaction_menu: Option<&str>,
    mut react: Option<&mut Context<RootView>>,
) -> gpui::Stateful<Div> {
    let author = user(comment.author.as_ref());
    let author_avatar = comment.author.as_ref().map(|author| avatar(&author.login, px(20.), avatars.get(&format!("{host}/{}", author.login)), theme));
    let at = comment.created_at.as_deref().and_then(|at| relative_time_label(at, now_ms));
    let path = comment.path.as_ref().map(|path| comment.line.map_or_else(|| path.clone(), |line| format!("{path}:{line}")));
    let has_header = author.is_some() || path.is_some() || at.is_some();
    let mut left = div().flex().flex_wrap().items_center().gap(theme::SP_2).min_w_0();
    if let Some(icon) = author_avatar { left = left.child(icon); }
    if let Some(author) = author {
        left = left.child(div().text_size(theme::TEXT_XS).font_weight(FontWeight::MEDIUM).text_color(rgb(theme.fg[0])).child(author.to_owned()));
    }
    if let Some(path) = path {
        left = left.child(div().rounded(theme::R_XS).bg(rgb(theme.log)).border_1().border_color(rgb(theme.line)).px(theme::SP_1).text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).text_color(rgb(theme.fg[1])).whitespace_nowrap().child(path));
    }
    let header = div()
        .flex().items_center().justify_between().gap(theme::SP_2).px(theme::SP_3).pt(theme::SP_2_5)
        .child(left)
        .when_some(at, |header, (time_label, tip)| header.child(
            div().id(gpui::SharedString::from(format!("github-comment-time-{section}-{index}")))
                .text_size(theme::TEXT_MICRO).font_family(theme::font_mono()).text_color(rgb(theme.fg[2]))
                .whitespace_nowrap().tooltip(theme::tooltip(tip)).child(time_label)
        ));
    div()
        .id(gpui::SharedString::from(format!("github-comment-{section}-{index}")))
        .flex().flex_col().rounded(theme::R_MD).border_1().border_color(rgb(theme.line)).bg(rgb(theme.card)).overflow_hidden()
        .when(has_header, |card| card.child(header))
        .when(!comment.body.trim().is_empty(), |card| card.child(
            div().px(theme::SP_3).pb(theme::SP_3).pt(theme::SP_1_5).children(markdown_body(
                &comment.body, theme, &format!("github-comment-body-{section}-{index}"),
            ))
        ))
        .when(comment.reaction_groups.iter().any(|group| group.users.total_count > 0) || (comment.reaction_id().is_some() && react.is_some()), |card| {
            let subject = comment.reaction_id().map(str::to_owned);
            let key = format!("{section}-{index}");
            let menu_open = reaction_menu == Some(key.as_str());
            let mut row = div().flex().items_center().gap(theme::SP_1).px(theme::SP_3).pb(theme::SP_2);
            for group in comment.reaction_groups.iter().filter(|group| group.users.total_count > 0) {
                let content = group.content.as_str();
                let reaction = github::Reaction::from_api(content);
                let emoji = reaction.map_or_else(|| match content {
                    "LAUGH" => "😄",
                    "ROCKET" => "🚀",
                    "THUMBS_DOWN" => "👎",
                    "CONFUSED" => "😕",
                    _ => "",
                }, github::Reaction::emoji);
                let id = format!("github-react-{section}-{index}-{content}");
                let pill = div().id(gpui::SharedString::from(id.clone()))
                    .flex().items_center().gap(theme::SP_1).rounded(theme::R_FULL)
                    .border_1().border_color(rgb(theme.line)).px(theme::SP_1_5)
                    .text_size(theme::TEXT_MICRO).text_color(rgb(theme.fg[1]))
                    .debug_selector(move || id.clone())
                    .child(emoji.to_owned()).child(group.users.total_count.to_string());
                row = if let (Some(reaction), Some(subject), Some(cx)) = (reaction, subject.as_ref(), react.as_deref_mut()) {
                    let subject = subject.clone();
                    row.child(pill.cursor_pointer().hover(|pill| pill.bg(rgb(theme.bg[2])))
                        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                            root.react_to(subject.clone(), reaction, cx);
                        })))
                } else {
                    row.child(pill)
                };
            }
            if let (Some(subject), Some(cx)) = (subject, react.as_deref_mut()) {
                let menu_button = ui::icon_button(
                    gpui::SharedString::from(format!("github-react-add-{section}-{index}")),
                    Icon::SmilePlus,
                    "リアクション",
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                ).debug_selector(|| format!("github-react-add-{section}-{index}"))
                    .relative()
                    .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                        let menu_key = key.clone();
                        root.github.reaction_menu = (root.github.reaction_menu.as_deref() != Some(menu_key.as_str())).then_some(menu_key);
                        cx.notify();
                    }));
                let menu_button = menu_button.when(menu_open, |button| button.child(ui::trigger_popover(
                    gpui::Corner::TopRight,
                    ui::popover_surface(theme).id(gpui::SharedString::from(format!("github-react-menu-{section}-{index}")))
                        .p(theme::SP_1).flex().items_center().gap(theme::SP_1)
                        .children(github::Reaction::ALL.into_iter().enumerate().map(|(n, reaction)| {
                            let subject = subject.clone();
                            let id = format!("github-react-menu-{section}-{index}-{n}");
                            let emoji = reaction.emoji();
                            div().id(gpui::SharedString::from(id.clone())).debug_selector(move || id.clone())
                                .cursor_pointer().rounded(theme::R_SM).px(theme::SP_1_5).py(theme::SP_1)
                                .text_size(theme::TEXT_SM).hover(|item| item.bg(rgb(theme.bg[2])))
                                .child(emoji.to_owned())
                                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                                    cx.stop_propagation();
                                    root.github.reaction_menu = None;
                                    root.react_to(subject.clone(), reaction, cx);
                                }))
                        })),
                    None,
                )));
                row = row.child(menu_button);
            }
            card.child(row)
        })
}
