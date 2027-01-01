//! Tree-sitter syntax highlighting, fast single-line fallback, and document symbol extraction.

use std::ops::Range;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use gpui::{HighlightStyle, rgb};
use hisyocode_core::lsp::LspSymbol;
use smallvec::SmallVec;
use tree_sitter::{Node, Parser, Query, QueryCursor, StreamingIterator, Tree};

use crate::theme::Theme;

/// Lines longer than this (in UTF-8 bytes) skip tokenization so minified files stay fast.
pub const MAX_HIGHLIGHT_LINE_BYTES: usize = 1_000;

/// Semantic token category mapped to `Theme` colors at render time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenKind {
    Comment,
    String,
    Keyword,
    Type,
    Function,
    Number,
    Property,
    Operator,
    Constant,
    Macro,
    Attribute,
}

/// One highlighted byte range within a line.
type Token = (Range<u32>, TokenKind);

/// Non-overlapping, ascending byte ranges within a single line.
pub type LineTokens = SmallVec<[Token; 8]>;

/// Immutable per-line token snapshot produced off the UI thread.
///
/// Stored as CSR (compressed sparse rows): all tokens live in one flat buffer and
/// `line_offsets[i]..line_offsets[i + 1]` selects line `i`, so empty lines cost only one offset.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct HighlightedLines(Arc<HighlightedLinesInner>);

#[derive(Default, PartialEq, Eq)]
struct HighlightedLinesInner {
    tokens: Box<[Token]>,
    /// `len = lines + 1`, or empty when there are no lines.
    line_offsets: Box<[u32]>,
}

impl HighlightedLines {
    /// Build from per-line token lists (each strictly ascending and non-overlapping).
    #[cfg(test)]
    pub fn from_lines<I, L>(lines: I) -> Self
    where
        I: IntoIterator<Item = L>,
        L: AsRef<[Token]>,
    {
        let lines = lines.into_iter();
        let mut builder = LinesBuilder::with_lines(lines.size_hint().0);
        for line in lines {
            builder.tokens.extend_from_slice(line.as_ref());
            builder.end_line();
        }
        builder.finish()
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.0.line_offsets.len().saturating_sub(1)
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Tokens of line `idx`, or `None` when out of range.
    pub fn get(&self, idx: usize) -> Option<&[Token]> {
        let start = *self.0.line_offsets.get(idx)? as usize;
        let end = *self.0.line_offsets.get(idx.checked_add(1)?)? as usize;
        self.0.tokens.get(start..end)
    }

    /// Tokens of line `idx`; empty when out of range.
    #[cfg(test)]
    pub fn line(&self, idx: usize) -> &[Token] {
        self.get(idx).unwrap_or(&[])
    }

    pub fn iter(&self) -> impl ExactSizeIterator<Item = &[Token]> + DoubleEndedIterator + '_ {
        self.0
            .line_offsets
            .windows(2)
            .map(|w| &self.0.tokens[w[0] as usize..w[1] as usize])
    }
}

impl std::fmt::Debug for HighlightedLines {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

/// Appends lines straight into the CSR buffers without per-line allocations.
struct LinesBuilder {
    tokens: Vec<Token>,
    line_offsets: Vec<u32>,
}

impl LinesBuilder {
    fn with_lines(lines: usize) -> Self {
        let mut line_offsets = Vec::with_capacity(lines + 1);
        line_offsets.push(0);
        Self {
            tokens: Vec::new(),
            line_offsets,
        }
    }

    /// Close the current line; tokens pushed since the previous call belong to it.
    fn end_line(&mut self) {
        self.line_offsets.push(self.tokens.len() as u32);
    }

    fn finish(self) -> HighlightedLines {
        if self.line_offsets.len() <= 1 {
            return HighlightedLines::default();
        }
        HighlightedLines(Arc::new(HighlightedLinesInner {
            tokens: self.tokens.into_boxed_slice(),
            line_offsets: self.line_offsets.into_boxed_slice(),
        }))
    }
}

/// Minified or generated text: no line within `MAX_HIGHLIGHT_LINE_BYTES`, or over-limit lines
/// hold more than 80% of the bytes. Such files skip tree-sitter parsing entirely.
fn looks_minified(line_lens: impl IntoIterator<Item = usize>) -> bool {
    let mut short_lines = 0usize;
    let mut long_bytes = 0usize;
    let mut total_bytes = 0usize;
    for len in line_lens {
        total_bytes += len;
        if len > MAX_HIGHLIGHT_LINE_BYTES {
            long_bytes += len;
        } else {
            short_lines += 1;
        }
    }
    short_lines == 0 || long_bytes * 5 > total_bytes * 4
}

fn text_looks_minified(text: &str) -> bool {
    looks_minified(text.split('\n').map(|line| line.trim_end_matches('\r').len()))
}

/// Map a semantic token kind to a GPUI `HighlightStyle` using only `Theme` colors.
pub fn token_highlight_style(kind: TokenKind, theme: &Theme) -> HighlightStyle {
    let color = match kind {
        TokenKind::Comment => theme.fg[2],
        TokenKind::String => theme.success,
        TokenKind::Keyword => theme.accent,
        TokenKind::Type => theme.info,
        TokenKind::Function => theme.done,
        TokenKind::Number => theme.warn,
        TokenKind::Property => theme.fg[1],
        TokenKind::Operator => theme.fg[1],
        TokenKind::Constant => theme.warn,
        TokenKind::Macro => theme.accent,
        TokenKind::Attribute => theme.info,
    };
    HighlightStyle {
        color: Some(rgb(color).into()),
        ..Default::default()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Lang {
    Rust,
    TypeScript,
    Tsx,
    JavaScript,
    Jsx,
    Go,
    Python,
    C,
    Cpp,
    Json,
    Toml,
    Yaml,
    Bash,
}

impl Lang {
    fn from_path(path: &Path) -> Option<Self> {
        let ext = path.extension()?.to_str()?.to_ascii_lowercase();
        let lang = match ext.as_str() {
            "rs" => Self::Rust,
            "ts" | "mts" | "cts" => Self::TypeScript,
            "tsx" => Self::Tsx,
            "js" | "mjs" | "cjs" => Self::JavaScript,
            "jsx" => Self::Jsx,
            "go" => Self::Go,
            "py" | "pyi" | "pyw" => Self::Python,
            "c" | "h" => Self::C,
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" => Self::Cpp,
            "json" | "jsonc" => Self::Json,
            "toml" => Self::Toml,
            "yml" | "yaml" => Self::Yaml,
            "sh" | "bash" | "zsh" => Self::Bash,
            _ => return None,
        };
        Some(lang)
    }

    fn language(self) -> tree_sitter::Language {
        match self {
            Self::Rust => tree_sitter_rust::LANGUAGE.into(),
            Self::TypeScript => tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into(),
            Self::Tsx => tree_sitter_typescript::LANGUAGE_TSX.into(),
            Self::JavaScript | Self::Jsx => tree_sitter_javascript::LANGUAGE.into(),
            Self::Go => tree_sitter_go::LANGUAGE.into(),
            Self::Python => tree_sitter_python::LANGUAGE.into(),
            Self::C => tree_sitter_c::LANGUAGE.into(),
            Self::Cpp => tree_sitter_cpp::LANGUAGE.into(),
            Self::Json => tree_sitter_json::LANGUAGE.into(),
            Self::Toml => tree_sitter_toml_ng::LANGUAGE.into(),
            Self::Yaml => tree_sitter_yaml::LANGUAGE.into(),
            Self::Bash => tree_sitter_bash::LANGUAGE.into(),
        }
    }

    fn highlight_query(self) -> Option<&'static CompiledQuery> {
        static RUST: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static TS: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static TSX: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static JS: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static JSX: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static GO: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static PY: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static C: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static CPP: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static JSON: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static TOML: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static YAML: OnceLock<Option<CompiledQuery>> = OnceLock::new();
        static BASH: OnceLock<Option<CompiledQuery>> = OnceLock::new();

        let slot = match self {
            Self::Rust => &RUST,
            Self::TypeScript => &TS,
            Self::Tsx => &TSX,
            Self::JavaScript => &JS,
            Self::Jsx => &JSX,
            Self::Go => &GO,
            Self::Python => &PY,
            Self::C => &C,
            Self::Cpp => &CPP,
            Self::Json => &JSON,
            Self::Toml => &TOML,
            Self::Yaml => &YAML,
            Self::Bash => &BASH,
        };
        slot.get_or_init(|| compile_query(self)).as_ref()
    }
}

struct CompiledQuery {
    query: Query,
    capture_kinds: Vec<Option<TokenKind>>,
}

fn compile_query(lang: Lang) -> Option<CompiledQuery> {
    let language = lang.language();
    let candidates: &[String] = match lang {
        Lang::Rust => &[
            format!(
                "{}\n[(integer_literal) (float_literal)] @number\n",
                tree_sitter_rust::HIGHLIGHTS_QUERY
            ),
            tree_sitter_rust::HIGHLIGHTS_QUERY.to_owned(),
        ],
        Lang::TypeScript => &[
            format!(
                "{}\n{}",
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_typescript::HIGHLIGHTS_QUERY
            ),
            tree_sitter_typescript::HIGHLIGHTS_QUERY.to_owned(),
        ],
        Lang::Tsx => &[
            format!(
                "{}\n{}\n{}",
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_javascript::JSX_HIGHLIGHT_QUERY,
                tree_sitter_typescript::HIGHLIGHTS_QUERY
            ),
            format!(
                "{}\n{}",
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_typescript::HIGHLIGHTS_QUERY
            ),
            tree_sitter_typescript::HIGHLIGHTS_QUERY.to_owned(),
        ],
        Lang::JavaScript => &[tree_sitter_javascript::HIGHLIGHT_QUERY.to_owned()],
        Lang::Jsx => &[
            format!(
                "{}\n{}",
                tree_sitter_javascript::HIGHLIGHT_QUERY,
                tree_sitter_javascript::JSX_HIGHLIGHT_QUERY
            ),
            tree_sitter_javascript::HIGHLIGHT_QUERY.to_owned(),
        ],
        Lang::Go => &[tree_sitter_go::HIGHLIGHTS_QUERY.to_owned()],
        Lang::Python => &[tree_sitter_python::HIGHLIGHTS_QUERY.to_owned()],
        Lang::C => &[tree_sitter_c::HIGHLIGHT_QUERY.to_owned()],
        Lang::Cpp => &[
            format!(
                "{}\n{}",
                tree_sitter_c::HIGHLIGHT_QUERY,
                tree_sitter_cpp::HIGHLIGHT_QUERY
            ),
            tree_sitter_cpp::HIGHLIGHT_QUERY.to_owned(),
        ],
        Lang::Json => &[tree_sitter_json::HIGHLIGHTS_QUERY.to_owned()],
        Lang::Toml => &[tree_sitter_toml_ng::HIGHLIGHTS_QUERY.to_owned()],
        Lang::Yaml => &[tree_sitter_yaml::HIGHLIGHTS_QUERY.to_owned()],
        Lang::Bash => &[tree_sitter_bash::HIGHLIGHT_QUERY.to_owned()],
    };

    let query = candidates
        .iter()
        .find_map(|source| Query::new(&language, source).ok())?;
    let capture_kinds = query
        .capture_names()
        .iter()
        .map(|name| map_capture_name(name))
        .collect();
    Some(CompiledQuery {
        query,
        capture_kinds,
    })
}

fn map_capture_name(name: &str) -> Option<TokenKind> {
    if name == "string.special.key" {
        return Some(TokenKind::Property);
    }
    if name == "function.macro" || name.starts_with("function.macro.") {
        return Some(TokenKind::Macro);
    }
    if name == "variable.builtin" || name.starts_with("variable.builtin.") {
        return Some(TokenKind::Keyword);
    }
    let root = name.split('.').next().unwrap_or(name);
    match root {
        "comment" => Some(TokenKind::Comment),
        "string" | "escape" => Some(TokenKind::String),
        "keyword" => Some(TokenKind::Keyword),
        "type" | "constructor" | "tag" => Some(TokenKind::Type),
        "function" => Some(TokenKind::Function),
        "number" => Some(TokenKind::Number),
        "property" | "label" => Some(TokenKind::Property),
        "operator" => Some(TokenKind::Operator),
        "constant" | "boolean" => Some(TokenKind::Constant),
        "attribute" => Some(TokenKind::Attribute),
        _ => None,
    }
}

#[derive(Clone, Copy)]
struct SpanCandidate {
    line: u32,
    start: u32,
    end: u32,
    kind: TokenKind,
    priority: u8,
    order: u32,
}

fn token_priority(kind: TokenKind) -> u8 {
    match kind {
        TokenKind::Comment => 3,
        TokenKind::String => 1,
        _ => 2,
    }
}

fn parse_tree(lang: Lang, text: &str) -> Option<Tree> {
    let mut parser = Parser::new();
    parser.set_language(&lang.language()).ok()?;
    parser.parse(text, None)
}

/// Highlight every line in `line_ranges` of `text` using tree-sitter when supported,
/// or a lightweight line scanner otherwise (also for minified text, see `looks_minified`).
/// Lines longer than `MAX_HIGHLIGHT_LINE_BYTES` produce empty token lists.
/// Returned spans per line are strictly ascending and non-overlapping.
pub fn highlight_document(path: &Path, text: &str, line_ranges: &[Range<usize>]) -> HighlightedLines {
    if line_ranges.is_empty() {
        return HighlightedLines::default();
    }
    if looks_minified(line_ranges.iter().map(Range::len)) {
        return fallback_document(path, text, line_ranges);
    }
    if let Some(lang) = Lang::from_path(path) {
        if let Some(compiled) = lang.highlight_query() {
            if let Some(tree) = parse_tree(lang, text) {
                return highlight_with_query(tree.root_node(), text, line_ranges, compiled);
            }
        }
    }
    fallback_document(path, text, line_ranges)
}

fn highlight_with_query(
    root: Node<'_>,
    text: &str,
    line_ranges: &[Range<usize>],
    compiled: &CompiledQuery,
) -> HighlightedLines {
    let mut candidates: Vec<SpanCandidate> = Vec::new();
    let mut cursor = QueryCursor::new();
    let mut matches = cursor.matches(&compiled.query, root, text.as_bytes());
    let mut order: u32 = 0;

    while let Some(m) = matches.next() {
        for capture in m.captures {
            let Some(kind) = compiled
                .capture_kinds
                .get(capture.index as usize)
                .copied()
                .flatten()
            else {
                continue;
            };
            let range = capture.node.byte_range();
            let node_start = range.start.min(text.len());
            let node_end = range.end.min(text.len());
            if node_start >= node_end {
                continue;
            }
            let priority = token_priority(kind);
            let mut line_idx = line_ranges.partition_point(|r| r.end <= node_start);
            while line_idx < line_ranges.len() {
                let line = &line_ranges[line_idx];
                if line.start >= node_end {
                    break;
                }
                if line.len() <= MAX_HIGHLIGHT_LINE_BYTES && line.start < line.end {
                    let abs_start = node_start.max(line.start);
                    let abs_end = node_end.min(line.end);
                    if abs_start < abs_end
                        && text.is_char_boundary(abs_start)
                        && text.is_char_boundary(abs_end)
                    {
                        let local_start = abs_start - line.start;
                        let local_end = abs_end - line.start;
                        if local_start < local_end {
                            candidates.push(SpanCandidate {
                                line: line_idx as u32,
                                start: local_start as u32,
                                end: local_end as u32,
                                kind,
                                priority,
                                order,
                            });
                        }
                    }
                }
                line_idx += 1;
            }
            order = order.wrapping_add(1);
        }
    }

    // Group candidates per line; `normalize_line_tokens` re-sorts each group, so order only
    // matters for determinism.
    candidates.sort_unstable_by_key(|s| (s.line, s.order));
    let mut builder = LinesBuilder::with_lines(line_ranges.len());
    let mut accepted = Vec::new();
    let mut groups = candidates.chunk_by_mut(|a, b| a.line == b.line).peekable();
    for line_idx in 0..line_ranges.len() {
        if let Some(group) = groups.next_if(|group| group[0].line as usize == line_idx) {
            normalize_line_tokens(group, &mut accepted, &mut builder.tokens);
        }
        builder.end_line();
    }
    builder.finish()
}

/// Append `start..end` to the current line (which begins at `out[line_start]`),
/// merging with the previous token when it has the same kind and touches it.
fn push_line_token(out: &mut Vec<Token>, line_start: usize, start: u32, end: u32, kind: TokenKind) {
    if start >= end {
        return;
    }
    if let Some((prev_range, _)) = out[line_start..]
        .last_mut()
        .filter(|(r, k)| *k == kind && r.end == start)
    {
        prev_range.end = end;
    } else {
        out.push((start..end, kind));
    }
}

/// Resolve one line's candidate spans into non-overlapping ascending tokens appended to `out`.
/// `accepted` is scratch space reused across lines.
fn normalize_line_tokens(
    spans: &mut [SpanCandidate],
    accepted: &mut Vec<(u32, u32, TokenKind)>,
    out: &mut Vec<Token>,
) {
    let line_start = out.len();
    if let [s] = spans {
        push_line_token(out, line_start, s.start, s.end, s.kind);
        return;
    }

    // Fast path: check if sorting by start yields no overlaps.
    spans.sort_unstable_by_key(|s| (s.start, s.end));
    let has_overlap = spans.windows(2).any(|w| w[0].end > w[1].start);
    if !has_overlap {
        for s in spans.iter() {
            push_line_token(out, line_start, s.start, s.end, s.kind);
        }
        return;
    }

    // General path: comments always win; otherwise narrower (inner AST) spans win over parent spans,
    // and ties on identical ranges prefer more specific token kinds (e.g. JSON key Property over String).
    spans.sort_unstable_by(|a, b| {
        let a_comment = a.kind == TokenKind::Comment;
        let b_comment = b.kind == TokenKind::Comment;
        b_comment
            .cmp(&a_comment)
            .then_with(|| (a.end - a.start).cmp(&(b.end - b.start)))
            .then_with(|| b.priority.cmp(&a.priority))
            .then_with(|| b.order.cmp(&a.order))
            .then_with(|| a.start.cmp(&b.start))
    });

    accepted.clear();
    for span in spans.iter() {
        if span.start >= span.end {
            continue;
        }
        insert_non_overlapping(accepted, span.start, span.end, span.kind);
    }

    for &(start, end, kind) in accepted.iter() {
        push_line_token(out, line_start, start, end, kind);
    }
}

fn insert_non_overlapping(
    accepted: &mut Vec<(u32, u32, TokenKind)>,
    mut start: u32,
    end: u32,
    kind: TokenKind,
) {
    let mut idx = accepted.partition_point(|seg| seg.1 <= start);
    while idx < accepted.len() && start < end {
        let (seg_start, seg_end, _) = accepted[idx];
        if seg_start >= end {
            break;
        }
        if start < seg_start {
            accepted.insert(idx, (start, seg_start, kind));
            idx += 1;
        }
        start = start.max(seg_end);
        idx += 1;
    }
    if start < end {
        accepted.insert(idx, (start, end, kind));
    }
}

#[derive(Clone, Copy)]
struct FallbackSpec {
    line_comment: &'static str,
    block_comment: Option<(&'static str, &'static str)>,
    single_quoted: bool,
    keywords: &'static [&'static str],
}

const PLAIN_FALLBACK_SPEC: FallbackSpec = FallbackSpec {
    line_comment: "",
    block_comment: None,
    single_quoted: false,
    keywords: &[],
};

/// Lowercase file extensions and their fallback scanner settings.
const FALLBACK_SPECS: &[(&[&str], FallbackSpec)] = &[
    (
        &["swift"],
        FallbackSpec {
            line_comment: "//",
            block_comment: Some(("/*", "*/")),
            single_quoted: false,
            keywords: &[
                "as", "async", "await", "break", "case", "class", "continue", "default", "defer",
                "else", "enum", "extension", "false", "for", "func", "guard", "if", "import", "in",
                "init", "let", "nil", "private", "protocol", "public", "return", "self", "Self",
                "static", "struct", "switch", "throw", "throws", "true", "try", "typealias", "var",
                "where", "while",
            ],
        },
    ),
    (
        &["kt", "kts"],
        FallbackSpec {
            line_comment: "//",
            block_comment: Some(("/*", "*/")),
            single_quoted: true,
            keywords: &[
                "as", "break", "by", "class", "companion", "continue", "data", "do", "else", "enum",
                "false", "for", "fun", "if", "import", "in", "interface", "is", "null", "object",
                "override", "package", "private", "protected", "public", "return", "sealed",
                "suspend", "this", "throw", "true", "try", "val", "var", "when", "while",
            ],
        },
    ),
    (
        &["java", "cs", "scala", "dart", "zig"],
        FallbackSpec {
            line_comment: "//",
            block_comment: Some(("/*", "*/")),
            single_quoted: true,
            keywords: &[
                "abstract", "async", "await", "break", "case", "class", "const", "continue",
                "default", "else", "enum", "extends", "false", "final", "fn", "for", "if",
                "implements", "import", "in", "interface", "let", "new", "null", "override",
                "package", "private", "protected", "pub", "public", "return", "static", "struct",
                "switch", "this", "throw", "true", "try", "using", "var", "void", "while",
            ],
        },
    ),
    (
        &["sql", "lua"],
        FallbackSpec {
            line_comment: "--",
            block_comment: Some(("/*", "*/")),
            single_quoted: true,
            keywords: &[
                "and", "as", "begin", "by", "create", "delete", "do", "else", "end", "false",
                "from", "function", "group", "if", "in", "insert", "into", "is", "join", "local",
                "not", "null", "on", "or", "order", "return", "select", "set", "table", "then",
                "true", "update", "values", "where", "AND", "AS", "CREATE", "DELETE", "FROM",
                "GROUP", "IN", "INSERT", "INTO", "JOIN", "NOT", "NULL", "OR", "ORDER", "SELECT",
                "SET", "TABLE", "TRUE", "FALSE", "UPDATE", "VALUES", "WHERE",
            ],
        },
    ),
    (
        &["rb", "pl", "r", "nix", "tf", "hcl", "makefile", "mk"],
        FallbackSpec {
            line_comment: "#",
            block_comment: None,
            single_quoted: true,
            keywords: &[
                "begin", "class", "def", "do", "else", "elsif", "end", "false", "for", "if", "in",
                "let", "module", "nil", "null", "rec", "require", "return", "self", "then", "true",
                "unless", "while", "with",
            ],
        },
    ),
    (
        &["rs"],
        FallbackSpec {
            line_comment: "//",
            block_comment: Some(("/*", "*/")),
            single_quoted: false,
            keywords: &[
                "as", "async", "await", "break", "const", "continue", "else", "enum", "false",
                "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move", "mut",
                "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait",
                "true", "type", "unsafe", "use", "where", "while",
            ],
        },
    ),
    (
        &[
            "js", "jsx", "mjs", "cjs", "ts", "tsx", "mts", "cts", "go", "c", "h", "cpp", "cc",
            "cxx", "hpp", "hh", "hxx",
        ],
        FallbackSpec {
            line_comment: "//",
            block_comment: Some(("/*", "*/")),
            single_quoted: true,
            keywords: &[
                "async", "await", "break", "case", "class", "const", "continue", "default", "else",
                "enum", "export", "false", "for", "func", "function", "if", "import", "interface",
                "let", "new", "nil", "null", "package", "return", "struct", "switch", "this",
                "true", "type", "var", "void", "while",
            ],
        },
    ),
    (
        &["py", "pyi", "pyw", "sh", "bash", "zsh"],
        FallbackSpec {
            line_comment: "#",
            block_comment: None,
            single_quoted: true,
            keywords: &[
                "as", "async", "await", "break", "class", "def", "do", "done", "elif", "else",
                "except", "export", "False", "fi", "for", "from", "function", "if", "import", "in",
                "None", "pass", "return", "then", "True", "try", "while", "with", "yield",
            ],
        },
    ),
    (
        &["toml", "yml", "yaml"],
        FallbackSpec {
            line_comment: "#",
            block_comment: None,
            single_quoted: true,
            keywords: &["false", "null", "true"],
        },
    ),
    (
        &["json", "jsonc"],
        FallbackSpec {
            line_comment: "//",
            block_comment: Some(("/*", "*/")),
            single_quoted: false,
            keywords: &["false", "null", "true"],
        },
    ),
];

/// Resolve the fallback scanner settings without allocating (extensions compare case-insensitively).
fn fallback_spec(path: &Path) -> FallbackSpec {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return PLAIN_FALLBACK_SPEC;
    };
    FALLBACK_SPECS
        .iter()
        .find(|(exts, _)| exts.iter().any(|candidate| ext.eq_ignore_ascii_case(candidate)))
        .map_or(PLAIN_FALLBACK_SPEC, |(_, spec)| *spec)
}

fn fallback_document(path: &Path, text: &str, line_ranges: &[Range<usize>]) -> HighlightedLines {
    let spec = fallback_spec(path);
    let mut in_block_comment = false;
    let mut builder = LinesBuilder::with_lines(line_ranges.len());
    for range in line_ranges {
        let start = range.start.min(text.len());
        let end = range.end.min(text.len());
        if start < end && text.is_char_boundary(start) && text.is_char_boundary(end) {
            let line = &text[start..end];
            if line.len() > MAX_HIGHLIGHT_LINE_BYTES {
                if let Some((open, close)) = spec.block_comment {
                    update_block_comment_state(line, open, close, &mut in_block_comment);
                }
            } else {
                scan_line(line, spec, &mut in_block_comment, &mut builder.tokens);
            }
        }
        builder.end_line();
    }
    builder.finish()
}

fn update_block_comment_state(line: &str, open: &str, close: &str, in_block: &mut bool) {
    let mut idx = 0;
    while idx < line.len() {
        if *in_block {
            if let Some(pos) = line[idx..].find(close) {
                idx += pos + close.len();
                *in_block = false;
            } else {
                break;
            }
        } else if let Some(pos) = line[idx..].find(open) {
            idx += pos + open.len();
            *in_block = true;
        } else {
            break;
        }
    }
}

/// Ultra-light single-line scanner for immediate first-frame rendering.
/// Returns empty tokens for lines longer than `MAX_HIGHLIGHT_LINE_BYTES`.
pub fn fast_fallback_line(path: &Path, line: &str) -> LineTokens {
    if line.is_empty() || line.len() > MAX_HIGHLIGHT_LINE_BYTES {
        return LineTokens::new();
    }
    let spec = fallback_spec(path);
    let mut in_block = false;
    let mut tokens = LineTokens::new();
    scan_line(line, spec, &mut in_block, &mut tokens);
    tokens
}

/// Append one line's tokens (byte offsets local to `line`) to `tokens`.
fn scan_line(
    line: &str,
    spec: FallbackSpec,
    in_block_comment: &mut bool,
    tokens: &mut impl Extend<Token>,
) {
    let bytes = line.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if *in_block_comment {
            if let Some(pos) = spec.block_comment.and_then(|(_, close)| line[i..].find(close)) {
                let close = spec.block_comment.unwrap().1;
                let end = i + pos + close.len();
                tokens.extend([(i as u32..end as u32, TokenKind::Comment)]);
                i = end;
                *in_block_comment = false;
                continue;
            }
            tokens.extend([(i as u32..bytes.len() as u32, TokenKind::Comment)]);
            break;
        }

        if let Some((open, close)) = spec.block_comment.filter(|(open, _)| line[i..].starts_with(open)) {
            let search_from = i + open.len();
            if let Some(pos) = line[search_from..].find(close) {
                let end = search_from + pos + close.len();
                tokens.extend([(i as u32..end as u32, TokenKind::Comment)]);
                i = end;
                continue;
            }
            tokens.extend([(i as u32..bytes.len() as u32, TokenKind::Comment)]);
            *in_block_comment = true;
            break;
        }

        if !spec.line_comment.is_empty() && line[i..].starts_with(spec.line_comment) {
            tokens.extend([(i as u32..bytes.len() as u32, TokenKind::Comment)]);
            break;
        }

        let b = bytes[i];
        if b == b'"' || (b == b'\'' && spec.single_quoted) {
            let quote = b;
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' {
                    i += 1;
                    if i < bytes.len() {
                        i += next_char_len(line, i);
                    }
                    continue;
                }
                if bytes[i] == quote {
                    i += 1;
                    break;
                }
                i += next_char_len(line, i);
            }
            tokens.extend([(start as u32..i as u32, TokenKind::String)]);
            continue;
        }

        if b.is_ascii_digit() {
            let start = i;
            i += 1;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            tokens.extend([(start as u32..i as u32, TokenKind::Number)]);
            continue;
        }

        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &line[start..i];
            if spec.keywords.contains(&ident) {
                let kind = match ident {
                    "true" | "false" | "True" | "False" | "null" | "nil" | "None" => {
                        TokenKind::Constant
                    }
                    _ => TokenKind::Keyword,
                };
                tokens.extend([(start as u32..i as u32, kind)]);
            } else if ident.bytes().next().is_some_and(|c| c.is_ascii_uppercase())
                && ident.bytes().any(|c| c.is_ascii_lowercase())
            {
                tokens.extend([(start as u32..i as u32, TokenKind::Type)]);
            }
            continue;
        }

        i += next_char_len(line, i);
    }
}

fn next_char_len(s: &str, idx: usize) -> usize {
    s[idx..].chars().next().map_or(1, char::len_utf8)
}

/// Extract document symbols using tree-sitter AST when available,
/// or a lightweight line-based scanner for unsupported languages and minified text.
pub fn extract_document_symbols(path: &Path, text: &str) -> Vec<LspSymbol> {
    if text_looks_minified(text) {
        return extract_symbols_fallback(path, text);
    }
    if let Some(lang) = Lang::from_path(path) {
        if let Some(tree) = parse_tree(lang, text) {
            return extract_symbols_from_tree(lang, tree.root_node(), text);
        }
    }
    extract_symbols_fallback(path, text)
}

fn extract_symbols_from_tree(lang: Lang, root: Node<'_>, text: &str) -> Vec<LspSymbol> {
    let mut out = Vec::new();
    let src = text.as_bytes();
    let mut cursor = root.walk();
    for child in root.children(&mut cursor) {
        collect_symbol(lang, child, src, false, &mut out);
    }
    out
}

fn collect_symbol(
    lang: Lang,
    node: Node<'_>,
    src: &[u8],
    in_container: bool,
    out: &mut Vec<LspSymbol>,
) {
    match lang {
        Lang::Rust => collect_rust_symbol(node, src, in_container, out),
        Lang::TypeScript | Lang::Tsx | Lang::JavaScript | Lang::Jsx => {
            collect_js_ts_symbol(lang, node, src, in_container, out);
        }
        Lang::Go => collect_go_symbol(node, src, out),
        Lang::Python => collect_python_symbol(node, src, in_container, out),
        Lang::C | Lang::Cpp => collect_c_cpp_symbol(lang, node, src, in_container, out),
        Lang::Json => {
            if node.kind() == "document" {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    collect_symbol(lang, child, src, false, out);
                }
            } else if node.kind() == "object" && !in_container {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    if child.kind() == "pair" {
                        if let Some(key) = child.child_by_field_name("key") {
                            let name = node_text(key, src).trim_matches('"').to_owned();
                            if !name.is_empty() {
                                out.push(make_symbol(name, None, "property", key, Vec::new()));
                            }
                        }
                    }
                }
            }
        }
        Lang::Toml => {
            if matches!(node.kind(), "table" | "table_array_element") {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    if matches!(child.kind(), "bare_key" | "quoted_key" | "dotted_key") {
                        let name = node_text(child, src).to_owned();
                        if !name.is_empty() {
                            out.push(make_symbol(name, None, "namespace", child, Vec::new()));
                        }
                        break;
                    }
                }
            }
        }
        Lang::Yaml => {
            if matches!(node.kind(), "document" | "block_node" | "block_mapping") {
                let mut cursor = node.walk();
                for child in node.children(&mut cursor) {
                    collect_symbol(lang, child, src, false, out);
                }
            } else if node.kind() == "block_mapping_pair" && !in_container {
                if let Some(key) = node.child_by_field_name("key") {
                    let name = node_text(key, src).trim_matches(['"', '\'']).to_owned();
                    if !name.is_empty() {
                        out.push(make_symbol(name, None, "property", key, Vec::new()));
                    }
                }
            }
        }
        Lang::Bash => {
            if node.kind() == "function_definition" {
                if let Some(name_node) = node.child_by_field_name("name") {
                    let name = node_text(name_node, src).to_owned();
                    if !name.is_empty() {
                        out.push(make_symbol(name, None, "function", name_node, Vec::new()));
                    }
                }
            }
        }
    }
}

fn collect_rust_symbol(
    node: Node<'_>,
    src: &[u8],
    in_container: bool,
    out: &mut Vec<LspSymbol>,
) {
    match node.kind() {
        "function_item" | "function_signature_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let kind = if in_container { "method" } else { "function" };
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    None,
                    kind,
                    name_node,
                    Vec::new(),
                ));
            }
        }
        "struct_item" => push_named_symbol(node, "name", "struct", src, out),
        "enum_item" => push_named_symbol(node, "name", "enum", src, out),
        "type_item" => push_named_symbol(node, "name", "type", src, out),
        "const_item" | "static_item" => push_named_symbol(node, "name", "constant", src, out),
        "macro_definition" => push_named_symbol(node, "name", "macro", src, out),
        "trait_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let children = collect_rust_body(node.child_by_field_name("body"), src);
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    None,
                    "interface",
                    name_node,
                    children,
                ));
            }
        }
        "impl_item" => {
            let Some(ty) = node.child_by_field_name("type") else {
                return;
            };
            let ty_name = node_text(ty, src).to_owned();
            let detail = node
                .child_by_field_name("trait")
                .map(|tr| format!("impl {}", node_text(tr, src)));
            let children = collect_rust_body(node.child_by_field_name("body"), src);
            out.push(make_symbol(ty_name, detail, "class", ty, children));
        }
        "mod_item" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let children = collect_rust_body(node.child_by_field_name("body"), src);
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    None,
                    "module",
                    name_node,
                    children,
                ));
            }
        }
        _ => {}
    }
}

fn collect_rust_body(body: Option<Node<'_>>, src: &[u8]) -> Vec<LspSymbol> {
    let Some(body) = body else {
        return Vec::new();
    };
    let mut children = Vec::new();
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        collect_rust_symbol(child, src, true, &mut children);
    }
    children
}

fn collect_js_ts_symbol(
    lang: Lang,
    node: Node<'_>,
    src: &[u8],
    in_container: bool,
    out: &mut Vec<LspSymbol>,
) {
    match node.kind() {
        "export_statement" => {
            if let Some(decl) = node.child_by_field_name("declaration") {
                collect_js_ts_symbol(lang, decl, src, in_container, out);
            }
        }
        "function_declaration" | "generator_function_declaration" => {
            push_named_symbol(node, "name", "function", src, out);
        }
        "interface_declaration" => push_named_symbol(node, "name", "interface", src, out),
        "type_alias_declaration" => push_named_symbol(node, "name", "type", src, out),
        "enum_declaration" => push_named_symbol(node, "name", "enum", src, out),
        "class_declaration" | "abstract_class_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let mut children = Vec::new();
                if let Some(body) = node.child_by_field_name("body") {
                    let mut cursor = body.walk();
                    for member in body.children(&mut cursor) {
                        if matches!(
                            member.kind(),
                            "method_definition" | "method_signature" | "abstract_method_signature"
                        ) {
                            if let Some(mname) = member.child_by_field_name("name") {
                                children.push(make_symbol(
                                    node_text(mname, src).to_owned(),
                                    None,
                                    "method",
                                    mname,
                                    Vec::new(),
                                ));
                            }
                        }
                    }
                }
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    None,
                    "class",
                    name_node,
                    children,
                ));
            }
        }
        "lexical_declaration" | "variable_declaration" if !in_container => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "variable_declarator" {
                    if let (Some(name_node), Some(value)) = (
                        child.child_by_field_name("name"),
                        child.child_by_field_name("value"),
                    ) {
                        if matches!(value.kind(), "arrow_function" | "function_expression" | "function") {
                            out.push(make_symbol(
                                node_text(name_node, src).to_owned(),
                                None,
                                "function",
                                name_node,
                                Vec::new(),
                            ));
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_go_symbol(node: Node<'_>, src: &[u8], out: &mut Vec<LspSymbol>) {
    match node.kind() {
        "function_declaration" => push_named_symbol(node, "name", "function", src, out),
        "method_declaration" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let detail = node
                    .child_by_field_name("receiver")
                    .map(|r| node_text(r, src).to_owned());
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    detail,
                    "method",
                    name_node,
                    Vec::new(),
                ));
            }
        }
        "type_declaration" => {
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                if child.kind() == "type_spec" {
                    if let Some(name_node) = child.child_by_field_name("name") {
                        let kind = match child.child_by_field_name("type").map(|t| t.kind()) {
                            Some("struct_type") => "struct",
                            Some("interface_type") => "interface",
                            _ => "type",
                        };
                        out.push(make_symbol(
                            node_text(name_node, src).to_owned(),
                            None,
                            kind,
                            name_node,
                            Vec::new(),
                        ));
                    }
                }
            }
        }
        _ => {}
    }
}

fn collect_python_symbol(
    node: Node<'_>,
    src: &[u8],
    in_container: bool,
    out: &mut Vec<LspSymbol>,
) {
    match node.kind() {
        "decorated_definition" => {
            if let Some(def) = node.child_by_field_name("definition") {
                collect_python_symbol(def, src, in_container, out);
            }
        }
        "function_definition" => {
            let kind = if in_container { "method" } else { "function" };
            push_named_symbol(node, "name", kind, src, out);
        }
        "class_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let mut children = Vec::new();
                if let Some(body) = node.child_by_field_name("body") {
                    let mut cursor = body.walk();
                    for child in body.children(&mut cursor) {
                        collect_python_symbol(child, src, true, &mut children);
                    }
                }
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    None,
                    "class",
                    name_node,
                    children,
                ));
            }
        }
        _ => {}
    }
}

fn collect_c_cpp_symbol(
    lang: Lang,
    node: Node<'_>,
    src: &[u8],
    in_container: bool,
    out: &mut Vec<LspSymbol>,
) {
    match node.kind() {
        "function_definition" => {
            if let Some(name_node) = node
                .child_by_field_name("declarator")
                .and_then(find_c_declarator_name)
            {
                let kind = if in_container { "method" } else { "function" };
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    None,
                    kind,
                    name_node,
                    Vec::new(),
                ));
            }
        }
        "struct_specifier" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let children = collect_c_cpp_body(lang, node.child_by_field_name("body"), src);
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    None,
                    "struct",
                    name_node,
                    children,
                ));
            }
        }
        "class_specifier" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let children = collect_c_cpp_body(lang, node.child_by_field_name("body"), src);
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    None,
                    "class",
                    name_node,
                    children,
                ));
            }
        }
        "enum_specifier" => push_named_symbol(node, "name", "enum", src, out),
        "namespace_definition" => {
            if let Some(name_node) = node.child_by_field_name("name") {
                let children = collect_c_cpp_body(lang, node.child_by_field_name("body"), src);
                out.push(make_symbol(
                    node_text(name_node, src).to_owned(),
                    None,
                    "namespace",
                    name_node,
                    children,
                ));
            }
        }
        "type_definition" => {
            if let Some(decl) = node.child_by_field_name("declarator") {
                out.push(make_symbol(
                    node_text(decl, src).to_owned(),
                    None,
                    "type",
                    decl,
                    Vec::new(),
                ));
            }
        }
        _ => {}
    }
}

fn collect_c_cpp_body(lang: Lang, body: Option<Node<'_>>, src: &[u8]) -> Vec<LspSymbol> {
    let Some(body) = body else {
        return Vec::new();
    };
    let mut children = Vec::new();
    let mut cursor = body.walk();
    for child in body.children(&mut cursor) {
        collect_c_cpp_symbol(lang, child, src, true, &mut children);
    }
    children
}

fn find_c_declarator_name(mut node: Node<'_>) -> Option<Node<'_>> {
    loop {
        match node.kind() {
            "identifier" | "field_identifier" | "qualified_identifier" | "destructor_name" => {
                return Some(node);
            }
            "function_declarator" | "pointer_declarator" | "reference_declarator"
            | "parenthesized_declarator" => {
                node = node.child_by_field_name("declarator")?;
            }
            _ => return None,
        }
    }
}

fn push_named_symbol(
    node: Node<'_>,
    field: &str,
    kind: &str,
    src: &[u8],
    out: &mut Vec<LspSymbol>,
) {
    if let Some(name_node) = node.child_by_field_name(field) {
        let name = node_text(name_node, src).to_owned();
        if !name.is_empty() {
            out.push(make_symbol(name, None, kind, name_node, Vec::new()));
        }
    }
}

fn make_symbol(
    name: String,
    detail: Option<String>,
    kind: &str,
    node: Node<'_>,
    children: Vec<LspSymbol>,
) -> LspSymbol {
    let pos = node.start_position();
    LspSymbol {
        name,
        detail,
        kind: kind.to_owned(),
        line: pos.row as u32,
        character: pos.column as u32,
        children,
    }
}

fn node_text<'a>(node: Node<'_>, src: &'a [u8]) -> &'a str {
    node.utf8_text(src).unwrap_or("")
}

fn extract_symbols_fallback(_path: &Path, text: &str) -> Vec<LspSymbol> {
    const PREFIXES: &[(&str, &str)] = &[
        ("func ", "function"),
        ("fun ", "function"),
        ("fn ", "function"),
        ("def ", "function"),
        ("function ", "function"),
        ("class ", "class"),
        ("struct ", "struct"),
        ("enum ", "enum"),
        ("interface ", "interface"),
        ("protocol ", "interface"),
        ("trait ", "interface"),
        ("extension ", "class"),
        ("object ", "class"),
    ];
    let mut out = Vec::new();
    for (line_idx, raw) in text.split('\n').enumerate() {
        let line = raw.trim_end_matches('\r');
        if line.len() > MAX_HIGHLIGHT_LINE_BYTES {
            continue;
        }
        let trimmed = line.trim_start();
        let mut rest = trimmed;
        for modifier in [
            "public ",
            "private ",
            "internal ",
            "fileprivate ",
            "open ",
            "protected ",
            "static ",
            "final ",
            "async ",
            "export ",
            "pub ",
            "suspend ",
            "data ",
            "sealed ",
        ] {
            while let Some(next) = rest.strip_prefix(modifier) {
                rest = next;
            }
        }
        for (prefix, kind) in PREFIXES {
            if let Some(after) = rest.strip_prefix(prefix) {
                let name_end = after
                    .find(|c: char| !c.is_alphanumeric() && c != '_' && c != '.')
                    .unwrap_or(after.len());
                let name = &after[..name_end];
                if !name.is_empty() {
                    let character = line.len() - rest.len() + prefix.len();
                    out.push(LspSymbol {
                        name: name.to_owned(),
                        detail: None,
                        kind: (*kind).to_owned(),
                        line: line_idx as u32,
                        character: character as u32,
                        children: Vec::new(),
                    });
                }
                break;
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line_ranges(text: &str) -> Vec<Range<usize>> {
        let mut ranges = Vec::new();
        let mut start = 0;
        for line in text.split('\n') {
            let end = start + line.trim_end_matches('\r').len();
            ranges.push(start..end);
            start += line.len() + 1;
        }
        ranges
    }

    fn assert_invariants(lines: &HighlightedLines, ranges: &[Range<usize>], text: &str) {
        assert_eq!(lines.len(), ranges.len());
        for (tokens, range) in lines.iter().zip(ranges.iter()) {
            let slice = &text[range.start..range.end];
            if slice.len() > MAX_HIGHLIGHT_LINE_BYTES {
                assert!(
                    tokens.is_empty(),
                    "line > MAX_HIGHLIGHT_LINE_BYTES must produce empty tokens"
                );
                continue;
            }
            let mut prev_end = 0u32;
            for (span, _) in tokens.iter() {
                assert!(span.start < span.end, "empty span: {span:?}");
                assert!(
                    span.start >= prev_end,
                    "overlapping or unsorted span: prev_end={prev_end}, span={span:?}, line={slice:?}"
                );
                assert!(
                    span.end as usize <= slice.len(),
                    "span out of bounds: span={span:?}, len={}",
                    slice.len()
                );
                assert!(slice.is_char_boundary(span.start as usize));
                assert!(slice.is_char_boundary(span.end as usize));
                prev_end = span.end;
            }
        }
    }

    fn has_kind(lines: &HighlightedLines, kind: TokenKind) -> bool {
        lines
            .iter()
            .any(|line| line.iter().any(|(_, k)| *k == kind))
    }

    fn token_text<'a>(
        text: &'a str,
        ranges: &[Range<usize>],
        lines: &HighlightedLines,
        line_idx: usize,
        kind: TokenKind,
    ) -> Vec<&'a str> {
        let base = ranges[line_idx].start;
        lines.line(line_idx)
            .iter()
            .filter(|(_, k)| *k == kind)
            .map(|(r, _)| &text[base + r.start as usize..base + r.end as usize])
            .collect()
    }

    #[test]
    fn all_tree_sitter_queries_compile() {
        for lang in [
            Lang::Rust,
            Lang::TypeScript,
            Lang::Tsx,
            Lang::JavaScript,
            Lang::Jsx,
            Lang::Go,
            Lang::Python,
            Lang::C,
            Lang::Cpp,
            Lang::Json,
            Lang::Toml,
            Lang::Yaml,
            Lang::Bash,
        ] {
            assert!(
                lang.highlight_query().is_some(),
                "highlight query failed to compile for {lang:?}"
            );
        }
    }

    #[test]
    fn highlights_all_supported_languages() {
        let cases: &[(&str, &str, &[TokenKind])] = &[
            (
                "main.rs",
                "#[derive(Debug)]\n/// doc\npub fn add(a: i32, b: i32) -> i32 {\n    let msg = \"hi\";\n    println!(\"{msg}\");\n    a + b + 42\n}",
                &[
                    TokenKind::Attribute,
                    TokenKind::Comment,
                    TokenKind::Keyword,
                    TokenKind::Function,
                    TokenKind::Type,
                    TokenKind::String,
                    TokenKind::Macro,
                    TokenKind::Number,
                ],
            ),
            (
                "app.ts",
                "// comment\ninterface User { name: string }\nexport function greet(u: User): string {\n  const count = 3;\n  return `hi ${u.name}`;\n}",
                &[
                    TokenKind::Comment,
                    TokenKind::Keyword,
                    TokenKind::Function,
                    TokenKind::Type,
                    TokenKind::Property,
                    TokenKind::Number,
                    TokenKind::String,
                ],
            ),
            (
                "view.tsx",
                "export function renderApp(): JSX.Element {\n  const n = 1;\n  return <div className=\"box\">{n}</div>;\n}",
                &[
                    TokenKind::Keyword,
                    TokenKind::Function,
                    TokenKind::Type,
                    TokenKind::String,
                    TokenKind::Number,
                ],
            ),
            (
                "index.js",
                "// note\nfunction sum(a, b) {\n  const label = 'total';\n  return a + b + 10;\n}",
                &[
                    TokenKind::Comment,
                    TokenKind::Keyword,
                    TokenKind::Function,
                    TokenKind::String,
                    TokenKind::Number,
                ],
            ),
            (
                "main.go",
                "package main\n// greet prints\nfunc greet(name string) int {\n    msg := \"hello\"\n    _ = msg\n    return 7\n}",
                &[
                    TokenKind::Comment,
                    TokenKind::Keyword,
                    TokenKind::Function,
                    TokenKind::Type,
                    TokenKind::String,
                    TokenKind::Number,
                ],
            ),
            (
                "script.py",
                "# header\nclass Greeter:\n    def greet(self, name: str) -> str:\n        count = 5\n        return \"hi\"\n",
                &[
                    TokenKind::Comment,
                    TokenKind::Keyword,
                    TokenKind::Type,
                    TokenKind::Function,
                    TokenKind::Number,
                    TokenKind::String,
                ],
            ),
            (
                "main.c",
                "// c comment\nint add(int a, int b) {\n    const char *s = \"ok\";\n    return a + b + 1;\n}",
                &[
                    TokenKind::Comment,
                    TokenKind::Type,
                    TokenKind::Function,
                    TokenKind::Keyword,
                    TokenKind::String,
                    TokenKind::Number,
                ],
            ),
            (
                "main.cpp",
                "// cpp\nclass Box {\npublic:\n    int value() const { return 9; }\n};\nint run() { return 1; }\n",
                &[
                    TokenKind::Comment,
                    TokenKind::Keyword,
                    TokenKind::Type,
                    TokenKind::Function,
                    TokenKind::Number,
                ],
            ),
            (
                "config.json",
                "{\n  \"name\": \"hisyocode\",\n  \"count\": 12,\n  \"enabled\": true\n}",
                &[
                    TokenKind::Property,
                    TokenKind::String,
                    TokenKind::Number,
                    TokenKind::Constant,
                ],
            ),
            (
                "Cargo.toml",
                "# comment\n[package]\nname = \"demo\"\nversion = 1\nenabled = true\n",
                &[
                    TokenKind::Comment,
                    TokenKind::Type,
                    TokenKind::Property,
                    TokenKind::String,
                    TokenKind::Number,
                    TokenKind::Constant,
                ],
            ),
            (
                "ci.yaml",
                "# workflow\nname: build\nretries: 3\nenabled: true\n",
                &[
                    TokenKind::Comment,
                    TokenKind::Property,
                    TokenKind::String,
                    TokenKind::Number,
                    TokenKind::Constant,
                ],
            ),
            (
                "run.sh",
                "#!/usr/bin/env bash\n# run\nfoo() {\n  if [ -n \"hi\" ]; then\n    echo \"hi\"\n  fi\n}\n",
                &[
                    TokenKind::Comment,
                    TokenKind::Function,
                    TokenKind::String,
                    TokenKind::Keyword,
                ],
            ),
        ];

        for (file, text, required) in cases {
            let ranges = line_ranges(text);
            let lines = highlight_document(Path::new(file), text, &ranges);
            assert_invariants(&lines, &ranges, text);
            for kind in *required {
                assert!(
                    has_kind(&lines, *kind),
                    "expected {kind:?} in {file}, got: {lines:?}"
                );
            }
        }
    }

    #[test]
    fn splits_multiline_comments_and_strings() {
        let text = "/* start\n   middle\n   end */\nlet s = \"line1\nline2\nline3\";";
        let ranges = line_ranges(text);
        let lines = highlight_document(Path::new("multi.rs"), text, &ranges);
        assert_invariants(&lines, &ranges, text);
        for idx in 0..3 {
            assert!(
                lines.line(idx).iter().any(|(_, k)| *k == TokenKind::Comment),
                "expected Comment on line {idx}, got {:?}",
                lines.line(idx)
            );
        }
        for idx in 3..6 {
            assert!(
                lines.line(idx).iter().any(|(_, k)| *k == TokenKind::String),
                "expected String on line {idx}, got {:?}",
                lines.line(idx)
            );
        }
    }

    #[test]
    fn skips_minified_lines_over_limit() {
        let long = format!("let x = \"{}\";", "a".repeat(MAX_HIGHLIGHT_LINE_BYTES));
        let text = format!("let ok = 1;\n{long}\nlet after = 2;");
        let ranges = line_ranges(&text);
        let lines = highlight_document(Path::new("min.js"), &text, &ranges);
        assert_invariants(&lines, &ranges, &text);
        assert!(!lines.line(0).is_empty());
        assert!(lines.line(1).is_empty());
        assert!(!lines.line(2).is_empty());
        assert!(fast_fallback_line(Path::new("min.js"), &long).is_empty());
    }

    #[test]
    fn handles_utf8_and_overlapping_template_literals() {
        let text = "const msg = `こんにちは ${getName()} 世界`;\n";
        let ranges = line_ranges(text);
        let lines = highlight_document(Path::new("utf8.ts"), text, &ranges);
        assert_invariants(&lines, &ranges, text);
        let fns = token_text(text, &ranges, &lines, 0, TokenKind::Function);
        assert!(fns.contains(&"getName"), "expected getName fn token, got {fns:?}");
        assert!(has_kind(&lines, TokenKind::String));
    }

    #[test]
    fn fast_fallback_handles_unsupported_languages() {
        let line = "public func greet(_ name: String) { // 日本語コメント";
        let tokens = fast_fallback_line(Path::new("Main.swift"), line);
        assert!(tokens.iter().any(|(_, k)| *k == TokenKind::Keyword));
        assert!(tokens.iter().any(|(_, k)| *k == TokenKind::Type));
        assert!(tokens.iter().any(|(_, k)| *k == TokenKind::Comment));
    }

    #[test]
    fn token_styles_use_theme_colors() {
        let theme = Theme::DARK;
        assert_eq!(
            token_highlight_style(TokenKind::Comment, &theme).color,
            Some(rgb(theme.fg[2]).into())
        );
        assert_eq!(
            token_highlight_style(TokenKind::String, &theme).color,
            Some(rgb(theme.success).into())
        );
        assert_eq!(
            token_highlight_style(TokenKind::Keyword, &theme).color,
            Some(rgb(theme.accent).into())
        );
    }

    #[test]
    fn extracts_symbols_across_languages() {
        let rs = "pub struct Foo {}\npub enum Bar { A }\npub trait Baz { fn run(&self); }\nimpl Baz for Foo {\n    fn run(&self) {}\n}\npub fn helper() {}\n";
        let syms = extract_document_symbols(Path::new("lib.rs"), rs);
        let names: Vec<_> = syms.iter().map(|s| (s.name.as_str(), s.kind.as_str())).collect();
        assert_eq!(
            names,
            vec![
                ("Foo", "struct"),
                ("Bar", "enum"),
                ("Baz", "interface"),
                ("Foo", "class"),
                ("helper", "function"),
            ]
        );
        assert_eq!(syms[3].children.len(), 1);
        assert_eq!(syms[3].children[0].name, "run");
        assert_eq!(syms[3].children[0].kind, "method");

        let ts = "export interface Config { host: string }\nexport class Server {\n  start() {}\n}\nexport const ping = () => 1;\nexport function stop() {}\n";
        let syms = extract_document_symbols(Path::new("server.ts"), ts);
        let names: Vec<_> = syms.iter().map(|s| (s.name.as_str(), s.kind.as_str())).collect();
        assert_eq!(
            names,
            vec![
                ("Config", "interface"),
                ("Server", "class"),
                ("ping", "function"),
                ("stop", "function"),
            ]
        );
        assert_eq!(syms[1].children[0].name, "start");

        let py = "class Worker:\n    def run(self):\n        pass\n\ndef main():\n    pass\n";
        let syms = extract_document_symbols(Path::new("worker.py"), py);
        assert_eq!(syms.len(), 2);
        assert_eq!(syms[0].name, "Worker");
        assert_eq!(syms[0].children[0].name, "run");
        assert_eq!(syms[0].children[0].kind, "method");
        assert_eq!(syms[1].name, "main");
        assert_eq!(syms[1].kind, "function");

        let go = "package p\ntype Store struct{}\nfunc (s *Store) Get() {}\nfunc Open() {}\n";
        let syms = extract_document_symbols(Path::new("store.go"), go);
        let names: Vec<_> = syms.iter().map(|s| (s.name.as_str(), s.kind.as_str())).collect();
        assert_eq!(
            names,
            vec![
                ("Store", "struct"),
                ("Get", "method"),
                ("Open", "function"),
            ]
        );

        let swift = "public class AppDelegate {\n    func start() {}\n}\nstruct Point {}\n";
        let syms = extract_document_symbols(Path::new("App.swift"), swift);
        let names: Vec<_> = syms.iter().map(|s| (s.name.as_str(), s.kind.as_str())).collect();
        assert_eq!(
            names,
            vec![
                ("AppDelegate", "class"),
                ("start", "function"),
                ("Point", "struct"),
            ]
        );
    }

    #[test]
    fn csr_stores_empty_lines_as_offsets_only() {
        let text = "fn a() {}\n\n\nlet x = 1;\n";
        let ranges = line_ranges(text);
        let lines = highlight_document(Path::new("empty_lines.rs"), text, &ranges);
        assert_invariants(&lines, &ranges, text);
        assert_eq!(lines.len(), ranges.len());
        assert_eq!(lines.0.line_offsets.len(), ranges.len() + 1);
        assert_eq!(
            lines.0.tokens.len(),
            lines.iter().map(<[Token]>::len).sum::<usize>()
        );
        assert!(!lines.line(0).is_empty());
        for idx in [1, 2, 4] {
            assert!(lines.line(idx).is_empty(), "line {idx} should be empty: {lines:?}");
            assert_eq!(lines.0.line_offsets[idx], lines.0.line_offsets[idx + 1]);
        }
        assert!(lines.get(ranges.len()).is_none());
        assert!(lines.line(usize::MAX).is_empty());
        assert!(lines.get(usize::MAX).is_none());

        let built = HighlightedLines::from_lines([
            vec![(0..2, TokenKind::Keyword)],
            vec![],
            vec![(1..3, TokenKind::String), (4..5, TokenKind::Number)],
        ]);
        assert_eq!(built.len(), 3);
        assert!(built.line(1).is_empty());
        assert_eq!(built.get(2), Some(&[(1..3, TokenKind::String), (4..5, TokenKind::Number)][..]));
        assert_eq!(built.0.tokens.len(), 3);
        assert_eq!(HighlightedLines::from_lines(Vec::<Vec<Token>>::new()), HighlightedLines::default());
        assert!(HighlightedLines::default().is_empty());
        assert_eq!(HighlightedLines::default().iter().count(), 0);
    }

    #[test]
    fn minified_detection_threshold() {
        assert!(looks_minified([MAX_HIGHLIGHT_LINE_BYTES + 1]));
        assert!(!looks_minified([MAX_HIGHLIGHT_LINE_BYTES]));
        assert!(!looks_minified([0]));
        // 10 short lines of 100 bytes = 1000 bytes; a 4000-byte line is exactly 80%.
        let short = [100usize; 10];
        assert!(!looks_minified(short.iter().copied().chain([4000])));
        assert!(looks_minified(short.iter().copied().chain([4001])));
        assert!(text_looks_minified(&"x".repeat(MAX_HIGHLIGHT_LINE_BYTES + 1)));
        assert!(!text_looks_minified(""));
        assert!(!text_looks_minified("fn a() {}\r\nfn b() {}\r\n"));
    }

    #[test]
    fn minified_single_line_skips_tree_sitter() {
        let js = "function f(){return 1};".repeat(1_048_576 / 23);
        let ranges = line_ranges(&js);
        let lines = highlight_document(Path::new("bundle.min.js"), &js, &ranges);
        assert_eq!(lines.len(), 1);
        assert!(lines.iter().all(<[Token]>::is_empty));
        assert!(extract_document_symbols(Path::new("bundle.min.js"), &js).is_empty());

        let huge_rs = "fn f(){}".repeat(1_048_576 / 8);
        let ranges = line_ranges(&huge_rs);
        let lines = highlight_document(Path::new("gen.rs"), &huge_rs, &ranges);
        assert_eq!(lines.len(), 1);
        assert!(lines.line(0).is_empty());
        // tree-sitter would report every `fn f`; the fallback skips over-limit lines.
        assert!(extract_document_symbols(Path::new("gen.rs"), &huge_rs).is_empty());

        // A short line in a minified file uses the fallback scanner (tree-sitter would tag `foo` as Function).
        let text = format!("foo();\n{huge_rs}");
        let ranges = line_ranges(&text);
        let lines = highlight_document(Path::new("gen.rs"), &text, &ranges);
        assert_invariants(&lines, &ranges, &text);
        assert!(!lines.line(0).iter().any(|(_, k)| *k == TokenKind::Function));
        assert!(lines.line(1).is_empty());
        // tree-sitter would report `impl Foo` as a class; the fallback does not.
        let text = format!("impl Foo {{}}\n{huge_rs}");
        assert!(extract_document_symbols(Path::new("gen.rs"), &text).is_empty());
    }

    #[test]
    fn mixed_file_still_highlights_short_lines() {
        let long = format!("// {}", "x".repeat(1_500));
        let text = format!("impl Foo {{}}\n{}{long}\nfn tail() {{ foo(); }}", "fn main() { foo(); }\n".repeat(100));
        let ranges = line_ranges(&text);
        assert!(!looks_minified(ranges.iter().map(Range::len)));
        let lines = highlight_document(Path::new("mixed.rs"), &text, &ranges);
        assert_invariants(&lines, &ranges, &text);
        let fns = token_text(&text, &ranges, &lines, 1, TokenKind::Function);
        assert!(fns.contains(&"foo"), "expected tree-sitter Function token, got {fns:?}");
        assert!(lines.line(1).iter().any(|(_, k)| *k == TokenKind::Keyword));
        assert!(lines.line(101).is_empty());
        let tail_fns = token_text(&text, &ranges, &lines, 102, TokenKind::Function);
        assert!(tail_fns.contains(&"foo"), "got {tail_fns:?}");

        let syms = extract_document_symbols(Path::new("mixed.rs"), &text);
        assert_eq!((syms[0].name.as_str(), syms[0].kind.as_str()), ("Foo", "class"));
    }

    #[test]
    fn fallback_spec_ignores_extension_case() {
        let spec = fallback_spec(Path::new("FOO.RS"));
        assert_eq!(spec.line_comment, "//");
        assert!(!spec.single_quoted);
        assert!(spec.keywords.contains(&"impl"));
        let tokens = fast_fallback_line(Path::new("FOO.RS"), "impl Foo");
        assert_eq!(tokens.as_slice(), &[(0..4, TokenKind::Keyword), (5..8, TokenKind::Type)]);

        assert!(fallback_spec(Path::new("Main.SWIFT")).keywords.contains(&"guard"));
        assert!(fallback_spec(Path::new("README")).keywords.is_empty());
        assert!(fallback_spec(Path::new("notes.txt")).keywords.is_empty());
    }
}
