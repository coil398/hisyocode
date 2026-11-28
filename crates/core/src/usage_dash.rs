//! モデル別の使用量集計。既定の価格表は持たない。換算もしない。

use crate::session::{Session, TokenUsage};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsage {
    pub model: String,
    pub usage: TokenUsage,
    pub threads: u32,
}

pub fn by_model(sessions: &[Session]) -> Vec<ModelUsage> {
    let mut rows: Vec<ModelUsage> = Vec::new();
    for session in sessions {
        let name = model_name(session);
        if let Some(existing) = rows.iter_mut().find(|row| row.model == name) {
            add(&mut existing.usage, &session.usage);
            existing.threads = existing.threads.saturating_add(1);
        } else {
            rows.push(ModelUsage {
                model: name,
                usage: session.usage.clone(),
                threads: 1,
            });
        }
    }
    rows.sort_by(|a, b| a.model.cmp(&b.model));
    rows
}

pub fn format(rows: &[ModelUsage]) -> String {
    if rows.is_empty() {
        return "モデル別の使用量はまだ無い".into();
    }
    let mut lines = vec!["モデル別の使用量（価格は出さない）".to_string()];
    for row in rows {
        lines.push(format!(
            "{}: 入力 {} / キャッシュ {} / 出力 {} / スレッド {}",
            row.model, row.usage.input, row.usage.cached_input, row.usage.output, row.threads
        ));
    }
    lines.join("\n")
}

fn model_name(session: &Session) -> String {
    session
        .model
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or("不明")
        .to_string()
}

fn add(dst: &mut TokenUsage, src: &TokenUsage) {
    dst.input = dst.input.saturating_add(src.input);
    dst.cached_input = dst.cached_input.saturating_add(src.cached_input);
    dst.cache_write = dst.cache_write.saturating_add(src.cache_write);
    dst.output = dst.output.saturating_add(src.output);
    dst.reasoning = dst.reasoning.saturating_add(src.reasoning);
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
            cwd: None,
            location: None,
            git: None,
            parent: None,
            model: ModelSelection {
                model: model.map(|value| value.into()),
                effort: None,
                service_tier: None,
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
            context_updated_at: None,
            started_at: None,
            updated_at: None,
        }
    }

    #[test]
    fn aggregates_by_model_without_prices() {
        let rows = by_model(&[
            sess("a", Some("opus"), 10, 3),
            sess("b", Some("opus"), 5, 1),
            sess("c", Some("sonnet"), 2, 4),
            sess("d", None, 7, 0),
        ]);
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].model, "opus");
        assert_eq!(rows[0].usage.input, 15);
        assert_eq!(rows[0].threads, 2);
        assert_eq!(rows[1].model, "sonnet");
        assert_eq!(rows[2].model, "不明");
        let text = format(&rows);
        assert!(text.contains("opus"));
        assert!(!text.contains("円"));
        assert!(text.contains("価格は出さない"));
    }
}
