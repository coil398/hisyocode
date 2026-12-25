//! Translations for desktop UI labels and operation errors.

use crate::ui_prefs::UiLanguage;
use std::borrow::Cow;

mod errors;
mod labels;

pub use errors::format_error;
use labels::app_control_label;
pub use labels::ui_label;

pub fn t(lang: UiLanguage, ja: &'static str, en: &'static str) -> &'static str {
    match lang {
        UiLanguage::Ja => ja,
        UiLanguage::En => en,
    }
}

pub fn automation_concurrency(lang: UiLanguage, running: usize, limit: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("実行中 {running} / 上限 {limit}"),
        UiLanguage::En => format!("Running {running} / limit {limit}"),
    }
}

pub fn schedule_action_exit(lang: UiLanguage, code: i32) -> String {
    match lang {
        UiLanguage::Ja => format!("アクションを実行できませんでした（終了コード {code}）"),
        UiLanguage::En => format!("Action failed (exit code {code})"),
    }
}

pub fn schedule_weekday(lang: UiLanguage, day: crate::automation::schedule::Weekday) -> &'static str {
    let index = day as usize;
    match lang {
        UiLanguage::Ja => ["月", "火", "水", "木", "金", "土", "日"][index],
        UiLanguage::En => ["Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun"][index],
    }
}

pub fn project_threads_added(lang: UiLanguage, count: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("{count} 件を追加しました"),
        UiLanguage::En if count == 1 => "Added 1 thread".into(),
        UiLanguage::En => format!("Added {count} threads"),
    }
}

pub fn queue_item_count(lang: UiLanguage, count: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("{count} 件"),
        UiLanguage::En if count == 1 => "1 item".into(),
        UiLanguage::En => format!("{count} items"),
    }
}

pub fn queue_image_count(lang: UiLanguage, count: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("画像 {count} 枚"),
        UiLanguage::En if count == 1 => "1 image".into(),
        UiLanguage::En => format!("{count} images"),
    }
}

pub fn approval_remaining(lang: UiLanguage, count: usize) -> String {
    match lang {
        UiLanguage::Ja => format!("承認 · あと {count} 件"),
        UiLanguage::En => format!("Approval · {count} more"),
    }
}

pub fn ui_label_str<'a>(lang: UiLanguage, ja: &'a str) -> Cow<'a, str> {
    if let Some((provider, label)) = ja.split_once(" · ") {
        let translated = match label {
            "モデル" => "Model",
            "思考量" => "Reasoning effort",
            "アカウント" => "Account",
            _ => return Cow::Borrowed(ja),
        };
        return if lang == UiLanguage::En {
            Cow::Owned(format!("{provider} · {translated}"))
        } else {
            Cow::Borrowed(ja)
        };
    }
    match (lang, ja) {
        (UiLanguage::En, "既定") => Cow::Borrowed("Default"),
        _ => Cow::Borrowed(ja),
    }
}

#[cfg(test)]
mod tests;
