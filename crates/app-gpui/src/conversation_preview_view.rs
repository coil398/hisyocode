use std::{collections::HashMap, fmt::Write, hash::Hash, sync::Arc};

use gpui::prelude::*;
use gpui::{
    div, img, px, ClickEvent, Context, Div, FontWeight, Image, ObjectFit, RenderImage, Window,
};
use hisyocode_core::{
    conversation_preview::{Kind, Preview, MAX_PREVIEWS},
    i18n::ui_label,
    threads::ThreadKey,
    ui_prefs::UiLanguage,
};
use htmd::node::Node;
use serde_json::{json, Value};

use super::RootView;
use crate::{
    theme::{self, Theme},
    ui::{self, ButtonVariant},
};

const MAX_NODES: usize = 512;
const MAX_DEPTH: usize = 24;
const MAX_ROWS: usize = 32;
const MAX_ACTIONS: usize = 8;
const MAX_MARKUP_OPENINGS: usize = 1024;

pub(super) fn hash_card_layout(previews: &[Preview], hasher: &mut impl std::hash::Hasher) {
    previews.len().min(MAX_PREVIEWS).hash(hasher);
    for preview in previews.iter().take(MAX_PREVIEWS) {
        (preview.kind, &preview.uri).hash(hasher);
    }
}

#[derive(Clone, PartialEq, Eq)]
struct Address {
    thread: ThreadKey,
    revision: u64,
    row: (u32, usize),
    index: usize,
}

pub(crate) struct Panel {
    address: Address,
    preview: Preview,
    model: Model,
    source: bool,
    pending: Option<usize>,
    added: Option<usize>,
    version: u64,
}

impl Panel {
    fn matches_target(&self, thread: Option<&ThreadKey>, revision: u64) -> bool {
        thread == Some(&self.address.thread) && revision == self.address.revision
    }

    pub(crate) fn stamp(&self, row: (u32, usize)) -> Option<(usize, u64)> {
        (self.address.row == row).then_some((self.address.index, self.version))
    }

    fn action(&self, index: usize, lang: UiLanguage) -> Option<String> {
        if self.preview.kind != Kind::McpUi {
            return None;
        }
        if let Model::Html { actions, .. } = &self.model {
            if let Some(action) = actions.get(index) {
                let selection =
                    json!({"uri": self.preview.uri, "name": action.name, "value": action.value});
                return Some(format!(
                    "{}\n{selection}",
                    ui_label(lang, "MCP UI で選んだ内容")
                ));
            }
        }
        if index == MAX_ACTIONS {
            let uri = self.preview.uri.as_deref()?;
            return Some(format!(
                "{}\n{uri}",
                ui_label(lang, "この MCP UI リソースの内容を取得してください。")
            ));
        }
        None
    }
}

pub(crate) struct Surface<'a> {
    pub thread: &'a ThreadKey,
    pub revision: u64,
    pub panel: Option<&'a Panel>,
}

impl Surface<'_> {
    pub(crate) fn cards(
        &self,
        row: (u32, usize),
        previews: &[Preview],
        lang: UiLanguage,
        theme: Theme,
        cx: &mut Context<RootView>,
    ) -> Div {
        div()
            .flex()
            .flex_col()
            .gap(theme::SP_2)
            .w_full()
            .min_w_0()
            .children(
                previews
                    .iter()
                    .take(MAX_PREVIEWS)
                    .enumerate()
                    .filter(|(_, p)| p.valid())
                    .map(|(index, preview)| {
                        let address = Address {
                            thread: self.thread.clone(),
                            revision: self.revision,
                            row,
                            index,
                        };
                        let current = self
                            .panel
                            .filter(|panel| panel.address == address && panel.preview == *preview);
                        let title = match preview.kind {
                            Kind::Mermaid => "Mermaid",
                            Kind::Svg => "SVG",
                            Kind::Html => "HTML",
                            Kind::Chart => ui_label(lang, "チャート"),
                            Kind::McpUi => "MCP UI",
                        };
                        let toggle = address.clone();
                        let payload = preview.clone();
                        let header = div()
                            .flex()
                            .gap(theme::SP_2)
                            .items_center()
                            .flex_wrap()
                            .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                            .when_some(preview.uri.clone(), |row, uri| {
                                row.child(theme::single_line(uri).min_w_0())
                            })
                            .child(
                                ui::compact_button(
                                    "preview-toggle",
                                    ui_label(
                                        lang,
                                        if current.is_some() {
                                            "プレビューを閉じる"
                                        } else {
                                            "プレビューを開く"
                                        },
                                    ),
                                    ButtonVariant::Ghost,
                                    current.is_some(),
                                    true,
                                    theme,
                                )
                                .debug_selector(|| "conversation-preview-toggle".into())
                                .on_click(cx.listener(
                                    move |root, _: &ClickEvent, _, cx| {
                                        root.toggle_conversation_preview(&toggle, &payload, cx);
                                    },
                                )),
                            );
                        div()
                            .id(gpui::SharedString::from(format!(
                                "conversation-preview-{}-{}-{index}",
                                row.0, row.1
                            )))
                            .w_full()
                            .min_w_0()
                            .child(
                                ui::preview_card_surface(theme)
                                    .debug_selector(|| "conversation-preview-card".into())
                                    .flex()
                                    .flex_col()
                                    .gap(theme::SP_2)
                                    .p(theme::SP_3)
                                    .child(header)
                                    .when_some(current, |card, panel| {
                                        card.child(panel.render(lang, theme, cx))
                                    }),
                            )
                    }),
            )
    }
}

impl Panel {
    fn render(&self, lang: UiLanguage, theme: Theme, cx: &mut Context<RootView>) -> Div {
        let mut body = div().w_full().min_w_0().flex().flex_col().gap(theme::SP_2);
        let address = self.address.clone();
        let version = self.version;
        let fallback = matches!(self.model, Model::Source);
        if !self.preview.source.is_empty() && !matches!(self.model, Model::Loading | Model::Source)
        {
            body = body.child(
                ui::compact_button(
                    "preview-source",
                    ui_label(
                        lang,
                        if self.source {
                            "プレビューに戻る"
                        } else {
                            "ソースを見る"
                        },
                    ),
                    ButtonVariant::Ghost,
                    false,
                    true,
                    theme,
                )
                .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
                    if let Some(panel) = root.current_conversation_preview(&address, version) {
                        panel.source = !panel.source;
                        panel.version += 1;
                        cx.notify();
                    }
                })),
            );
        }
        let content = if self.source || fallback {
            div()
                .flex()
                .flex_col()
                .gap(theme::SP_1)
                .when(fallback, |area| {
                    area.child(ui_label(lang, "プレビューを表示できませんでした"))
                })
                .child(
                    div()
                        .font_family(theme::font_mono())
                        .text_size(theme::TEXT_XS)
                        .child(self.preview.source.clone()),
                )
        } else {
            self.render_model(lang, theme, cx)
        };
        body = body.child(
            div()
                .id("preview-contents")
                .debug_selector(|| "conversation-preview-content".into())
                .w_full()
                .min_w_0()
                .max_h(px(320.))
                .overflow_y_scroll()
                .child(content),
        );
        if self.preview.uri.is_some() {
            body = body.child(self.action_button(
                MAX_ACTIONS,
                ui_label(lang, "取得の依頼を確認"),
                theme,
                cx,
            ));
        }
        if let Some(index) = self.pending {
            if let Some(draft) = self.action(index, lang) {
                let confirm = self.address.clone();
                let cancel = self.address.clone();
                body = body.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::SP_2)
                        .debug_selector(|| "conversation-preview-confirmation".into())
                        .child(draft)
                        .child(
                            div()
                                .flex()
                                .gap(theme::SP_2)
                                .flex_wrap()
                                .child(
                                    ui::compact_button(
                                        "preview-cancel",
                                        ui_label(lang, "キャンセル"),
                                        ButtonVariant::Ghost,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .on_click(cx.listener(
                                        move |root, _: &ClickEvent, _, cx| {
                                            if let Some(panel) =
                                                root.current_conversation_preview(&cancel, version)
                                            {
                                                panel.pending = None;
                                                panel.version += 1;
                                                cx.notify();
                                            }
                                        },
                                    )),
                                )
                                .child(
                                    ui::compact_button(
                                        "preview-add-draft",
                                        ui_label(lang, "下書きに追加"),
                                        ButtonVariant::Primary,
                                        false,
                                        true,
                                        theme,
                                    )
                                    .debug_selector(|| "conversation-preview-add-draft".into())
                                    .on_click(cx.listener(
                                        move |root, _: &ClickEvent, _, cx| {
                                            root.add_conversation_preview_draft(
                                                &confirm, version, index, cx,
                                            );
                                        },
                                    )),
                                ),
                        ),
                );
            }
        }
        body.when(self.added.is_some(), |body| {
            body.child(ui_label(lang, "下書きに追加しました"))
        })
    }

    fn action_button(
        &self,
        index: usize,
        label: impl Into<gpui::SharedString>,
        theme: Theme,
        cx: &mut Context<RootView>,
    ) -> gpui::Stateful<Div> {
        let address = self.address.clone();
        let version = self.version;
        ui::compact_button(
            ("preview-action", index),
            label,
            ButtonVariant::Secondary,
            false,
            true,
            theme,
        )
        .debug_selector(|| "conversation-preview-action".into())
        .on_click(cx.listener(move |root, _: &ClickEvent, _, cx| {
            if let Some(panel) = root.current_conversation_preview(&address, version) {
                panel.pending = Some(index);
                panel.version += 1;
                cx.notify();
            }
        }))
    }

    fn render_model(&self, lang: UiLanguage, theme: Theme, cx: &mut Context<RootView>) -> Div {
        let column = div().flex().flex_col().gap(theme::SP_2).w_full().min_w_0();
        match &self.model {
            Model::Loading => column.child(ui_label(lang, "プレビューを読み込み中")),
            Model::Source => column,
            Model::Reference => column.child(ui_label(lang, "MCP UI の内容はまだありません")),
            Model::Svg(image, height) => column.child(
                img(image.clone())
                    .w_full()
                    .h(px(*height))
                    .object_fit(ObjectFit::Contain),
            ),
            Model::Mermaid(edges) => column.children(edges.iter().map(|edge| {
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap(theme::SP_2)
                    .child(diagram_node(&edge.from, theme))
                    .child("→")
                    .when_some(edge.label.clone(), |row, label| row.child(label))
                    .child(diagram_node(&edge.to, theme))
            })),
            Model::Chart(rows) => {
                let scale = rows.iter().map(|(_, value)| *value).fold(0.0_f64, f64::max);
                column.children(rows.iter().map(|(label, value)| {
                    div()
                        .flex()
                        .flex_col()
                        .gap(theme::SP_1)
                        .child(
                            div()
                                .flex()
                                .justify_between()
                                .gap(theme::SP_2)
                                .child(label.clone())
                                .child(value.to_string()),
                        )
                        .child(ui::preview_chart_bar(
                            if scale > 0. {
                                (value / scale) as f32
                            } else {
                                0.
                            },
                            theme,
                        ))
                }))
            }
            Model::Html { rows, actions } => column.children(rows.iter().map(|row| {
                match row {
                    HtmlRow::Text { text, heading } => div()
                        .when(*heading, |row| row.font_weight(FontWeight::SEMIBOLD))
                        .child(text.clone()),
                    HtmlRow::Action(index, label) if actions.get(*index).is_some() => {
                        div().child(self.action_button(*index, label.clone(), theme, cx))
                    }
                    HtmlRow::Action(_, label) => div().child(label.clone()),
                }
            })),
        }
    }
}

fn diagram_node(text: &str, theme: Theme) -> Div {
    div()
        .bg(theme.chip_bg(false))
        .rounded(theme::R_SM)
        .px(theme::SP_2)
        .py(theme::SP_1)
        .child(text.to_owned())
}

impl RootView {
    pub(super) fn close_conversation_preview(&mut self) {
        if let Some(Panel {
            model: Model::Svg(image, _),
            ..
        }) = self.conversation_preview.take()
        {
            self.conversation_preview_images_to_drop.push(image);
        }
    }

    pub(super) fn release_conversation_preview_images(&mut self, window: &mut Window) {
        if self.conversation_preview.as_ref().is_some_and(|panel| {
            !panel.matches_target(self.displayed_key().as_ref(), self.selection_revision)
        }) {
            self.close_conversation_preview();
        }
        for image in self.conversation_preview_images_to_drop.drain(..) {
            let _ = window.drop_image(image);
        }
    }

    fn toggle_conversation_preview(
        &mut self,
        address: &Address,
        preview: &Preview,
        cx: &mut Context<Self>,
    ) {
        if self.displayed_key().as_ref() != Some(&address.thread)
            || self.selection_revision != address.revision
            || !preview.valid()
        {
            return;
        }
        let close = self
            .conversation_preview
            .as_ref()
            .is_some_and(|panel| panel.address == *address && panel.preview == *preview);
        self.close_conversation_preview();
        if close {
            cx.notify();
            return;
        }
        self.conversation_preview_version += 1;
        let generation = self.conversation_preview_version;
        self.conversation_preview = Some(Panel {
            address: address.clone(),
            preview: preview.clone(),
            model: Model::Loading,
            source: false,
            pending: None,
            added: None,
            version: generation << 32,
        });
        let renderer = cx.svg_renderer();
        let preview = preview.clone();
        let job = cx
            .background_executor()
            .spawn(async move { Model::build(&preview, |image| image.to_image_data(renderer)) });
        cx.spawn(async move |root, cx| {
            let model = job.await;
            let _ = root.update(cx, |root, cx| {
                let target = root.displayed_key();
                if let Some(panel) = root.conversation_preview.as_mut().filter(|panel| {
                    root.conversation_preview_version == generation
                        && panel.matches_target(target.as_ref(), root.selection_revision)
                }) {
                    panel.model = model;
                    panel.version += 1;
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    fn current_conversation_preview(
        &mut self,
        address: &Address,
        version: u64,
    ) -> Option<&mut Panel> {
        if self.displayed_key().as_ref() != Some(&address.thread)
            || self.selection_revision != address.revision
        {
            return None;
        }
        self.conversation_preview
            .as_mut()
            .filter(|panel| panel.address == *address && panel.version == version)
    }

    fn add_conversation_preview_draft(
        &mut self,
        address: &Address,
        version: u64,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        let lang = self.fill.prefs.language;
        if self.showing_external_thread()
            || self.composer_answers_question()
            || self.composer_secret()
            || self.queue_editing.is_some()
        {
            self.last_error = Some(ui_label(lang, "下書きに追加できませんでした").into());
            cx.notify();
            return;
        }
        // Recheck the row after a transcript update or rollback within the same thread.
        let Some(panel) = self.conversation_preview.as_ref() else {
            return;
        };
        let same_source = self
            .transcript_session()
            .and_then(|session| {
                let pos = session.turns.iter().position(|turn| turn.index == address.row.0)?;
                let (turn, first) = (&session.turns[pos], address.row.1);
                Some(match turn.items.get(first)? {
                    hisyocode_core::session::TurnItem::OutputPreviews { previews } => {
                        previews.get(address.index) == Some(&panel.preview)
                    }
                    hisyocode_core::session::TurnItem::AssistantMessage { .. } => {
                        let (_, rows) = self.presented_transcript.as_ref()?;
                        let last = rows.iter().find_map(|row| match row {
                            crate::session_list::TranscriptRow::JoinedAssistant { turn, first: start, last }
                                if (*turn, *start) == (pos, first) => Some(*last),
                            _ => None,
                        }).unwrap_or(first);
                        let text = crate::session_list::joined_assistant_text(turn, first, last);
                        hisyocode_core::conversation_preview::from_text(&text).get(address.index)
                            == Some(&panel.preview)
                    }
                    _ => false,
                })
            })
            .unwrap_or(false);
        if !same_source {
            return;
        }
        let Some(panel) = self.current_conversation_preview(address, version) else {
            return;
        };
        if panel.pending != Some(index) {
            return;
        }
        let Some(text) = panel.action(index, lang) else {
            return;
        };
        panel.pending = None;
        panel.added = Some(index);
        panel.version += 1;
        self.insert_diff_prompt(text, ui_label(lang, "下書きに追加しました"));
        self.notify_composer(cx);
        cx.notify();
    }
}

enum Model {
    Loading,
    Source,
    Reference,
    Svg(Arc<RenderImage>, f32),
    Mermaid(Vec<MermaidEdge>),
    Chart(Vec<(String, f64)>),
    Html {
        rows: Vec<HtmlRow>,
        actions: Vec<HtmlAction>,
    },
}

impl Model {
    fn build(
        preview: &Preview,
        rasterize_svg: impl FnOnce(Image) -> gpui::Result<Arc<RenderImage>>,
    ) -> Self {
        match preview.kind {
            Kind::Mermaid => mermaid(&preview.source).map(Self::Mermaid),
            Kind::Chart => chart(&preview.source).map(Self::Chart),
            Kind::Svg => safe_svg(&preview.source).and_then(|(safe, height)| {
                let image = Image::from_bytes(gpui::ImageFormat::Svg, safe.into_bytes());
                Some(Self::Svg(rasterize_svg(image).ok()?, height))
            }),
            Kind::Html | Kind::McpUi if !preview.source.is_empty() => {
                html(&preview.source, preview.kind == Kind::McpUi)
            }
            Kind::Html | Kind::McpUi => Some(Self::Reference),
        }
        .unwrap_or(Self::Source)
    }
}

#[derive(Debug, PartialEq, Eq)]
struct MermaidEdge {
    from: String,
    to: String,
    label: Option<String>,
}

fn mermaid(source: &str) -> Option<Vec<MermaidEdge>> {
    let mut lines = source
        .lines()
        .filter(|line| !line.trim_start().starts_with("%%"))
        .flat_map(|line| line.split(';'))
        .map(str::trim)
        .filter(|line| !line.is_empty());
    let mut header = lines.next()?.split_whitespace();
    if !matches!(header.next(), Some("graph" | "flowchart"))
        || !matches!(header.next(), None | Some("TB" | "TD" | "BT" | "RL" | "LR"))
        || header.next().is_some()
    {
        return None;
    }
    let mut labels = HashMap::new();
    let mut edges = Vec::new();
    for line in lines {
        let (mut from, mut tail) = mermaid_node(line, &mut labels)?;
        while !tail.is_empty() {
            let (label, rest) = if let Some(rest) = tail.strip_prefix("-->") {
                if let Some(label) = rest.trim_start().strip_prefix('|') {
                    let (label, rest) = label.split_once('|')?;
                    (Some(mermaid_label(label)?), rest)
                } else {
                    (None, rest)
                }
            } else {
                let label = tail.strip_prefix("--")?;
                if !label.starts_with(char::is_whitespace) {
                    return None;
                }
                let (label, rest) = label.split_once("-->")?;
                (Some(mermaid_label(label)?), rest)
            };
            let (to, rest) = mermaid_node(rest, &mut labels)?;
            if edges.len() == MAX_ROWS {
                return None;
            }
            edges.push((from, to, label));
            from = to;
            tail = rest;
        }
    }
    if edges.is_empty()
        || labels
            .keys()
            .any(|id| !edges.iter().any(|(from, to, _)| id == from || id == to))
    {
        return None;
    }
    let label_for = |id| labels.get(id).copied().flatten().unwrap_or(id).to_owned();
    Some(
        edges
            .into_iter()
            .map(|(from, to, label)| MermaidEdge {
                from: label_for(from),
                to: label_for(to),
                label: label.map(str::to_owned),
            })
            .collect(),
    )
}

fn mermaid_node<'a>(
    input: &'a str,
    labels: &mut HashMap<&'a str, Option<&'a str>>,
) -> Option<(&'a str, &'a str)> {
    let input = input.trim_start();
    let id_end = input
        .find(|c: char| !c.is_alphanumeric() && c != '_')
        .unwrap_or(input.len());
    let (id, tail) = input.split_at(id_end);
    if id.is_empty() || id.len() > 80 {
        return None;
    }
    let mut label = None;
    let mut tail = tail.trim_start();
    if let Some((open, close)) = [
        ("[[", "]]"),
        ("((", "))"),
        ("([", "])"),
        ("{{", "}}"),
        ("[", "]"),
        ("(", ")"),
        ("{", "}"),
    ]
    .into_iter()
    .find(|(open, _)| tail.starts_with(open))
    {
        let text = tail.strip_prefix(open)?.trim_start();
        let (text, rest) = if let Some(quoted) = text.strip_prefix('"') {
            let (text, rest) = quoted.split_once('"')?;
            (text, rest.trim_start().strip_prefix(close)?)
        } else {
            let (text, rest) = text.split_once(close)?;
            if text.contains(['[', ']', '(', ')', '{', '}']) {
                return None;
            }
            (text, rest)
        };
        label = Some(mermaid_label(text)?);
        tail = rest.trim_start();
    }
    let entry = labels.entry(id).or_default();
    if label.is_some() {
        *entry = label;
    }
    Some((id, tail))
}

fn mermaid_label(text: &str) -> Option<&str> {
    let text = text.trim();
    let text = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .unwrap_or(text);
    (!text.is_empty()
        && text.len() <= 200
        && !text.contains(['"', '|', '<', '>'])
        && !text.chars().any(char::is_control))
    .then_some(text)
}

fn chart(source: &str) -> Option<Vec<(String, f64)>> {
    let chart: Value = serde_json::from_str(source).ok()?;
    let labels = chart.pointer("/data/labels")?.as_array()?;
    let sets = chart.pointer("/data/datasets")?.as_array()?;
    if chart["type"] != "bar" || sets.len() != 1 || labels.is_empty() || labels.len() > MAX_ROWS {
        return None;
    }
    let values = sets[0]["data"].as_array()?;
    if values.len() != labels.len() {
        return None;
    }
    labels
        .iter()
        .zip(values)
        .map(|(label, value)| {
            let label = label.as_str()?;
            let value = value.as_f64()?;
            (label.len() <= 200 && value.is_finite() && value >= 0.)
                .then(|| (label.to_owned(), value))
        })
        .collect()
}

enum HtmlRow {
    Text { text: String, heading: bool },
    Action(usize, String),
}

struct HtmlAction {
    name: String,
    value: String,
}

fn markup_within_limit(source: &str) -> bool {
    source
        .bytes()
        .filter(|&byte| byte == b'<')
        .nth(MAX_MARKUP_OPENINGS)
        .is_none()
}

fn html(source: &str, interactive: bool) -> Option<Model> {
    if !markup_within_limit(source) {
        return None;
    }
    let tree = htmd::HtmlToMarkdown::new().html_to_tree(source).ok()?;
    let mut rows = Vec::new();
    let mut actions = Vec::new();
    let mut pending = String::new();
    let mut remaining = MAX_NODES;
    html_rows(
        &tree.root(),
        interactive,
        &mut rows,
        &mut actions,
        &mut pending,
        &mut remaining,
        0,
    )?;
    flush_text(&mut rows, &mut pending, false)?;
    (!rows.is_empty()).then_some(Model::Html { rows, actions })
}

const TABLE_CELL_SEPARATOR: &str = "  ·  ";

fn flush_text(rows: &mut Vec<HtmlRow>, pending: &mut String, heading: bool) -> Option<()> {
    if !pending.trim().is_empty() {
        if rows.len() == MAX_ROWS {
            return None;
        }
        rows.push(HtmlRow::Text {
            text: pending.split_whitespace().collect::<Vec<_>>().join(" "),
            heading,
        });
    }
    pending.clear();
    Some(())
}

fn html_rows(
    node: &Node<'_>,
    interactive: bool,
    rows: &mut Vec<HtmlRow>,
    actions: &mut Vec<HtmlAction>,
    pending: &mut String,
    remaining: &mut usize,
    depth: usize,
) -> Option<()> {
    if depth > MAX_DEPTH || *remaining == 0 {
        return None;
    }
    *remaining -= 1;
    if let Some(text) = node.text() {
        pending.push_str(&text);
        return Some(());
    }
    let tag = node.tag_name().unwrap_or("");
    if node.attr("hidden").is_some()
        || matches!(
            tag,
            "head"
                | "script"
                | "style"
                | "template"
                | "noscript"
                | "iframe"
                | "object"
                | "embed"
                | "svg"
                | "math"
                | "textarea"
                | "input"
                | "select"
                | "video"
                | "audio"
        )
    {
        return Some(());
    }
    let heading = matches!(tag, "h1" | "h2" | "h3" | "h4" | "h5" | "h6");
    let button = tag == "button";
    let action =
        interactive && button && node.attr("disabled").is_none() && actions.len() < MAX_ACTIONS;
    let boundary = heading
        || button
        || matches!(
            tag,
            "p" | "div" | "section" | "article" | "li" | "tr" | "br" | "pre"
        );
    if boundary {
        flush_text(rows, pending, false)?;
    }
    for child in node.children().iter() {
        html_rows(
            &child,
            interactive && !button,
            rows,
            actions,
            pending,
            remaining,
            depth + 1,
        )?;
    }
    if action {
        if let (Some(name), Some(value)) = (node.attr("name"), node.attr("value")) {
            let label = pending.trim();
            if !label.is_empty()
                && label.len() <= 160
                && !name.is_empty()
                && name.len() <= 80
                && value.len() <= 512
                && !name.chars().chain(value.chars()).any(char::is_control)
            {
                if rows.len() == MAX_ROWS {
                    return None;
                }
                rows.push(HtmlRow::Action(actions.len(), label.to_owned()));
                actions.push(HtmlAction {
                    name: name.to_string(),
                    value: value.to_string(),
                });
                pending.clear();
            }
        }
    }
    if matches!(tag, "td" | "th") {
        pending.push_str(TABLE_CELL_SEPARATOR);
    }
    if tag == "tr" {
        if let Some(text) = pending
            .trim_end()
            .strip_suffix(TABLE_CELL_SEPARATOR.trim_end())
        {
            pending.truncate(text.len());
        }
    }
    if boundary {
        flush_text(rows, pending, heading)?;
    }
    Some(())
}

fn safe_svg(source: &str) -> Option<(String, f32)> {
    if !markup_within_limit(source) {
        return None;
    }
    let tree = htmd::HtmlToMarkdown::new().html_to_tree(source).ok()?;
    let root = tree.root();
    let root_children = root.children();
    let html = root_children
        .iter()
        .find(|node| node.tag_name() == Some("html"))?;
    let html_children = html.children();
    let body = html_children
        .iter()
        .find(|node| node.tag_name() == Some("body"))?;
    let body_children = body.children();
    let svg = body_children
        .iter()
        .find(|node| node.tag_name() == Some("svg"))?;
    let dimension = |name| {
        svg.attr(name)
            .and_then(|value| value.trim_end_matches("px").parse::<f32>().ok())
    };
    let view_box = svg
        .attr("viewBox")
        .and_then(|value| {
            let numbers = value
                .split(|c: char| c.is_ascii_whitespace() || c == ',')
                .filter(|part| !part.is_empty())
                .map(str::parse::<f32>)
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            <[f32; 4]>::try_from(numbers).ok()
        })
        .unwrap_or([
            0.,
            0.,
            dimension("width").unwrap_or(300.),
            dimension("height").unwrap_or(150.),
        ]);
    let [x, y, w, h] = view_box;
    if view_box
        .iter()
        .any(|n| !n.is_finite() || n.abs() > 100_000.)
        || w < 1.
        || h < 1.
    {
        return None;
    }
    let height = (480. * h / w).clamp(48., 320.).round();
    let mut safe = format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" width="480" height="{height}" viewBox="{x} {y} {w} {h}""#
    );
    svg_attrs(&svg, &mut safe, true)?;
    safe.push('>');
    let mut remaining = MAX_NODES;
    for child in svg.children().iter() {
        svg_node(&child, &mut safe, &mut remaining, 0)?;
    }
    if remaining == MAX_NODES {
        return None;
    }
    safe.push_str("</svg>");
    Some((safe, height))
}

// Rebuild ordinary shapes without executable elements, CSS, URL attributes,
// resource references or author-controlled raster dimensions.
fn svg_node(node: &Node<'_>, safe: &mut String, remaining: &mut usize, depth: usize) -> Option<()> {
    let tag = match node.tag_name() {
        Some("style") => return None,
        Some(
            tag @ ("g" | "path" | "rect" | "circle" | "ellipse" | "line" | "polygon" | "polyline"
            | "text" | "tspan"),
        ) => tag,
        _ => return Some(()),
    };
    if depth > MAX_DEPTH || *remaining == 0 {
        return None;
    }
    *remaining -= 1;
    let _ = write!(safe, "<{tag}");
    svg_attrs(node, safe, false)?;
    safe.push('>');
    for child in node.children().iter() {
        if let Some(text) = child.text().filter(|_| matches!(tag, "text" | "tspan")) {
            for ch in text.chars() {
                match ch {
                    '&' => safe.push_str("&amp;"),
                    '<' => safe.push_str("&lt;"),
                    '>' => safe.push_str("&gt;"),
                    _ => safe.push(ch),
                }
            }
        } else {
            svg_node(&child, safe, remaining, depth + 1)?;
        }
    }
    let _ = write!(safe, "</{tag}>");
    Some(())
}

fn svg_attrs(node: &Node<'_>, safe: &mut String, root: bool) -> Option<()> {
    for (key, value) in &node.attrs() {
        match key {
            "xmlns" | "id" | "version" | "role" | "font-family" | "xml:space" | "space"
            | "xlink" => continue,
            _ if key.starts_with("on")
                || key.starts_with("aria-")
                || key.starts_with("data-")
                || key.starts_with("xmlns:") =>
            {
                continue
            }
            "width" | "height" | "viewBox" if root => continue,
            "fill" | "stroke" if svg_color(value) => {}
            "transform"
                if value
                    .bytes()
                    .all(|b| svg_value_byte(b) || b"()".contains(&b)) => {}
            "d"
            | "points"
            | "x"
            | "y"
            | "dx"
            | "dy"
            | "x1"
            | "y1"
            | "x2"
            | "y2"
            | "cx"
            | "cy"
            | "r"
            | "rx"
            | "ry"
            | "width"
            | "height"
            | "stroke-width"
            | "opacity"
            | "fill-opacity"
            | "stroke-opacity"
            | "fill-rule"
            | "stroke-linecap"
            | "stroke-linejoin"
            | "stroke-miterlimit"
            | "stroke-dasharray"
            | "stroke-dashoffset"
            | "font-size"
            | "font-weight"
            | "font-style"
            | "dominant-baseline"
            | "letter-spacing"
            | "text-anchor"
            | "preserveAspectRatio"
                if value.bytes().all(svg_value_byte) => {}
            _ => return None,
        }
        let _ = write!(safe, " {key}=\"{value}\"");
    }
    Some(())
}

fn svg_value_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b" #.,+-\t\n%".contains(&byte)
}

fn svg_color(value: &str) -> bool {
    let value = value.trim();
    if let Some((function, args)) = value.split_once('(') {
        ["rgb", "rgba", "hsl", "hsla"]
            .iter()
            .any(|name| function.eq_ignore_ascii_case(name))
            && args.strip_suffix(')').is_some_and(|args| {
                args.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b" .,+-/%\t\n".contains(&b))
            })
    } else {
        value.bytes().all(svg_value_byte)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{size, Modifiers, TestAppContext};
    use hisyocode_core::session::{TurnItem, TurnStatus};

    #[test]
    fn svg_allows_common_text_and_namespace_attrs_while_rejecting_style() {
        let source = r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" xml:space="preserve" viewBox="0 0 120 40">
            <text x="10" y="20" font-family="'Segoe UI', sans-serif" font-size="14" font-weight="bold" font-style="italic" dominant-baseline="middle" letter-spacing="0.5">開始</text>
        </svg>"#;
        let (safe, _) = safe_svg(source).expect("common text SVG should render");
        assert!(safe.contains(r#"font-weight="bold""#));
        assert!(safe.contains(r#"font-style="italic""#));
        assert!(safe.contains(r#"dominant-baseline="middle""#));
        assert!(safe.contains(r#"letter-spacing="0.5""#));
        assert!(!safe.contains("font-family"));
        assert!(!safe.contains("xmlns:xlink"));
        assert!(!safe.contains("xml:space"));

        let styled = r#"<svg viewBox="0 0 20 20"><text style="fill:red">x</text></svg>"#;
        assert!(safe_svg(styled).is_none());
        let linked = r#"<svg xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 20 20"><a xlink:href="https://example.com"><text x="1" y="10">x</text></a></svg>"#;
        assert!(safe_svg(linked).is_none());
    }

    #[test]
    fn html_only_exposes_native_text_and_bounded_button_selections() {
        let source = r#"<head><meta http-equiv="refresh" content="0;url=file:///private"></head>
            <h1>Report</h1><script>fetch('https://outside.test')</script>
            <style>@import 'https://outside.test';</style><iframe src="file:///private"></iframe>
            <a href="javascript:alert(1)">Plain link label</a>
            <form action="file:///private"><input name="secret" value="ignored">
            <button onclick="alert(1)" name="sort" value="latest">Latest</button>
            <button name="disabled" value="ignored" disabled>Disabled</button></form>"#;
        let Some(Model::Html { rows, actions }) = html(source, true) else {
            panic!("HTML rows")
        };
        assert_eq!(actions.len(), 1);
        assert_eq!((&*actions[0].name, &*actions[0].value), ("sort", "latest"));
        let headings = rows
            .iter()
            .filter_map(|row| match row {
                HtmlRow::Text {
                    text,
                    heading: true,
                } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(headings, ["Report"]);
        assert!(rows.iter().all(|row| match row {
            HtmlRow::Text { text, .. } =>
                !text.contains([':', '/', '<']) && !text.contains("ignored"),
            HtmlRow::Action(_, _) => true,
        }));
        assert!(
            matches!(html(source, false), Some(Model::Html { actions, .. }) if actions.is_empty())
        );
        assert!(html("<script>while(true){}</script>", true).is_none());
        let many = "<button name='x' value='y'>Go</button>".repeat(MAX_ROWS);
        assert!(
            matches!(html(&many, true), Some(Model::Html { rows, actions })
            if rows.len() == MAX_ROWS && actions.len() == MAX_ACTIONS)
        );
    }

    #[test]
    fn svg_rebuilds_only_shapes_at_a_bounded_resolution() {
        let source = r##"<svg viewBox="0 0 32 640" width="99999999" onload="run()">
            <image href="file:///etc/passwd"/><use href="https://outside.test"/>
            <foreignObject><iframe src="https://outside.test"></iframe></foreignObject>
            <rect width="10" height="10" fill="blue"/>
            <text x="4" y="10">A &lt; B &amp; C</text><circle r="10" stroke="#112233"/>
            </svg>"##;
        let (safe, height) = safe_svg(source).unwrap();
        assert_eq!(height, 320.);
        assert!(safe.contains("A &lt; B &amp; C") && safe.contains("stroke=\"#112233\""));
        for removed in [
            "onload",
            "99999999",
            "href",
            "file:",
            "https:",
            "style",
            "foreignObject",
            "url(",
        ] {
            assert!(!safe.contains(removed), "{removed}: {safe}");
        }
        assert!(safe_svg("<svg><image href='file:///private'/></svg>").is_none());
    }

    #[test]
    fn chart_supports_bars_and_rejects_negative_values() {
        let bars =
            chart(r#"{"type":"bar","data":{"labels":["A","B"],"datasets":[{"data":[3,8]}]}}"#)
                .unwrap();
        assert_eq!(bars, [("A".into(), 3.), ("B".into(), 8.)]);
        assert!(
            chart(r#"{"type":"bar","data":{"labels":["A"],"datasets":[{"data":[-3]}]}}"#).is_none()
        );
    }

    #[gpui::test]
    fn preview_opens_in_transcript_and_requires_confirmation_before_draft(cx: &mut TestAppContext) {
        use super::super::tests::session;

        let previews = vec![Preview {
            kind: Kind::McpUi,
            source: "<h1>Report</h1><button name='sort' value='latest'>Latest</button>".into(),
            uri: None,
        }];
        let mut first = session("preview-origin", "Origin", TurnStatus::Completed);
        first.turns[0].items = vec![TurnItem::OutputPreviews { previews }];
        let first_key = ThreadKey::of(&first);
        let second = session("preview-other", "Other", TurnStatus::Completed);
        let second_key = ThreadKey::of(&second);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![first, second]);
            root.select_key(&first_key);
            root.fill.prefs.language = UiLanguage::En;
            root.composer.set_draft("Keep this");
            root
        });
        cx.simulate_resize(size(px(960.), px(760.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        fn click(cx: &mut gpui::VisualTestContext, selector: &'static str) {
            let target = cx.debug_bounds(selector).unwrap().center();
            cx.simulate_click(target, Modifiers::default());
            cx.update(crate::ui_diagnostics::draw_for_bounds);
        }
        click(cx, "conversation-preview-toggle");
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click(cx, "conversation-preview-action");
        assert!(cx
            .debug_bounds("conversation-preview-confirmation")
            .is_some());
        let (address, version) = view.read_with(cx, |root, _| {
            assert_eq!(root.composer.draft, "Keep this");
            let panel = root.conversation_preview.as_ref().unwrap();
            assert_eq!(panel.pending, Some(0));
            (panel.address.clone(), panel.version)
        });
        view.update(cx, |root, cx| {
            root.select_key(&second_key);
            root.composer.set_draft("Different draft");
            root.add_conversation_preview_draft(&address, version, 0, cx);
            assert_eq!(root.composer.draft, "Different draft");
            root.select_key(&first_key);
            root.add_conversation_preview_draft(&address, version, 0, cx);
            assert_eq!(root.composer.draft, "Keep this");
            cx.notify();
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click(cx, "conversation-preview-toggle");
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        click(cx, "conversation-preview-action");
        click(cx, "conversation-preview-add-draft");
        view.read_with(cx, |root, _| {
            let result = root
                .composer
                .draft
                .strip_prefix("Keep this\n\nSelection from MCP UI\n")
                .unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(result).unwrap(),
                json!({"name":"sort","uri":null,"value":"latest"})
            );
            assert_eq!(root.conversation_preview.as_ref().unwrap().added, Some(0));
        });
    }

    #[gpui::test]
    fn closed_card_allows_the_conversation_to_scroll(cx: &mut TestAppContext) {
        use super::super::tests::session;
        let mut row = session("preview-scroll", "Scroll", TurnStatus::Completed);
        row.turns[0].items = vec![
            TurnItem::AssistantMessage {
                text: "Earlier content\n\n".repeat(45),
            },
            TurnItem::OutputPreviews {
                previews: vec![Preview {
                    kind: Kind::Html,
                    source: "<p>Contents</p>".into(),
                    uri: None,
                }],
            },
        ];
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.list.select(0);
            root
        });
        cx.simulate_resize(size(px(960.), px(760.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let card = cx.debug_bounds("conversation-preview-card").unwrap();
        let initial = view.read_with(cx, |root, _| root.detail_scroll.offset().y);
        assert!(initial < px(0.));
        cx.simulate_event(gpui::ScrollWheelEvent {
            position: gpui::point(card.left() + px(12.), card.bottom() - px(8.)),
            delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(80.))),
            ..Default::default()
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(view.read_with(cx, |root, _| root.detail_scroll.offset().y) > initial);
    }

    #[gpui::test]
    fn open_card_stays_visible_while_received_text_waits_for_markdown(cx: &mut TestAppContext) {
        use super::super::tests::session;
        let original = "```html\n<p>Report</p>\n```";
        let mut row = session("preview-stream", "Stream", TurnStatus::Running);
        row.turns[0].items = vec![TurnItem::AssistantMessage {
            text: original.into(),
        }];
        let key = ThreadKey::of(&row);
        let row_key = (row.turns[0].index, 0);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![row]);
            root.select_key(&key);
            root
        });
        cx.simulate_resize(size(px(960.), px(760.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        let toggle = cx
            .debug_bounds("conversation-preview-toggle")
            .unwrap()
            .center();
        cx.simulate_click(toggle, Modifiers::default());
        cx.run_until_parked();
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert!(cx.debug_bounds("conversation-preview-content").is_some());
        cx.update(|window, cx| {
            view.update(cx, |root, cx| {
                assert!(root
                    .markdown_cache
                    .borrow()
                    .display_text(&key, row_key, original)
                    .is_some());
                let TurnItem::AssistantMessage { text } =
                    &mut root.list.selected_session_mut().unwrap().turns[0].items[0]
                else {
                    panic!("expected assistant message");
                };
                text.push_str("\n\nAdditional text is arriving.");
                cx.notify();
            });
            crate::ui_diagnostics::draw_for_bounds(window, cx);
        });
        assert!(cx.debug_bounds("conversation-preview-card").is_some());
        assert!(cx.debug_bounds("conversation-preview-content").is_some());
    }

    #[gpui::test]
    fn svg_preview_releases_images_and_discards_stale_background_results(cx: &mut TestAppContext) {
        use super::super::tests::session;
        let svg = Preview {
            kind: Kind::Svg,
            source: "<svg><rect width='30' height='30'/></svg>".into(),
            uri: None,
        };
        let other = Preview {
            kind: Kind::Html,
            source: "<p>Other</p>".into(),
            uri: None,
        };
        let mut first = session("preview-lifecycle", "SVG", TurnStatus::Completed);
        let first_key = ThreadKey::of(&first);
        let row = (first.turns[0].index, 0);
        first.turns[0].items = vec![TurnItem::OutputPreviews {
            previews: vec![svg.clone(), other.clone()],
        }];
        let second = session("preview-lifecycle-next", "Other", TurnStatus::Completed);
        let second_key = ThreadKey::of(&second);
        let (view, cx) = cx.add_window_view(|_, _| {
            let mut root = RootView::with_sessions(vec![first, second]);
            root.select_key(&first_key);
            root
        });
        cx.simulate_resize(size(px(960.), px(760.)));
        let address = view.read_with(cx, |root, _| Address {
            thread: first_key.clone(),
            revision: root.selection_revision,
            row,
            index: 0,
        });
        let replacement = Address {
            index: 1,
            ..address.clone()
        };
        view.update(cx, |root, cx| {
            root.toggle_conversation_preview(&address, &svg, cx);
            assert!(matches!(
                root.conversation_preview.as_ref().unwrap().model,
                Model::Loading
            ));
            root.toggle_conversation_preview(&replacement, &other, cx);
        });
        cx.run_until_parked();
        view.read_with(cx, |root, _| {
            let panel = root.conversation_preview.as_ref().unwrap();
            assert!(panel.address == replacement && matches!(panel.model, Model::Html { .. }));
        });

        for action in 0..3 {
            view.update(cx, |root, cx| {
                root.toggle_conversation_preview(&address, &svg, cx)
            });
            cx.run_until_parked();
            cx.update(|window, cx| {
                crate::ui_diagnostics::draw_for_bounds(window, cx);
                view.update(cx, |root, cx| {
                    let Some(Panel {
                        model: Model::Svg(image, _),
                        ..
                    }) = root.conversation_preview.as_ref()
                    else {
                        panic!("expected loaded SVG");
                    };
                    let image = image.clone();
                    match action {
                        0 => root.toggle_conversation_preview(&address, &svg, cx),
                        1 => root.toggle_conversation_preview(&replacement, &other, cx),
                        _ => root.select_key(&second_key),
                    }
                    assert!(
                        matches!(root.conversation_preview_images_to_drop.as_slice(),
                        [queued] if Arc::ptr_eq(queued, &image))
                    );
                });
                crate::ui_diagnostics::draw_for_bounds(window, cx);
            });
            view.read_with(cx, |root, _| {
                assert!(root.conversation_preview_images_to_drop.is_empty())
            });
            cx.run_until_parked();
        }
        view.read_with(cx, |root, _| assert!(root.conversation_preview.is_none()));
    }

    #[test]
    fn mermaid_resolves_references_labels_and_each_edge_in_a_chain() {
        let edge = |from: &str, to: &str, label: Option<&str>| MermaidEdge {
            from: from.into(),
            to: to.into(),
            label: label.map(str::to_owned),
        };
        assert_eq!(
            mermaid("graph TD; A[開始] --> B[確認]; B --> C[完了]").unwrap(),
            [edge("開始", "確認", None), edge("確認", "完了", None)],
        );
        assert_eq!(
            mermaid("flowchart LR\nB -->|Yes| C[完了]\nB -- No --> D[戻る]\nB{確認}").unwrap(),
            [
                edge("確認", "完了", Some("Yes")),
                edge("確認", "戻る", Some("No"))
            ],
        );
        assert_eq!(
            mermaid("flowchart LR\nA[x] --> B[y] --> C[z]").unwrap(),
            [edge("x", "y", None), edge("y", "z", None)],
        );
        for source in [
            "sequenceDiagram\nA->>B: Start",
            "flowchart LR\nA[x] --> B[y]\nclassDef warn fill:red",
            "flowchart LR\nA --> B & C[End]",
            "flowchart LR\nA -->|broken B",
            "flowchart LR\nA --> B[y] trailing",
        ] {
            assert!(mermaid(source).is_none(), "{source}");
        }
    }

    #[test]
    fn svg_retains_inherited_colors_and_text_offsets_or_falls_back() {
        let source = r#"<svg fill="none" stroke="rgb(255,0,0)" stroke-width="2">
            <rect width="30" height="20" fill="rgba(0,0,255,0.5)"/>
            <text fill="hsl(120,100%,50%)"><tspan dx="2" dy="3">Text</tspan></text></svg>"#;
        let (safe, _) = safe_svg(source).unwrap();
        for expected in [
            r#"fill="none""#,
            r#"stroke="rgb(255,0,0)""#,
            r#"stroke-width="2""#,
            r#"fill="rgba(0,0,255,0.5)""#,
            r#"fill="hsl(120,100%,50%)""#,
            r#"dx="2" dy="3""#,
        ] {
            assert!(safe.contains(expected), "{safe}");
        }
        for source in [
            "<svg style='fill:none'><rect width='2' height='2'/></svg>",
            "<svg><rect class='outline' width='2' height='2'/></svg>",
            "<svg><rect fill='url(#gradient)' width='2' height='2'/></svg>",
            "<svg><style>rect {fill: none}</style><rect width='2' height='2'/></svg>",
        ] {
            assert!(safe_svg(source).is_none(), "{source}");
        }
    }

    #[gpui::test]
    fn svg_pixels_have_bgra_order_and_straight_alpha(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let Model::Svg(image, _) = Model::build(
                &Preview {
                    kind: Kind::Svg,
                    source: r#"<svg width="2" height="1"><rect width="1" height="1" fill="red"/>
                    <rect x="1" width="1" height="1" fill="blue" fill-opacity=".5"/></svg>"#
                        .into(),
                    uri: None,
                },
                |image| image.to_image_data(cx.svg_renderer()),
            ) else {
                panic!("expected rasterized SVG");
            };
            let pixels = image.as_bytes(0).unwrap();
            assert_eq!(&pixels[..4], &[0, 0, 255, 255]);
            let end = 480 * 4;
            let [blue, green, red, alpha]: [u8; 4] = pixels[end - 4..end].try_into().unwrap();
            assert!((254..=255).contains(&blue));
            assert_eq!([green, red, alpha], [0, 0, 128]);
        });
    }

    #[test]
    fn markup_with_too_many_openings_falls_back_before_parsing() {
        assert!(markup_within_limit(&"<".repeat(MAX_MARKUP_OPENINGS)));
        let source = format!(
            "<svg>{}<rect width='2' height='2'/></svg>",
            "<b><i><p></b>".repeat(2700)
        );
        assert!(source.len() <= hisyocode_core::conversation_preview::MAX_BYTES);
        let start = std::time::Instant::now();
        assert!(!markup_within_limit(&source));
        assert!(html(&source, true).is_none());
        assert!(safe_svg(&source).is_none());
        assert!(start.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn html_limits_fall_back_and_table_rows_keep_only_internal_separators() {
        let table = |count| {
            format!(
                "<table>{}</table>",
                "<tr><td>First</td><td>Second</td> \n</tr>".repeat(count)
            )
        };
        let Some(Model::Html { rows, .. }) = html(&table(MAX_ROWS), false) else {
            panic!("table at the row limit should render");
        };
        assert_eq!(rows.len(), MAX_ROWS);
        assert!(rows
            .iter()
            .all(|row| matches!(row, HtmlRow::Text { text, .. } if text == "First · Second")));
        assert!(html(&table(MAX_ROWS + 1), false).is_none());
        let deep = format!(
            "{}text{}",
            "<div>".repeat(MAX_DEPTH),
            "</div>".repeat(MAX_DEPTH)
        );
        assert!(html(&deep, false).is_none());
        let many_nodes = "<span>x</span>".repeat(MAX_NODES / 2 + 1);
        assert!(markup_within_limit(&many_nodes));
        assert!(html(&many_nodes, false).is_none());
    }

    #[test]
    fn card_layout_hash_depends_on_headers_without_reading_bodies() {
        let hash = |previews: &[Preview]| {
            use std::hash::{DefaultHasher, Hasher};
            let mut hasher = DefaultHasher::new();
            hash_card_layout(previews, &mut hasher);
            hasher.finish()
        };
        let mut preview = Preview {
            kind: Kind::McpUi,
            source: "<p>Small</p>".into(),
            uri: Some("ui://test/one".into()),
        };
        let original = hash(std::slice::from_ref(&preview));
        preview.source = "<h1>Large</h1>".repeat(1000);
        assert_eq!(hash(std::slice::from_ref(&preview)), original);
        preview.uri = Some("ui://test/two".into());
        assert_ne!(hash(std::slice::from_ref(&preview)), original);
        let uri_hash = hash(std::slice::from_ref(&preview));
        preview.kind = Kind::Html;
        assert_ne!(hash(std::slice::from_ref(&preview)), uri_hash);
        assert_ne!(hash(&[preview.clone(), preview.clone()]), hash(&[preview]));
    }
}
