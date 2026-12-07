//! Data exchanged with the development preview. A page can only report observations.

use std::collections::BTreeMap;
use std::fmt::Write;

use serde::Deserialize;

pub(crate) const ID: &str = ":development-preview";
pub(crate) const BAD_URL: &str = "HTTP または HTTPS の URL を入力してください";
pub(crate) const BAD_CSS: &str = "CSS を適用できませんでした";
pub(crate) const PROPERTIES: &[&str] = &[
    "color",
    "background",
    "background-color",
    "opacity",
    "margin",
    "margin-top",
    "margin-right",
    "margin-bottom",
    "margin-left",
    "padding",
    "padding-top",
    "padding-right",
    "padding-bottom",
    "padding-left",
    "font-size",
    "font-weight",
    "font-family",
    "line-height",
    "letter-spacing",
    "text-align",
    "text-decoration",
    "border",
    "border-color",
    "border-width",
    "border-style",
    "border-radius",
    "outline",
    "box-shadow",
    "display",
    "visibility",
    "width",
    "height",
    "min-width",
    "max-width",
    "min-height",
    "max-height",
    "gap",
    "row-gap",
    "column-gap",
    "align-items",
    "justify-content",
    "flex-direction",
    "grid-template-columns",
    "transform",
];

pub(crate) fn url(raw: &str) -> Result<String, &'static str> {
    let raw = raw.trim();
    let Some((scheme, authority)) = raw.split_once("://") else {
        return Err(BAD_URL);
    };
    if !(scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
        || authority.starts_with('/')
        || raw.len() > 8192
        || raw.contains('\\')
        || raw.chars().any(char::is_control)
    {
        return Err(BAD_URL);
    }
    hisyocode_core::sidebar_plugins::validate_web_url(raw).map_err(|_| BAD_URL)
}

pub(crate) type Declarations = BTreeMap<String, String>;
pub(crate) type Css = Vec<(String, String)>;
pub(crate) type StyleChanges = BTreeMap<String, [String; 2]>;

fn safe_property(property: &str) -> bool {
    property.len() <= 64
        && property.starts_with(|ch: char| ch.is_ascii_lowercase())
        && property
            .bytes()
            .all(|ch| ch.is_ascii_lowercase() || ch == b'-')
        && !matches!(property, "behavior" | "src")
}

pub(crate) fn declarations(raw: &str) -> Option<Css> {
    if raw.len() > 4096 {
        return None;
    }
    let mut result = Css::new();
    for declaration in raw
        .split(';')
        .map(str::trim)
        .filter(|part| !part.is_empty())
    {
        let (property, value) = declaration.split_once(':')?;
        let property = property.trim().to_ascii_lowercase();
        let value = value.trim();
        if !safe_property(&property) || !safe_value(value) {
            return None;
        }
        result.push((property, value.to_owned()));
    }
    (!result.is_empty()).then_some(result)
}

fn safe_value(value: &str) -> bool {
    const FUNCTIONS: &[&str] = &[
        "rgb",
        "rgba",
        "hsl",
        "hsla",
        "oklch",
        "oklab",
        "color",
        "color-mix",
        "calc",
        "min",
        "max",
        "clamp",
        "repeat",
        "minmax",
        "fit-content",
        "translate",
        "translatex",
        "translatey",
        "scale",
        "rotate",
        "skew",
    ];
    if value.is_empty()
        || value.len() > 256
        || !value.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(
                    ch,
                    ' ' | '\t'
                        | '#'
                        | '%'
                        | '.'
                        | ','
                        | '-'
                        | '+'
                        | '*'
                        | '/'
                        | '('
                        | ')'
                        | '\''
                        | '"'
                )
        })
        || value.contains("/*")
    {
        return false;
    }
    value.match_indices('(').all(|(offset, _)| {
        let prefix = &value[..offset];
        let function = prefix
            .rsplit(|ch: char| !(ch.is_ascii_alphanumeric() || ch == '-'))
            .next()
            .unwrap_or_default();
        FUNCTIONS.contains(&function.to_ascii_lowercase().as_str())
    })
}

pub(crate) enum Script<'a> {
    Pick {
        token: u64,
        accent: u32,
    },
    Cancel,
    Trial {
        token: u64,
        request: u64,
        css: &'a Css,
    },
}

pub(crate) fn script(command: Script<'_>) -> String {
    match command {
        Script::Pick { token, accent } => format!(
            "({})({token}, {}, {});",
            include_str!("preview_inspector.js"),
            serde_json::to_string(PROPERTIES).expect("property names serialize"),
            serde_json::to_string(&format!("#{:06x}", accent & 0xffffff))
                .expect("color serializes"),
        ),
        Script::Cancel => "window.__hisyocodePreview?.close();".into(),
        Script::Trial {
            token,
            request,
            css,
        } => format!(
            "window.__hisyocodePreview?.trial({token}, {request}, {});",
            serde_json::to_string(css).expect("declarations serialize"),
        ),
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Rect {
    fn valid(&self) -> bool {
        self.width >= 0.0
            && self.height >= 0.0
            && [self.x, self.y, self.width, self.height]
                .iter()
                .all(|v| v.is_finite())
    }
}

impl std::fmt::Display for Rect {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "x={:.0}, y={:.0}, {:.0} × {:.0} px",
            self.x, self.y, self.width, self.height
        )
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Observation {
    Element {
        selector: String,
        tag: String,
        text: String,
        rect: Rect,
        computed: Declarations,
    },
    Range {
        rect: Rect,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Message {
    Cancelled {
        token: u64,
    },
    Selected {
        token: u64,
        url: String,
        target: Observation,
    },
    Trial {
        token: u64,
        request: u64,
        changes: Option<StyleChanges>,
    },
}

pub(crate) const MAX_MESSAGE: usize = 24 * 1024;

pub(crate) fn parse(raw: &str) -> Option<Message> {
    if raw.len() > MAX_MESSAGE {
        return None;
    }
    let message = serde_json::from_str(raw).ok()?;
    let valid_styles = |styles: &Declarations| {
        styles
            .iter()
            .all(|(key, value)| PROPERTIES.contains(&key.as_str()) && value.len() <= 512)
    };
    let valid = match &message {
        Message::Cancelled { .. } => true,
        Message::Selected {
            url: address,
            target,
            ..
        } => {
            url(address).is_ok()
                && match target {
                    Observation::Element {
                        selector,
                        tag,
                        text,
                        rect,
                        computed,
                    } => {
                        !selector.is_empty()
                            && selector.len() <= 2048
                            && tag.len() <= 128
                            && text.len() <= 2048
                            && rect.valid()
                            && valid_styles(computed)
                    }
                    Observation::Range { rect } => rect.valid(),
                }
        }
        Message::Trial { changes, .. } => changes.as_ref().is_none_or(|changes| {
            changes.iter().all(|(key, values)| {
                safe_property(key) && values.iter().all(|value| value.len() <= 512)
            })
        }),
    };
    valid.then_some(message)
}

pub(crate) fn draft_block(
    url: &str,
    target: &Observation,
    comment: &str,
    changes: &StyleChanges,
    label: impl Fn(&'static str) -> &'static str,
) -> String {
    let mut block = format!("### {}\n{}\n", label("開発プレビュー"), url);
    match target {
        Observation::Element {
            selector,
            tag,
            text,
            rect,
            ..
        } => {
            let tag: String = tag
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':'))
                .collect();
            let _ = writeln!(block, "{} {selector:?} (<{tag}>, {rect})", label("要素"));
            if !text.is_empty() {
                let _ = writeln!(block, "{} {text:?}", label("抜粋"));
            }
        }
        Observation::Range { rect } => {
            let _ = writeln!(block, "{} ({rect})", label("範囲"));
        }
    }
    if matches!(target, Observation::Element { .. }) {
        for (key, [before, after]) in changes {
            if before != after {
                let _ = writeln!(block, "- {key}: {before:?} → {after:?}");
            }
        }
    }
    if !comment.trim().is_empty() {
        let _ = write!(block, "\n{}", comment.trim());
    }
    block.trim_end().to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn draft_formats_the_tag_with_only_safe_single_line_characters() {
        let target = Observation::Element {
            selector: "#target".into(),
            tag: "svg:my-\r\n<Widget>_2\t\0\u{2028}".into(),
            text: String::new(),
            rect: Rect {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 2.0,
            },
            computed: Declarations::new(),
        };
        let draft = draft_block("http://localhost", &target, "", &StyleChanges::new(), |label| {
            label
        });
        assert_eq!(
            draft,
            "### 開発プレビュー\nhttp://localhost\n要素 \"#target\" (<svg:my-Widget_2>, x=0, y=0, 1 × 2 px)"
        );
    }

    #[test]
    fn preview_requires_an_explicit_http_url_and_refuses_credentials() {
        for address in [
            "http://localhost:5173/a?b=c",
            "https://example.org",
            "http://[::1]:3000",
        ] {
            assert_eq!(url(address), Ok(address.to_owned()));
        }
        for address in [
            "javascript:alert(1)",
            "file:///tmp/x",
            "data:text/html,hello",
            "ftp://localhost",
            "localhost:3000",
            "http:///localhost",
            "https://user:pass@example.org",
            "https://example.org\\path",
            "https://exa\nmple.org",
        ] {
            assert_eq!(url(address), Err(BAD_URL), "{address}");
        }
    }

    #[test]
    fn trial_serializes_values_as_data_and_pick_uses_theme_accent() {
        let css = declarations(r#"font-family: "A B"; margin: calc(2px + 1%);"#).unwrap();
        let generated = script(Script::Trial {
            token: 4,
            request: 9,
            css: &css,
        });
        let payload = generated
            .strip_prefix("window.__hisyocodePreview?.trial(4, 9, ")
            .unwrap()
            .strip_suffix(");")
            .unwrap();
        assert_eq!(serde_json::from_str::<Css>(payload).unwrap(), css);
        assert!(generated.contains(r#"\"A B\""#));
        let pick = script(Script::Pick {
            token: 2,
            accent: 0x123456,
        });
        assert!(pick.contains("document.elementFromPoint"));
        assert!(pick.ends_with(r##""#123456");"##));
    }

    #[test]
    fn css_rejects_resource_loading_and_rule_syntax() {
        for css in [
            "background: url(https://example.org)",
            "background: u\\72l(foo)",
            "background: image-set('foo' 1x)",
            "background: var(--page-image)",
            "color: red !important",
            "body { color: red }",
            "color: red; display: ",
            "color: r/**/ed",
            "--x: red",
            "behavior: url(x)",
        ] {
            assert!(declarations(css).is_none(), "{css}");
        }
        let css =
            declarations("COLOR: rgb(10 20 30 / 75%); display: grid; gap: clamp(4px, 1vw, 16px)")
                .unwrap();
        assert_eq!(css[0], ("color".into(), "rgb(10 20 30 / 75%)".into()));
        assert_eq!(css[1], ("display".into(), "grid".into()));
        assert_eq!(
            declarations("object-fit: cover").unwrap()[0],
            ("object-fit".into(), "cover".into())
        );
        let order = declarations("margin-left: 8px; margin: 0; margin-left: 16px").unwrap();
        assert_eq!(
            order
                .iter()
                .map(|(name, _)| name.as_str())
                .collect::<Vec<_>>(),
            ["margin-left", "margin", "margin-left"]
        );
    }

    #[test]
    fn parses_preview_reports_and_formats_annotation_with_changed_values() {
        let selected = r##"{"event":"selected","token":7,"url":"http://localhost:5173","target":{"kind":"element","selector":"#hero","tag":"section","text":"Hello","rect":{"x":12,"y":34,"width":120,"height":80},"computed":{"color":"red","display":"block"}}}"##;
        let Some(Message::Selected {
            token: 7,
            url,
            target,
        }) = parse(selected)
        else {
            panic!("element")
        };
        let Some(Message::Trial {
            token: 7,
            request: 1,
            changes: Some(changes),
        }) = parse(
            r#"{"event":"trial","token":7,"request":1,"changes":{"color":["red","blue"],"display":["block","block"]}}"#,
        )
        else {
            panic!("trial")
        };
        let draft = draft_block(&url, &target, "色を確認", &changes, |label| label);
        assert!(draft.contains(r##"要素 "#hero" (<section>, x=12, y=34, 120 × 80 px)"##));
        assert!(draft.contains(r#"抜粋 "Hello""#));
        assert!(draft.contains(r#"- color: "red" → "blue""#));
        assert!(!draft.contains("display"));
        assert!(draft.ends_with("\n\n色を確認"));

        let range = r#"{"event":"selected","token":8,"url":"https://example.org","target":{"kind":"range","rect":{"x":0,"y":1,"width":4,"height":8}}}"#;
        let Some(Message::Selected {
            token: 8,
            url,
            target,
        }) = parse(range)
        else {
            panic!("range")
        };
        assert!(
            draft_block(&url, &target, "", &changes, |label| label)
                .contains("範囲 (x=0, y=1, 4 × 8 px)")
        );
        assert!(parse(&range.replace(r#""width":4"#, r#""width":-4"#)).is_none());
        assert!(parse(&range.replace("https://example.org", "file:///tmp")).is_none());
        assert!(parse(r#"{"event":"send","token":7,"text":"do anything"}"#).is_none());
        assert!(parse(&"x".repeat(MAX_MESSAGE + 1)).is_none());
    }
}
