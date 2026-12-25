//! Bounded, inert payloads for conversation previews. A UI URI is an identifier,
//! never a URL for the host to navigate to.

use base64::{engine::general_purpose::STANDARD, Engine};
use pulldown_cmark::{CodeBlockKind, Event, Parser, Tag, TagEnd};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const MAX_BYTES: usize = 48 * 1024;
pub const MAX_PREVIEWS: usize = 4;
const MAX_URI: usize = 512;
const MAX_TOOL_NODES: usize = 128;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    Mermaid,
    Svg,
    Html,
    Chart,
    McpUi,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Preview {
    pub kind: Kind,
    pub source: String,
    pub uri: Option<String>,
}

impl Preview {
    pub fn valid(&self) -> bool {
        self.source.len() <= MAX_BYTES
            && (!self.source.trim().is_empty() || self.uri.is_some())
            && self
                .uri
                .as_deref()
                .is_none_or(|uri| self.kind == Kind::McpUi && ui_uri(uri))
    }
}

fn ui_uri(uri: &str) -> bool {
    uri.len() <= MAX_URI
        && uri.strip_prefix("ui://").is_some_and(|path| {
            !path.is_empty()
                && !path.starts_with('/')
                && path
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-._~:/%?&=+#@".contains(&b))
        })
}

fn push(previews: &mut Vec<Preview>, preview: Preview) {
    if !preview.valid() {
        return;
    }
    if let Some(index) = preview.uri.as_ref().and_then(|uri| {
        previews
            .iter()
            .position(|prior| prior.uri.as_ref() == Some(uri))
    }) {
        if previews[index].source.is_empty() {
            previews[index] = preview;
        }
    } else if previews.len() < MAX_PREVIEWS && !previews.contains(&preview) {
        previews.push(preview);
    }
}

fn fence(info: &str) -> Option<Kind> {
    Some(
        match info
            .split_whitespace()
            .next()?
            .to_ascii_lowercase()
            .as_str()
        {
            "mermaid" => Kind::Mermaid,
            "svg" => Kind::Svg,
            "html" => Kind::Html,
            "chart" | "chartjs" => Kind::Chart,
            "mcp-ui" | "text/html;profile=mcp-app" => Kind::McpUi,
            _ => return None,
        },
    )
}

pub fn from_text(text: &str) -> Vec<Preview> {
    let mut previews = Vec::new();
    add_text(text, &mut previews);
    previews
}

fn add_text(text: &str, previews: &mut Vec<Preview>) {
    // Bound parsing work even for very long imported messages.
    let text = text
        .get(..text.floor_char_boundary(text.len().min(MAX_BYTES * MAX_PREVIEWS)))
        .unwrap_or("");
    if !text.contains(['`', '~', '<']) && !text.contains("ui://") {
        return;
    }
    let raw = text.trim();
    let kind = markup_kind(raw);
    if let Some(kind) = kind.filter(|_| raw.len() <= MAX_BYTES) {
        push(
            previews,
            Preview {
                kind,
                source: raw.into(),
                uri: None,
            },
        );
        return;
    }
    if ui_uri(raw) {
        push(
            previews,
            Preview {
                kind: Kind::McpUi,
                source: String::new(),
                uri: Some(raw.into()),
            },
        );
        return;
    }
    let mut block = None;
    let mut in_code = false;
    for (event, range) in Parser::new(text).into_offset_iter() {
        match event {
            Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(info))) => {
                in_code = true;
                block = fence(&info).map(|kind| (kind, String::new()));
            }
            Event::Start(Tag::CodeBlock(CodeBlockKind::Indented)) => in_code = true,
            Event::Text(part) if block.is_some() => {
                if let Some((_, source)) = &mut block {
                    if source.len() + part.len() <= MAX_BYTES {
                        source.push_str(&part);
                    } else {
                        block = None;
                    }
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                in_code = false;
                if let Some((kind, source)) = block.take() {
                    // A streaming or truncated fence has no closing delimiter.
                    let raw = text[range].trim_end();
                    let first = raw.lines().next().unwrap_or("").trim_start();
                    let last = raw.lines().last().unwrap_or("").trim_start();
                    let marker = first.as_bytes().first().copied().unwrap_or_default();
                    let count = first.bytes().take_while(|&b| b == marker).count();
                    if raw.lines().count() >= 3
                        && last.len() >= count
                        && last.bytes().all(|b| b == marker)
                    {
                        push(
                            previews,
                            Preview {
                                kind,
                                source,
                                uri: None,
                            },
                        );
                    }
                }
            }
            Event::Start(Tag::Link { dest_url, .. }) if ui_uri(&dest_url) => {
                push(
                    previews,
                    Preview {
                        kind: Kind::McpUi,
                        source: String::new(),
                        uri: Some(dest_url.into()),
                    },
                );
            }
            Event::Text(prose) if !in_code => {
                for uri in prose
                    .split_whitespace()
                    .filter(|part| part.starts_with("ui://"))
                {
                    let uri = uri.trim_end_matches(['.', ',', ')', ']', '。', '、']);
                    if ui_uri(uri) {
                        push(
                            previews,
                            Preview {
                                kind: Kind::McpUi,
                                source: String::new(),
                                uri: Some(uri.into()),
                            },
                        );
                    }
                }
            }
            Event::Start(Tag::HtmlBlock) if range.len() <= MAX_BYTES => {
                let html = text[range].trim();
                if let Some(kind) = markup_kind(html) {
                    push(
                        previews,
                        Preview {
                            kind,
                            source: html.into(),
                            uri: None,
                        },
                    );
                }
            }
            _ => {}
        }
    }
}

fn markup_kind(source: &str) -> Option<Kind> {
    let tag = source
        .strip_prefix('<')?
        .split(|c: char| c.is_ascii_whitespace() || c == '>' || c == '/')
        .next()?;
    Some(match tag.to_ascii_lowercase().as_str() {
        "svg" => Kind::Svg,
        "!doctype" | "html" | "article" | "section" | "main" | "form" | "div" | "table" | "h1"
        | "h2" | "p" => Kind::Html,
        _ => return None,
    })
}

pub fn from_tool(value: &Value) -> Vec<Preview> {
    let mut previews = Vec::new();
    let mut remaining = MAX_TOOL_NODES;
    visit(value, &mut previews, 0, &mut remaining);
    previews
}

fn visit(value: &Value, previews: &mut Vec<Preview>, depth: u8, remaining: &mut usize) {
    if depth == 8 || *remaining == 0 {
        return;
    }
    *remaining -= 1;
    if let Some(parts) = value.as_array() {
        for part in parts.iter().take(32) {
            visit(part, previews, depth + 1, remaining);
        }
        return;
    }
    if let Some(raw) = value.as_str() {
        if ui_uri(raw.trim()) {
            push(
                previews,
                Preview {
                    kind: Kind::McpUi,
                    source: String::new(),
                    uri: Some(raw.trim().into()),
                },
            );
        }
        return;
    }
    let uri = value["uri"].as_str().filter(|uri| ui_uri(uri));
    let mime = value["mimeType"].as_str().unwrap_or("");
    let media_type = mime.split(';').next().unwrap_or("").trim();
    let kind = if media_type.eq_ignore_ascii_case("image/svg+xml") {
        Some(Kind::Svg)
    } else if media_type.eq_ignore_ascii_case("text/html") {
        Some(if uri.is_some() || mime.split(';').skip(1).any(|parameter| {
            parameter.split_once('=').is_some_and(|(key, value)| {
                key.trim().eq_ignore_ascii_case("profile")
                    && value.trim().trim_matches('"').eq_ignore_ascii_case("mcp-app")
            })
        }) {
            Kind::McpUi
        } else {
            Kind::Html
        })
    } else {
        None
    };
    if let Some(kind) = kind {
        let source = if let Some(source) = value["text"].as_str().filter(|s| s.len() <= MAX_BYTES) {
            Some(source.to_owned())
        } else {
            value["blob"]
                .as_str()
                .filter(|s| s.len() <= MAX_BYTES.div_ceil(3) * 4)
                .and_then(|s| STANDARD.decode(s).ok())
                .and_then(|bytes| String::from_utf8(bytes).ok())
        };
        if let Some(source) = source {
            push(
                previews,
                Preview {
                    kind,
                    source,
                    uri: uri.filter(|_| kind == Kind::McpUi).map(str::to_owned),
                },
            );
        }
    } else if !matches!(value["type"].as_str(), Some("image" | "resource_link")) {
        if let Some(text) = value.get("text") {
            visit(text, previews, depth + 1, remaining);
        }
    }
    for key in [
        "resource",
        "contents",
        "content",
        "structuredContent",
        "result",
        "Ok",
        "output",
        "contentItems",
        "rawOutput",
    ] {
        if let Some(nested) = value.get(key) {
            visit(nested, previews, depth + 1, remaining);
        }
    }
    if let Some(uri) = uri.or_else(|| {
        value
            .pointer("/_meta/ui/resourceUri")
            .and_then(Value::as_str)
    }) {
        push(
            previews,
            Preview {
                kind: Kind::McpUi,
                source: String::new(),
                uri: Some(uri.into()),
            },
        );
    }
}

pub fn tool_event(turn_id: &str, item_id: &str, value: &Value) -> Option<crate::agent::AgentEvent> {
    let previews = from_tool(value);
    (!previews.is_empty()).then(|| crate::agent::AgentEvent::OutputPreviews {
        turn_id: turn_id.into(),
        item_id: item_id.into(),
        previews,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn detects_closed_fences_and_internal_links() {
        let found = from_text(
            "Start\n\n```mermaid\ngraph LR\nA --> B\n```\n\n```svg\n<svg/>\n```\n\n```html\n<h1>Hello</h1>\n```\n\n[App](ui://server/view)\n\n```chart\n{}",
        );
        assert_eq!(
            found.iter().map(|p| p.kind).collect::<Vec<_>>(),
            [Kind::Mermaid, Kind::Svg, Kind::Html, Kind::McpUi]
        );
        assert!(from_text("`ui://server/view`").is_empty());
        assert!(from_text("```text\nui://server/view\n```").is_empty());
        assert_eq!(
            from_text("Render this: ui://server/view.")[0].kind,
            Kind::McpUi
        );
        assert_eq!(
            from_text("A mockup follows.\n\n<div><h1>Report</h1></div>")[0].kind,
            Kind::Html
        );
    }

    #[test]
    fn reads_resource_content_and_prefers_body_over_reference() {
        let found = from_tool(&json!({"result":{"Ok":{"content":[
            {"type":"resource_link","uri":"ui://server/app"},
            {"type":"resource","resource":{"uri":"ui://server/app","mimeType":"text/html;profile=mcp-app",
                "blob": STANDARD.encode("<button>Open</button>")}},
            {"type":"text","text":"```chartjs\n{}\n```"},
            {"type":"resource_link","uri":"file:///etc/passwd"}
        ]}}}));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].source, "<button>Open</button>");
        assert_eq!(found[0].kind, Kind::McpUi);
        assert_eq!(from_tool(&json!({"type":"text","text":"ui://server/app"}))[0].kind, Kind::McpUi);
    }

    #[test]
    fn plain_tool_output_does_not_create_preview_cards() {
        for text in [
            "```html\n<h1>README</h1>\n```",
            "<svg><rect width='42' height='42'/></svg>",
            "The project README mentions ui://server/app.",
            r#"{"mimeType":"text/html","text":"<h1>README</h1>"}"#,
        ] {
            assert!(from_tool(&json!({"content":[{"type":"text","text":text}]})).is_empty());
            assert!(from_tool(&json!({"output":text})).is_empty());
        }
    }

    #[test]
    fn enforces_payload_and_count_limits() {
        let huge = "x".repeat(MAX_BYTES + 1);
        assert!(from_text(&format!("```svg\n{huge}\n```")).is_empty());
        assert!(from_tool(&json!({"mimeType":"text/html","text":huge})).is_empty());
        let payloads = (0..20)
            .map(|i| json!({"uri":format!("ui://server/{i}")}))
            .collect::<Vec<_>>();
        assert_eq!(from_tool(&json!(payloads)).len(), MAX_PREVIEWS);
    }
}

#[cfg(test)]
mod replay_tests {
    use super::*;
    use crate::{
        agent::{AgentEvent, ThreadEvent, ThreadId},
        session::TurnItem,
    };
    use serde_json::json;

    #[test]
    fn tool_resource_survives_journal_and_turn_replay() {
        let dir = tempfile::tempdir().unwrap();
        let turn_id = "turn".to_owned();
        let payload = json!({"content":[{"type":"resource","resource":{
            "mimeType":"text/html;profile=mcp-app","uri":"ui://test/report","text":"<h1>Report</h1>"
        }}]});
        let output = tool_event(&turn_id, "call", &payload).unwrap();
        let events = [AgentEvent::TurnStarted { turn_id }, output.clone(), output];
        for (index, event) in events.into_iter().enumerate() {
            crate::events::append(
                dir.path(),
                &ThreadEvent {
                    thread_id: ThreadId("preview".into()),
                    seq: index as u64 + 1,
                    at_ms: 42,
                    event,
                },
            )
            .unwrap();
        }
        let session = crate::event_replay::replay(dir.path(), "preview").unwrap();
        assert!(matches!(session.turns[0].items.as_slice(),
            [TurnItem::OutputPreviews { previews }] if *previews == from_tool(&payload)));
    }

    #[test]
    fn preview_interface_labels_translate() {
        use crate::{i18n::ui_label, ui_prefs::UiLanguage::En};
        for (ja, en) in [
            ("プレビューを開く", "Open preview"),
            ("プレビューを閉じる", "Close preview"),
            ("プレビューを読み込み中", "Loading preview"),
            ("ソースを見る", "View source"),
            (
                "プレビューを表示できませんでした",
                "Could not display the preview",
            ),
            ("下書きに追加", "Add to draft"),
            ("下書きに追加しました", "Added to draft"),
            ("下書きに追加できませんでした", "Could not add to draft"),
        ] {
            assert_eq!(ui_label(En, ja), en);
        }
    }
}
