//! Code reading helpers shared by preview panes and detached windows.

pub(in crate::root) mod highlight;
pub(in crate::root) mod lsp_ui;
pub(in crate::root) mod store;
mod view;

#[cfg(test)]
mod tests;

#[allow(unused_imports)]
pub(in crate::root) use highlight::{
    HighlightedLines, LineTokens, MAX_HIGHLIGHT_LINE_BYTES, TokenKind, extract_document_symbols,
    fast_fallback_line, highlight_document, token_highlight_style,
};
#[allow(unused_imports)]
pub(in crate::root) use lsp_ui::{
    LspBadgeInfo, LspPopover, LspQueryContext, LspUiState, render_lsp_badge,
};
#[allow(unused_imports)]
pub(in crate::root) use store::{
    ActiveLocationSlot, CodeReaderStore, JumpStack, LineRangeSelection, MAX_JUMP_STACK, PaneId,
    ReaderLayout, ReaderPane, ReaderTab, SplitAxis, line_token_highlights,
};
