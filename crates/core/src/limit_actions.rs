//! 既知のレート上限リセット時刻だけを使う。無ければ不可。

use crate::agent::RateWindow;

/// いまより後のリセット時刻のうち、いちばん早いもの。
pub fn earliest_reset_ms(windows: &[RateWindow], now_ms: u64) -> Option<u64> {
    windows
        .iter()
        .filter_map(|window| window.resets_at_ms)
        .filter(|at| *at > now_ms)
        .min()
}

pub fn snooze_until_reset(windows: &[RateWindow], now_ms: u64) -> Result<u64, &'static str> {
    earliest_reset_ms(windows, now_ms).ok_or("リセット時刻がありません")
}

pub fn resume_at_reset_ready(reset_ms: u64, now_ms: u64) -> bool {
    now_ms >= reset_ms
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::RateWindow;

    fn window(resets_at_ms: Option<u64>) -> RateWindow {
        RateWindow {
            label: "5h".into(),
            used_percent: 100.0,
            window_minutes: Some(300),
            resets_at_ms,
        }
    }

    #[test]
    fn earliest_reset_skips_past_and_missing() {
        let windows = [
            window(None),
            window(Some(10)),
            window(Some(50)),
            window(Some(30)),
        ];
        assert_eq!(earliest_reset_ms(&windows, 20), Some(30));
        assert_eq!(snooze_until_reset(&windows, 20), Ok(30));
        assert_eq!(snooze_until_reset(&windows, 50), Err("リセット時刻がありません"));
        assert!(resume_at_reset_ready(30, 30));
        assert!(!resume_at_reset_ready(30, 29));
    }
}
