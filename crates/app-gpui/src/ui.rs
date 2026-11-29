//! 共通 UI プリミティブ。色・角丸・文字サイズは `theme` に準拠する。

use gpui::{
    div, prelude::*, px, rgb, Div, ElementId, FontWeight, SharedString, Stateful,
};

use crate::theme::{
    self, CONTROL_H, CONTROL_SM_H, R_MD, TEXT_MICRO, TEXT_SM, TEXT_XS, Theme,
};

/// ボタンの役割。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

fn mix_u32(fg: u32, bg: u32, pct: u32) -> u32 {
    let blend = |shift: u32| -> u32 {
        let a = (fg >> shift) & 0xFF;
        let b = (bg >> shift) & 0xFF;
        (a * pct + b * (100 - pct) + 50) / 100
    };
    (blend(16) << 16) | (blend(8) << 8) | blend(0)
}

/// 共通ボタン枠を返す。ホバーと無効状態を含めて一貫させる。
pub fn button_shell(
    id: impl Into<ElementId>,
    variant: ButtonVariant,
    active: bool,
    enabled: bool,
    theme: Theme,
) -> Stateful<Div> {
    let (bg, border, text_color, hover_bg) = match variant {
        ButtonVariant::Primary => {
            if !enabled {
                (theme.bg[2], theme.line, theme.fg[2], theme.bg[2])
            } else {
                let hover = mix_u32(theme.on_accent, theme.accent, 14);
                (theme.accent, theme.accent, theme.on_accent, hover)
            }
        }
        ButtonVariant::Secondary => {
            if !enabled {
                (theme.bg[0], theme.line, theme.fg[2], theme.bg[0])
            } else if active {
                let active_bg = mix_u32(theme.accent, theme.card, 18);
                (active_bg, theme.ring, theme.fg[0], active_bg)
            } else {
                (theme.card, theme.line_strong, theme.fg[0], theme.bg[2])
            }
        }
        ButtonVariant::Ghost => {
            if !enabled {
                (theme.bg[1], theme.line, theme.fg[2], theme.bg[1])
            } else if active {
                (theme.bg[2], theme.line_strong, theme.fg[0], theme.bg[2])
            } else {
                (theme.bg[0], theme.line, theme.fg[1], theme.bg[2])
            }
        }
        ButtonVariant::Danger => {
            if !enabled {
                (theme.bg[0], theme.line, theme.fg[2], theme.bg[0])
            } else {
                let tint = mix_u32(theme.danger, theme.card, 18);
                let hover = mix_u32(theme.danger, theme.card, 28);
                (tint, theme.danger, theme.danger, hover)
            }
        }
    };

    let base = div()
        .id(id)
        .h(CONTROL_H)
        .px_3()
        .rounded(px(6.))
        .border_1()
        .border_color(rgb(border))
        .bg(rgb(bg))
        .text_size(TEXT_SM)
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(text_color))
        .flex()
        .items_center()
        .justify_center()
        .gap_1()
        .whitespace_nowrap();

    if enabled {
        base.cursor_pointer()
            .hover(move |style| style.bg(rgb(hover_bg)))
    } else {
        base.opacity(0.65)
    }
}

/// ヘッダ・カード内で使う省スペースボタン。
pub fn compact_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    variant: ButtonVariant,
    active: bool,
    enabled: bool,
    theme: Theme,
) -> Stateful<Div> {
    button_shell(id, variant, active, enabled, theme)
        .h(CONTROL_SM_H)
        .px_2()
        .text_size(TEXT_XS)
        .child(label.into())
}

/// 検索欄・バナー・パネル用の統一閉じるボタン（×）。
pub fn icon_close_button(id: impl Into<ElementId>, theme: Theme) -> Stateful<Div> {
    div()
        .id(id)
        .w(CONTROL_SM_H)
        .h(CONTROL_SM_H)
        .flex_shrink_0()
        .rounded(px(6.))
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.bg[0]))
        .hover(|style| {
            style
                .bg(rgb(theme.bg[2]))
                .border_color(rgb(theme.line_strong))
                .text_color(rgb(theme.fg[0]))
        })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_size(TEXT_SM)
        .font_weight(FontWeight::MEDIUM)
        .text_color(rgb(theme.fg[1]))
        .child("×")
}

/// 統一テキスト入力枠。フォーカス中は `theme.ring`、通常時は `theme.line_strong` で境界を示す。
pub fn input_shell(
    id: impl Into<ElementId>,
    focused: bool,
    compact: bool,
    theme: Theme,
) -> Stateful<Div> {
    let border = if focused {
        theme.ring
    } else {
        theme.line_strong
    };
    let radius = if compact { px(6.) } else { R_MD };
    div()
        .id(id)
        .rounded(radius)
        .border_1()
        .border_color(rgb(border))
        .bg(rgb(theme.card))
        .cursor_text()
}

/// ポップオーバー・ドロップダウン面。画面ルールに従い影を使わず強境界線＋occludeで構成する。
pub fn popover_surface(theme: Theme) -> Div {
    div()
        .rounded(R_MD)
        .border_1()
        .border_color(rgb(theme.line_strong))
        .bg(rgb(theme.card))
        .text_color(rgb(theme.fg[0]))
        .occlude()
}

/// 確認ダイアログやモーダルの共通外枠。
pub fn modal_surface(theme: Theme) -> Div {
    popover_surface(theme).p_5().flex().flex_col().gap_3()
}

/// ショートカットキー表示用の小さなバッジ。
pub fn kbd_badge(key: impl Into<SharedString>, theme: Theme) -> Div {
    div()
        .px_1p5()
        .py(px(1.))
        .rounded(px(4.))
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.bg[2]))
        .font_family(theme::font_mono())
        .text_size(TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .whitespace_nowrap()
        .child(key.into())
}

/// エラーバナー枠。危険色の淡い背景と明瞭な枠線を持つ。
pub fn error_banner_shell(theme: Theme) -> Div {
    let tint = mix_u32(theme.danger, theme.card, 14);
    div()
        .w_full()
        .px_3()
        .py_2()
        .rounded(R_MD)
        .border_1()
        .border_color(rgb(theme.danger))
        .bg(rgb(tint))
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .text_size(TEXT_SM)
        .text_color(rgb(theme.fg[0]))
}

/// セクション見出し。
pub fn section_heading(title: impl Into<SharedString>, theme: Theme) -> Div {
    div()
        .text_size(TEXT_XS)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(theme.fg[1]))
        .child(title.into())
}

/// 空状態案内。
pub fn empty_message(
    title: impl Into<SharedString>,
    detail: impl Into<SharedString>,
    theme: Theme,
) -> Div {
    div()
        .w_full()
        .p_4()
        .rounded(R_MD)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.bg[0]))
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .text_size(TEXT_SM)
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(theme.fg[0]))
                .child(title.into()),
        )
        .child(
            div()
                .text_size(TEXT_XS)
                .text_color(rgb(theme.fg[2]))
                .child(detail.into()),
        )
}
