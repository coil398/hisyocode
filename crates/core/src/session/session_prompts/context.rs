use super::*;

pub(super) fn estimate_tokens(text: &str) -> u64 {
    if text.trim().is_empty() {
        return 0;
    }
    let mut ascii = 0;
    let mut non_ascii = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii += 1;
        } else {
            non_ascii += 1;
        }
    }
    (ascii / 4 + non_ascii * 2 / 3).max(1)
}

#[derive(Clone, Default)]
pub(super) struct ContextTally {
    pub(super) records: usize,
    pub(super) instructions: u64,
    pub(super) base_instructions: u64,
    pub(super) prompt_snapshot: u64,
    pub(super) turn_instructions: u64,
    pub(super) messages: u64,
    pub(super) reasoning: u64,
    pub(super) tool_calls: u64,
    pub(super) tool_results: u64,
    pub(super) reported: Option<ContextBreakdown>,
}

impl ContextTally {
    pub(super) fn compact(&mut self) {
        self.reported = None;
        self.prompt_snapshot = 0;
        self.turn_instructions = 0;
        self.messages = 0;
        self.reasoning = 0;
        self.tool_calls = 0;
        self.tool_results = 0;
    }

    pub(super) fn breakdown<'a>(&self, instructions: impl IntoIterator<Item = &'a Instruction>) -> Option<ContextBreakdown> {
        if let Some(reported) = &self.reported {
            return Some(reported.clone());
        }
        if self.records == 0 {
            return None;
        }
        let startup: u64 = instructions.into_iter().map(|file| estimate_tokens(&file.text)).sum();
        let categories: Vec<_> = [
            ("instructions", "指示", startup + self.instructions + self.base_instructions
                + self.prompt_snapshot + self.turn_instructions),
            ("messages", "会話", self.messages),
            ("reasoning", "思考", self.reasoning),
            ("tool_calls", "ツール呼び出し", self.tool_calls),
            ("tool_results", "ツール結果", self.tool_results),
        ].into_iter().filter(|(_, _, tokens)| *tokens > 0)
            .map(|(id, label, tokens)| ContextCategory { id: id.into(), label: label.into(), tokens })
            .collect();
        (!categories.is_empty()).then(|| ContextBreakdown {
            source: ContextBreakdownSource::Transcript,
            total_tokens: Some(categories.iter().map(|category| category.tokens).sum()),
            categories,
            window_tokens: None,
        })
    }

    pub(super) fn claude_text(&mut self, text: &str, tool_result: bool, instruction: bool) {
        self.turn_instructions += REMINDER.find_iter(text)
            .map(|part| estimate_tokens(part.as_str())).sum::<u64>();
        let text = REMINDER.replace_all(text, "");
        let tokens = estimate_tokens(&text);
        if tool_result {
            self.reported = None;
            self.tool_results += tokens;
        } else if instruction {
            self.turn_instructions += tokens;
        } else if tokens > 0 {
            self.reported = None;
            self.messages += tokens;
        }
    }
}

pub(super) static ANSI: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"\x1b(?:\[[0-?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\))").unwrap()
});

static CONTEXT_TOTAL: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)([0-9][0-9,]*(?:\.[0-9]+)?[km]?)\s*/\s*([0-9][0-9,]*(?:\.[0-9]+)?[km]?)\b").unwrap()
});

static CONTEXT_ROW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^(.+?)(?:\s*:\s*|\s+)([0-9][0-9,]*(?:\.[0-9]+)?[km]?)(?:\s+tokens?)?(?:\s+\(?[0-9.]+%\)?)?$").unwrap()
});

fn context_token_count(text: &str) -> Option<u64> {
    let text = text.trim().trim_matches(|ch| matches!(ch, '*' | '\x60'));
    let (number, multiplier) = match text.as_bytes().last()? {
        b'k' | b'K' => (&text[..text.len() - 1], 1_000.),
        b'm' | b'M' => (&text[..text.len() - 1], 1_000_000.),
        _ => (text, 1.),
    };
    let tokens = number.replace(',', "").parse::<f64>().ok()? * multiplier;
    (tokens.is_finite() && tokens >= 0. && tokens < u64::MAX as f64).then(|| tokens.round() as u64)
}

fn context_category(label: &str, tokens: u64) -> Option<(ContextCategory, bool)> {
    let label = label.trim().trim_matches('*').trim();
    let normalized = label.split('(').next().unwrap_or(label).trim().to_ascii_lowercase();
    let known = match normalized.as_str() {
        "system prompt" => Some(("system_prompt", "システム指示")),
        "system tools" => Some(("system_tools", "標準ツール")),
        "mcp tools" => Some(("mcp_tools", "MCP ツール")),
        "mcp server instructions" => Some(("mcp_instructions", "MCP サーバー指示")),
        "custom agents" => Some(("custom_agents", "カスタムエージェント")),
        "memory files" | "memory" => Some(("memory", "メモリ")),
        "skills" => Some(("skills", "スキル")),
        "messages" => Some(("messages", "会話")),
        "compact buffer" | "autocompact buffer" => Some(("autocompact_buffer", "自動圧縮の余白")),
        _ => None,
    };
    let (id, label) = known.map_or_else(
        || (normalized.split(|ch: char| !ch.is_alphanumeric()).filter(|word| !word.is_empty())
            .collect::<Vec<_>>().join("_"), label.to_owned()),
        |(id, label)| (id.into(), label.into()),
    );
    (!id.is_empty()).then_some((ContextCategory { id, label, tokens }, known.is_some()))
}

pub(super) fn structured_context(usage: &Value) -> Option<ContextBreakdown> {
    let categories: Vec<_> = usage["categories"].as_array()?.iter().filter_map(|row| {
        let name = row["name"].as_str().or_else(|| row["label"].as_str())?;
        if let Some(kind) = row.get("kind") {
            if kind != "used" && kind != "buffer" {
                return None;
            }
        } else {
            let name = name.to_ascii_lowercase();
            if name.contains("(deferred)") || name.contains("free space") {
                return None;
            }
        }
        let tokens = row["tokens"].as_u64()?;
        context_category(name, tokens).map(|(category, _)| category)
    }).collect();
    if categories.is_empty() {
        return None;
    }
    Some(ContextBreakdown {
        source: ContextBreakdownSource::Reported,
        categories,
        total_tokens: usage["total_tokens"].as_u64(),
        window_tokens: usage["raw_max_tokens"].as_u64().filter(|window| *window > 0),
    })
}

fn context_table_columns(line: &str) -> Option<(&str, &str)> {
    let mut columns = line.strip_prefix('|')?.split('|').map(str::trim);
    columns.next().zip(columns.next())
}

pub(super) fn reported_context(text: &str) -> Option<ContextBreakdown> {
    let stdout = text.split_once("local-command-stdout").map(|(_, stdout)| {
        stdout.trim_start_matches('>').split("</local-command-stdout>").next().unwrap_or_default()
    });
    let wrapped = stdout.is_some();
    let stdout = ANSI.replace_all(stdout.unwrap_or(text), "");
    let context_heading = stdout.lines().any(|line| {
        line.trim().trim_start_matches('#').trim().eq_ignore_ascii_case("context usage")
    });
    let lines = stdout.lines().map(str::trim);
    let table = lines.clone().position(|line| {
        context_table_columns(line).is_some_and(|(label, tokens)| {
            label.eq_ignore_ascii_case("category") && tokens.eq_ignore_ascii_case("tokens")
        })
    });
    if !wrapped && !context_heading && table.is_none() {
        return None;
    }
    let mut total_tokens = None;
    let mut window_tokens = None;
    let mut free_space = None;
    let mut categories = Vec::new();
    let mut known_category = false;
    for (index, line) in lines.enumerate() {
        let in_table = table.is_some_and(|header| index > header);
        let row = if in_table {
            let Some((label, tokens)) = context_table_columns(line) else { break };
            if tokens.contains('-') && tokens.bytes().all(|byte| matches!(byte, b'-' | b':')) {
                continue;
            }
            let Some(tokens) = context_token_count(tokens) else { break };
            Some((label, tokens))
        } else {
            if line.starts_with('#') {
                continue;
            }
            let line = line.trim_start_matches(|ch: char| !ch.is_alphanumeric() && ch != '|');
            let metadata = line.to_ascii_lowercase();
            if metadata.starts_with("model:") {
                continue;
            }
            if let Some(header) = CONTEXT_TOTAL.captures(line) {
                if total_tokens.is_none() {
                    total_tokens = context_token_count(&header[1]);
                    window_tokens = context_token_count(&header[2]).filter(|window| *window > 0);
                }
                continue;
            }
            if table.is_some() || line.starts_with('|') || metadata.starts_with("tokens:") {
                continue;
            }
            CONTEXT_ROW.captures(line.trim_end_matches('*')).and_then(|row| {
                Some((row.get(1)?.as_str(), context_token_count(row.get(2)?.as_str())?))
            })
        };
        let Some((label, tokens)) = row else { continue };
        let name = label.trim_matches('*').trim().to_ascii_lowercase();
        if name.contains("(deferred)") || name.starts_with("model:") || name.starts_with("tokens:") {
            continue;
        }
        if name.split('(').next().is_some_and(|name| name.trim() == "free space") {
            free_space = Some(tokens);
        } else if let Some((category, known)) = context_category(label, tokens) {
            known_category |= known;
            categories.push(category);
        }
    }
    if categories.is_empty() || !(known_category || context_heading || table.is_some()) {
        return None;
    }
    window_tokens = window_tokens.or_else(|| free_space.map(|free| {
        let used = total_tokens.unwrap_or_else(|| categories.iter()
            .fold(0u64, |sum, category| sum.saturating_add(category.tokens)));
        used.saturating_add(free)
    })).filter(|window| *window > 0);
    Some(ContextBreakdown { source: ContextBreakdownSource::Reported, categories, total_tokens, window_tokens })
}

pub(super) fn value_tokens(value: &Value) -> u64 {
    match value {
        Value::Null => 0,
        Value::String(text) => estimate_tokens(text),
        _ => {
            let mut ascii = 0u64;
            let mut non_ascii = 0u64;
            count_json_chars(value, &mut ascii, &mut non_ascii);
            (ascii / 4 + non_ascii * 2 / 3).max(1)
        }
    }
}

fn count_json_str(text: &str, ascii: &mut u64, non_ascii: &mut u64) {
    *ascii += 2;
    for ch in text.chars() {
        match ch {
            '"' | '\\' | '\n' | '\r' | '\t' | '\x08' | '\x0c' => *ascii += 2,
            c if (c as u32) < 0x20 => *ascii += 6,
            c if c.is_ascii() => *ascii += 1,
            _ => *non_ascii += 1,
        }
    }
}

fn count_json_chars(value: &Value, ascii: &mut u64, non_ascii: &mut u64) {
    match value {
        Value::Null | Value::Bool(true) => *ascii += 4,
        Value::Bool(false) => *ascii += 5,
        Value::Number(number) => {
            use std::fmt::Write;
            struct Counter<'a>(&'a mut u64);
            impl Write for Counter<'_> {
                fn write_str(&mut self, s: &str) -> std::fmt::Result {
                    *self.0 += s.len() as u64;
                    Ok(())
                }
            }
            let _ = write!(Counter(ascii), "{number}");
        }
        Value::String(text) => count_json_str(text, ascii, non_ascii),
        Value::Array(items) => {
            *ascii += 2;
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    *ascii += 1;
                }
                count_json_chars(item, ascii, non_ascii);
            }
        }
        Value::Object(map) => {
            *ascii += 2;
            for (index, (key, item)) in map.iter().enumerate() {
                if index > 0 {
                    *ascii += 1;
                }
                count_json_str(key, ascii, non_ascii);
                *ascii += 1;
                count_json_chars(item, ascii, non_ascii);
            }
        }
    }
}

pub(super) fn text_tokens(value: &Value) -> u64 {
    text_blocks(value).into_iter().map(estimate_tokens).sum()
}
