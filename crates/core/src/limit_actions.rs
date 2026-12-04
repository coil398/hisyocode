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

/// Codex の利用上限メッセージに含まれるローカル再開時刻を epoch ms にする。
pub fn reset_from_message(message: &str) -> Option<u64> {
    let rest = message.split_once("try again at ")?.1;
    let mut fields = rest.split_whitespace();
    let month = match fields.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let day_field = fields.next()?.strip_suffix(',')?;
    let (day_digits, suffix) = ["st", "nd", "rd", "th"].iter()
        .find_map(|suffix| day_field.strip_suffix(suffix).map(|digits| (digits, *suffix)))?;
    let day: u32 = day_digits.parse().ok()?;
    let year_field = fields.next()?;
    let year: i64 = year_field.parse().ok()?;
    if year_field.len() != 4 || year < 1 || !(1..=31).contains(&day) {
        return None;
    }
    let expected_suffix = match day % 10 {
        1 if day % 100 != 11 => "st",
        2 if day % 100 != 12 => "nd",
        3 if day % 100 != 13 => "rd",
        _ => "th",
    };
    if suffix != expected_suffix {
        return None;
    }
    let time = fields.next()?;
    let (hour, minute) = time.split_once(':')?;
    let mut hour: i64 = hour.parse().ok()?;
    let minute: i64 = minute.parse().ok()?;
    if !(1..=12).contains(&hour) || !(0..=59).contains(&minute) {
        return None;
    }
    let meridiem = fields.next()?;
    let meridiem = meridiem.strip_suffix('.').unwrap_or(meridiem);
    match meridiem {
        "AM" if hour == 12 => hour = 0,
        "AM" => {},
        "PM" if hour != 12 => hour += 12,
        "PM" => {},
        _ => return None,
    }

    let days = days_from_civil(year, month, day)?;
    let seconds = days.checked_mul(86_400)?
        .checked_add(hour * 3_600 + minute * 60)?;
    let t0 = u64::try_from(seconds).ok()?.checked_mul(1_000)?;
    let offset_ms = i128::from(crate::sys::local_utc_offset(t0)?) * 1_000;
    u64::try_from(i128::from(t0) - offset_ms).ok()
}

fn days_from_civil(year: i64, month: u32, day: u32) -> Option<i64> {
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return None,
    };
    if day > days_in_month { return None; }

    let adjusted_year = year - if month <= 2 { 1 } else { 0 };
    let era = adjusted_year.div_euclid(400);
    let year_of_era = adjusted_year.rem_euclid(400);
    let march_month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * march_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era.checked_mul(146_097)?.checked_add(day_of_era)?.checked_sub(719_468)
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

    #[test]
    fn reset_from_message_reads_codex_usage_limit_times() {
        let messages = [
            "You’ve hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro), visit https://chatgpt.com/codex/settings/usage to purchase more credits or try again at Oct 18th, 2026 1:59 PM.",
            "You’ve hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Oct 25th, 2026 5:41 AM.",
        ];
        assert!(messages.iter().all(|message| reset_from_message(message).is_some()));

        let reset = reset_from_message(messages[0]).unwrap();
        let utc = i128::from(reset)
            + i128::from(crate::sys::local_utc_offset(reset).unwrap()) * 1_000;
        assert_eq!(utc, 1_792_331_940_000);
    }

    #[test]
    fn reset_from_message_converts_twelve_hour_clock_and_rejects_other_formats() {
        let reset_at = |time: &str| reset_from_message(&format!("try again at Oct 18th, 2026 {time}"));
        let midnight = reset_at("12:05 AM").unwrap();
        let noon = reset_at("12:05 PM").unwrap();
        let offset = i128::from(crate::sys::local_utc_offset(midnight).unwrap()) * 1_000;
        assert_eq!(i128::from(midnight) + offset, 1_792_281_900_000);
        let offset = i128::from(crate::sys::local_utc_offset(noon).unwrap()) * 1_000;
        assert_eq!(i128::from(noon) + offset, 1_792_325_100_000);
        assert_eq!(reset_from_message("try again later"), None);
        assert_eq!(reset_from_message("try again at Oct 18, 2026 1:59 PM"), None);
    }
}
