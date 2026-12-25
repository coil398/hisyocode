//! モデル別の使用量の表示。

use crate::session::Session;
use crate::usage::{format_tokens, format_usd};
use crate::usage::usage_history::{ModelSummary, Totals, UNKNOWN_MODEL};

pub fn by_model(sessions: &[Session]) -> ModelSummary {
    let mut summary = ModelSummary::default();
    for session in sessions {
        let model = session.model.model.as_deref().map(str::trim).filter(|model| !model.is_empty());
        summary.add(model, &session.usage, None);
    }
    summary
}

pub fn format(summary: &ModelSummary, model_label: impl Fn(&str) -> String) -> String {
    if summary.models.is_empty() {
        return String::new();
    }
    let mut lines = vec!["モデル別".to_owned()];
    for (model, totals) in &summary.models {
        let label = if model == UNKNOWN_MODEL { "その他".to_owned() } else { model_label(model) };
        lines.push(format!("{} · {}", label, counts(totals)));
    }
    let total = &summary.total;
    let mut line = format!("合計 · {}", counts(total));
    if total.estimated || (total.unpriced && total.cost.is_some()) {
        line.push_str(" · 概算");
    }
    lines.push(line);
    lines.join("\n")
}

fn counts(totals: &Totals) -> String {
    let mut value = format!(
        "入力 {} · キャッシュ {} · 出力 {}",
        format_tokens(totals.tokens.input), format_tokens(totals.cached()), format_tokens(totals.tokens.output),
    );
    if let Some(cost) = totals.cost {
        let cost = if cost > 0. && cost < 0.01 { "<$0.01".into() } else { format_usd(cost) };
        value.push_str(&format!(" · {cost}"));
        if let Some(note) = totals.tier_note() {
            value.push_str(" · ");
            value.push_str(note);
        }
    }
    value
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{AgentKind, ModelSelection, Session, SessionId, TokenUsage};

    fn sess(id: &str, model: Option<&str>, input: u64, output: u64) -> Session {
        Session {
            id: SessionId(id.into()),
            agent: AgentKind::Codex,
            title: None,
            title_from_provider: false,
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: model.map(|value| value.into()),
                effort: None,
                service_tier: None,
                provider: None,
            },
            turns: Vec::new(),
            pending_approvals: Vec::new(),
            usage: TokenUsage {
                input,
                cached_input: 2,
                cache_write: 0,
                output,
                reasoning: 0,
            },
            context: None,
            goal: None,
            context_updated_at: None,
            compacting_since: None,
            started_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn renders_compact_model_rows_prices_and_total() {
        let empty = sess("empty", Some("unused"), 0, 0);
        let mut empty = empty;
        empty.usage = TokenUsage::default();
        let mut summary = by_model(&[
            empty,
            sess("a", Some("opus"), 34_918, 3),
            sess("b", Some("opus"), 5, 1),
            sess("c", Some("sonnet"), 2, 4),
            sess("d", None, 7, 0),
        ]);
        assert_eq!(summary.models.len(), 3);
        assert_eq!(summary.models["opus"].tokens.input, 34_923);
        summary.add(
            Some("gemini"),
            &TokenUsage { cached_input: 7_703_719, ..TokenUsage::default() },
            Some(crate::usage::UsageQuote { usd: 1.25, source: crate::usage::PriceSource::Table }),
        );
        let text = format(&summary, str::to_owned);
        assert_eq!(text, concat!(
            "モデル別\n",
            "gemini · 入力 0 · キャッシュ 7.7M · 出力 0 · $1.25\n",
            "opus · 入力 34.9k · キャッシュ 4 · 出力 4\n",
            "sonnet · 入力 2 · キャッシュ 2 · 出力 4\n",
            "その他 · 入力 7 · キャッシュ 2 · 出力 0\n",
            "合計 · 入力 34.9k · キャッシュ 7.7M · 出力 8 · $1.25 · 概算",
        ));
    }
}
