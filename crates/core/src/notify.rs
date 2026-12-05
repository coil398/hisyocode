//! OS ローカル通知。外部サービスや APNs は使わない。
//! `features.notify` がオフなら送らない。試験は sink を差し込む。

use crate::agent::{AgentEvent, ApprovalKind, DeltaStream, ItemKind, RunStatus, ThreadEvent, TurnOutcome};
use crate::session::TurnStatus;
use std::sync::Mutex;

static LAST_OS_ERROR: Mutex<Option<String>> = Mutex::new(None);
static SOUND: Mutex<String> = Mutex::new(String::new());

/// 通知音の選択肢。空は種類ごとの既定、`none` は無音。
pub fn sound_choices() -> &'static [(&'static str, &'static str)] {
    #[cfg(target_os = "macos")]
    return &[
        ("", "標準"),
        ("none", "なし"),
        ("Tink", "Tink"),
        ("Glass", "Glass"),
        ("Pop", "Pop"),
        ("Ping", "Ping"),
        ("Hero", "Hero"),
        ("Submarine", "Submarine"),
        ("Basso", "Basso"),
    ];
    #[cfg(all(unix, not(target_os = "macos")))]
    return &[
        ("", "標準"),
        ("none", "なし"),
        ("message-new-instant", "メッセージ"),
        ("complete", "完了"),
        ("bell", "ベル"),
        ("dialog-warning", "警告"),
    ];
    #[cfg(windows)]
    return &[("", "標準"), ("none", "なし")];
}

pub fn set_sound(id: &str) {
    *SOUND.lock().unwrap_or_else(|error| error.into_inner()) = id.to_owned();
}

pub fn sound() -> String {
    SOUND.lock().unwrap_or_else(|error| error.into_inner()).clone()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Completed,
    Failed,
    Approval,
    Question,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Activity {
    pub at: u64,
    pub seq: u64,
    pub kind: Kind,
}

impl Activity {
    pub fn marker(self) -> (u64, u64) {
        (self.at, self.seq)
    }

    pub fn from_event(event: &ThreadEvent) -> Option<Self> {
        let kind = match &event.event {
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Completed, .. } => Kind::Completed,
            AgentEvent::TurnCompleted { outcome: TurnOutcome::Failed { .. }, .. }
            | AgentEvent::Error { fatal: true, .. } => Kind::Failed,
            AgentEvent::Exited { code: Some(code) } if *code != 0 => Kind::Failed,
            AgentEvent::Approval { request } => match &request.kind {
                ApprovalKind::UserInput { .. } => Kind::Question,
                _ => Kind::Approval,
            },
            AgentEvent::Status { status: RunStatus::WaitingApproval } => Kind::Approval,
            AgentEvent::Delta { stream: DeltaStream::Message, text, .. }
            | AgentEvent::Item { kind: ItemKind::AgentMessage, text, .. } if !text.is_empty() => Kind::Other,
            _ => return None,
        };
        Some(Self { at: event.at_ms, seq: event.seq, kind })
    }
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Completed => "done",
            Kind::Failed => "error",
            Kind::Approval => "permit",
            Kind::Question => "question",
            Kind::Other => "info",
        }
    }

    pub fn subtitle(self) -> &'static str {
        match self {
            Kind::Completed => "完了",
            Kind::Failed | Kind::Approval => "要対応",
            Kind::Question => "質問",
            Kind::Other => "通知",
        }
    }
}

pub trait Sink {
    fn post(&mut self, kind: Kind, body: &str);
}

pub fn os_enabled() -> bool {
    os_disabled_reason().is_none()
}

fn os_disabled_reason() -> Option<&'static str> {
    if std::env::var_os("HISYOCODE_NO_BANNER").as_deref() == Some(std::ffi::OsStr::new("1")) {
        return Some("環境設定でオフ");
    }
    None
}

/// 送信前に分かる理由と、直近の送信結果を設定画面に出す。
pub fn os_problem() -> Option<String> {
    if let Some(reason) = os_disabled_reason() {
        return Some(reason.into());
    }
    if let Some(reason) = LAST_OS_ERROR.lock().unwrap().clone() {
        return Some(reason);
    }
    #[cfg(unix)]
    if !crate::sys::has_bin(crate::sys::BANNER_COMMAND) {
        return Some(format!("{} が見つかりません", crate::sys::BANNER_COMMAND));
    }
    None
}

/// 実 OS。テストでは使わない。
pub struct OsSink;

impl OsSink {
    /// 通知を押したら `activate` を呼ぶ。Linux は notify-send の `--action`、macOS は .app 起動なら通知センター、そうでなければ alerter が要る。
    pub fn post_with_activation(
        &mut self,
        kind: Kind,
        body: &str,
        activate: impl FnOnce() + Send + 'static,
    ) {
        if !body.trim().is_empty() {
            let start = std::time::Instant::now();
            let result = crate::sys::banner_with_activation(kind.as_str(), kind.subtitle(), body, activate);
            record_os_result(kind, start, result);
        }
    }
}

impl Sink for OsSink {
    fn post(&mut self, kind: Kind, body: &str) {
        let start = std::time::Instant::now();
        let result = crate::sys::banner(kind.as_str(), kind.subtitle(), body);
        record_os_result(kind, start, result);
    }
}

fn record_os_result(kind: Kind, start: std::time::Instant, result: Result<(), String>) {
    let outcome = if result.is_ok() { "ok" } else { "failed" };
    *LAST_OS_ERROR.lock().unwrap() = result.err();
    crate::dlog::kv(
        "notify.os",
        &[
            ("notice", kind.as_str()),
            ("result", outcome),
            ("elapsed_ms", &start.elapsed().as_millis().to_string()),
        ],
    );
}

#[derive(Default)]
pub struct MemSink {
    pub posts: Vec<(Kind, String)>,
}

impl Sink for MemSink {
    fn post(&mut self, kind: Kind, body: &str) {
        self.posts.push((kind, body.to_string()));
    }
}

/// `enabled` が false なら送らない。
pub fn post(enabled: bool, sink: &mut dyn Sink, kind: Kind, body: &str) {
    if !enabled {
        return;
    }
    if body.trim().is_empty() {
        return;
    }
    sink.post(kind, body);
}

pub fn kind_from_status(status: &TurnStatus) -> Option<Kind> {
    match status {
        TurnStatus::Completed => Some(Kind::Completed),
        TurnStatus::Failed(_) => Some(Kind::Failed),
        TurnStatus::WaitingApproval => Some(Kind::Approval),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn post_is_skipped_when_disabled_or_empty() {
        let mut sink = MemSink::default();
        post(false, &mut sink, Kind::Completed, "done");
        post(true, &mut sink, Kind::Completed, "  ");
        assert!(sink.posts.is_empty());
        post(true, &mut sink, Kind::Approval, "ls");
        assert_eq!(sink.posts, vec![(Kind::Approval, "ls".into())]);
    }

    #[test]
    fn kind_from_status_maps_completion_failure_and_approval() {
        assert_eq!(kind_from_status(&TurnStatus::Completed), Some(Kind::Completed));
        assert_eq!(
            kind_from_status(&TurnStatus::Failed(crate::session::ErrorClass::Unknown)),
            Some(Kind::Failed)
        );
        assert_eq!(
            kind_from_status(&TurnStatus::WaitingApproval),
            Some(Kind::Approval)
        );
        assert_eq!(kind_from_status(&TurnStatus::Running), None);
    }

    #[test]
    fn user_input_approval_is_a_question_notification() {
        let event = ThreadEvent {
            thread_id: crate::agent::ThreadId("thread".into()),
            seq: 2,
            at_ms: 10,
            event: AgentEvent::Approval { request: crate::agent::ApprovalRequest {
                id: "approval".into(), turn_id: "turn".into(), item_id: None,
                kind: ApprovalKind::UserInput { prompt: "質問".into(), questions: Vec::new() },
                detail: None, reason: None, diff: None,
            } },
        };
        assert_eq!(Activity::from_event(&event).unwrap().kind, Kind::Question);
    }
}
