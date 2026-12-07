//! スクリーンリーダー向けの短いアナウンス。

pub fn thread_selected(title: &str) -> String {
    format!("選択: {title}")
}

pub fn sent() -> String {
    "送信しました".into()
}

pub fn approval_needed() -> String {
    "要対応".into()
}

pub fn error(text: &str) -> String {
    format!("エラー: {text}")
}

pub fn limit_reached() -> String {
    "上限に達しました".into()
}

pub fn resumed() -> String {
    "再開しました".into()
}

pub fn turn_started(title: &str) -> String {
    format!("{title}、作業を始めました")
}

pub fn turn_needs_input(title: &str) -> String {
    format!("{title}、確認が必要です")
}

pub fn turn_completed(title: &str) -> String {
    format!("{title}、終わりました")
}

pub fn turn_failed(title: &str) -> String {
    format!("{title}、失敗しました")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnNoticeKind {
    Started,
    NeedsInput,
    Completed,
    Failed,
    FatalError,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnNotice {
    pub kind: TurnNoticeKind,
    pub turn_id: Option<String>,
}

impl TurnNotice {
    pub fn new(kind: TurnNoticeKind, turn_id: Option<String>) -> Self {
        Self { kind, turn_id }
    }

    pub fn from_event(event: &crate::agent::AgentEvent) -> Option<Self> {
        use crate::agent::{AgentEvent, TurnOutcome};
        use TurnNoticeKind::*;
        match event {
            AgentEvent::TurnStarted { turn_id } => Some(Self::new(Started, Some(turn_id.clone()))),
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Completed } => {
                Some(Self::new(Completed, Some(turn_id.clone())))
            }
            AgentEvent::TurnCompleted { turn_id, outcome: TurnOutcome::Failed { .. } } => {
                Some(Self::new(Failed, Some(turn_id.clone())))
            }
            AgentEvent::Error { fatal: true, .. } => Some(Self::new(FatalError, None)),
            _ => None,
        }
    }

    pub fn message(self, title: &str) -> String {
        match self.kind {
            TurnNoticeKind::Started => turn_started(title),
            TurnNoticeKind::NeedsInput => turn_needs_input(title),
            TurnNoticeKind::Completed => turn_completed(title),
            TurnNoticeKind::Failed | TurnNoticeKind::FatalError => turn_failed(title),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_phrases_include_the_conversation_title() {
        assert_eq!(turn_started("議事"), "議事、作業を始めました");
        assert_eq!(turn_needs_input("議事"), "議事、確認が必要です");
        assert_eq!(turn_completed("議事"), "議事、終わりました");
        assert_eq!(turn_failed("議事"), "議事、失敗しました");
    }

    #[test]
    fn phrases_are_short_and_japanese() {
        assert!(thread_selected("議事").contains("議事"));
        assert_eq!(sent(), "送信しました");
        assert_eq!(approval_needed(), "要対応");
        assert_eq!(error("ない"), "エラー: ない");
        assert_eq!(limit_reached(), "上限に達しました");
        assert_eq!(resumed(), "再開しました");
    }
}
