//! Code reading helpers shared by preview panes and detached windows.

pub(in crate::root) mod highlight;

#[allow(unused_imports)]
pub(in crate::root) use highlight::{
    HighlightedLines, LineTokens, MAX_HIGHLIGHT_LINE_BYTES, TokenKind, extract_document_symbols,
    fast_fallback_line, highlight_document, token_highlight_style,
};
