use std::{collections::HashMap, fmt::Write, hash::Hash, sync::Arc};

use gpui::prelude::*;
use gpui::{
    div, img, px, ClickEvent, Context, Div, FontWeight, Image, ObjectFit, RenderImage, Window,
};
use hisyocode_core::{
    session::conversation_preview::{Kind, Preview, MAX_PREVIEWS},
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

pub(in crate::root) fn hash_card_layout(previews: &[Preview], hasher: &mut impl std::hash::Hasher) {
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
    pub(in crate::root) fn close_conversation_preview(&mut self) {
        if let Some(Panel {
            model: Model::Svg(image, _),
            ..
        }) = self.conversation_preview.take()
        {
            self.conversation_preview_images_to_drop.push(image);
        }
    }

    pub(in crate::root) fn release_conversation_preview_images(&mut self, window: &mut Window) {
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
                        hisyocode_core::session::conversation_preview::from_text(&text).get(address.index)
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
mod tests;
