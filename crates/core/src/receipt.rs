//! 送信レシートの表示。冪等そのものは send.rs が担う。

use crate::send::SendResult;

pub fn format(result: &SendResult) -> String {
    let mut text = format!("レシート {}: {}", result.id, result.state);
    if let Some(pid) = result.pid {
        text.push_str(&format!(" (pid {pid})"));
    }
    if !result.error.is_empty() {
        text.push_str(&format!(" / {}", result.error));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_state_and_error() {
        let ok = SendResult {
            id: "c1".into(),
            state: "ok".into(),
            error: String::new(),
            at: 1,
            pid: Some(9),
        };
        assert_eq!(format(&ok), "レシート c1: ok (pid 9)");
        let err = SendResult {
            id: "c2".into(),
            state: "err".into(),
            error: "失敗".into(),
            at: 2,
            pid: None,
        };
        assert!(format(&err).contains("失敗"));
    }
}
