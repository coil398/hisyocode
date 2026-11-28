//! デザイントークン。値は前の版（React UI）の配色・寸法に寄せている。一覧は notes の visual-tokens.md。
//! ダーク基準、ライトは同名の別値。切替は Theme の差し替えだけ。画面側は色や寸法をここから取る。

use std::sync::atomic::{AtomicBool, Ordering};

use gpui::prelude::*;
use gpui::{
    AnyView, App, AvailableSpace, Bounds, Div, Element, ElementId, Global, GlobalElementId,
    InspectorElementId, LayoutId, Pixels, Render, Rgba, ShapedLine, SharedString, Window,
    div, px, rgb, rgba, size,
};

static LIGHT: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Theme {
    /// [サイドバー, 背景, 控えめ面（入力・ボタン・選択）]
    pub bg: [u32; 3],
    /// [文字, 補助文字, さらに弱い文字]
    pub fg: [u32; 3],
    /// カード（行・吹き出し・設定の区画）
    pub card: u32,
    /// コード・端末の面
    pub log: u32,
    pub line: u32,
    pub line_strong: u32,
    pub ring: u32,
    /// 選択ピルやオンのチップ（lilac）
    pub accent: u32,
    pub on_accent: u32,
    /// 実行中
    pub success: u32,
    /// 要確認・承認待ち
    pub warn: u32,
    pub danger: u32,
    /// 応答待ち
    pub info: u32,
    pub idle: u32,
    pub done: u32,
}

impl Global for Theme {}

impl Theme {
    pub fn set_light(on: bool) {
        LIGHT.store(on, Ordering::Relaxed);
    }

    pub fn is_light() -> bool {
        LIGHT.load(Ordering::Relaxed)
    }

    pub fn current() -> Theme {
        if Self::is_light() {
            Self::LIGHT
        } else {
            Self::DARK
        }
    }

    pub const DARK: Theme = Theme {
        bg: [0x171924, 0x14161F, 0x262838],
        fg: [0xF4EFE6, 0xBDB8C2, 0x9E99A6],
        card: 0x1C1E2A,
        log: 0x12141C,
        line: 0x33343C,
        line_strong: 0x5A5860,
        ring: 0xC8B8E8,
        accent: 0xC8B8E8,
        on_accent: 0x14161F,
        success: 0x8EE0B8,
        warn: 0xF0C48A,
        danger: 0xF0A8B0,
        info: 0x8FD4E8,
        idle: 0xB8B0D0,
        done: 0xA8BCE8,
    };

    pub const LIGHT: Theme = Theme {
        bg: [0xEFE8DC, 0xF3EEE6, 0xEBE4D8],
        fg: [0x2A2830, 0x605B68, 0x716C78],
        card: 0xFFFAF4,
        log: 0xF7F2EA,
        line: 0xDCD6CF,
        line_strong: 0xA8A2A0,
        ring: 0x7A6AB0,
        accent: 0x7A6AB0,
        on_accent: 0xFFFAF4,
        success: 0x2F9D72,
        warn: 0xC4843A,
        danger: 0xC45A66,
        info: 0x2A8AA8,
        idle: 0x7A7490,
        done: 0x4A6EB0,
    };

    /// 透過の薄い色（約 16%）。バッジや選択の下地。
    pub fn tint(c: u32) -> Rgba {
        rgba((c << 8) | 0x29)
    }

    /// `color-mix(c pct%, base)` の近似。状態の行の下地に使う。
    pub fn mix(c: u32, base: u32, pct: u32) -> Rgba {
        rgb(mix_u32(c, base, pct))
    }

    /// チップの下地。
    pub fn chip_bg(&self, on: bool) -> Rgba {
        // 色を足さず、明るさの差だけでオンを示す。
        if on {
            Self::mix(self.fg[0], self.bg[2], 14)
        } else {
            rgb(self.bg[2])
        }
    }

    pub fn chip_fg(&self, on: bool) -> u32 {
        if on { self.fg[0] } else { self.fg[1] }
    }

    pub fn attention(&self) -> u32 {
        self.warn
    }

    /// 行の状態帯の色。
    pub fn status_bar(&self, kind: StatusTone) -> u32 {
        match kind {
            StatusTone::Running => self.success,
            StatusTone::Waiting => self.info,
            StatusTone::Watching => self.warn,
            StatusTone::Error => self.danger,
            StatusTone::Idle => self.idle,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusTone {
    Running,
    Waiting,
    Watching,
    Error,
    Idle,
}

pub const fn mix_u32(c: u32, base: u32, pct: u32) -> u32 {
    let pct = if pct > 100 { 100 } else { pct };
    (mix_ch(c, base, pct, 16) << 16) | (mix_ch(c, base, pct, 8) << 8) | mix_ch(c, base, pct, 0)
}

const fn mix_ch(c: u32, base: u32, pct: u32, shift: u32) -> u32 {
    let a = (c >> shift) & 0xFF;
    let b = (base >> shift) & 0xFF;
    ((a * pct + b * (100 - pct) + 50) / 100) & 0xFF
}

/// 余白。4px 刻み。
pub const SP_HALF: Pixels = px(2.);
pub const SP_1: Pixels = px(4.);
pub const SP_1_5: Pixels = px(6.);
pub const SP_2: Pixels = px(8.);
pub const SP_2_5: Pixels = px(10.);
pub const SP_3: Pixels = px(12.);
pub const SP_4: Pixels = px(16.);
pub const SP_5: Pixels = px(20.);
pub const SP_6: Pixels = px(24.);
pub const SP_8: Pixels = px(32.);
pub const SP_12: Pixels = px(48.);

/// 旧名。順に 2, 4, 8, 12, 16, 24, 32, 48。
pub const S: [Pixels; 8] = [SP_HALF, SP_1, SP_2, SP_3, SP_4, SP_6, SP_8, SP_12];

/// 角丸。xs 3 / sm 6 / md 10 / lg 14 / xl 18 / 丸。
pub const R_XS: Pixels = px(3.);
pub const R_SM: Pixels = px(6.);
pub const R_MD: Pixels = px(10.);
pub const R_LG: Pixels = px(14.);
pub const R_XL: Pixels = px(18.);
pub const R_FULL: Pixels = px(999.);
pub const R_CHIP: Pixels = R_FULL;
pub const R_CTRL: Pixels = R_SM;
pub const R_CARD: Pixels = R_MD;
pub const R_SHEET: Pixels = R_LG;

/// 文字。既定は sm（13px）。
pub const TEXT_MICRO: Pixels = px(11.);
pub const TEXT_XS: Pixels = px(12.);
pub const TEXT_SM: Pixels = px(13.);
pub const TEXT_BASE: Pixels = px(15.);
pub const TEXT_LG: Pixels = px(18.);
pub const TEXT_XL: Pixels = px(22.);

/// 寸法。
pub const TOPBAR_H: Pixels = px(48.);
pub const CONTROL_H: Pixels = px(32.);
pub const ROW_MIN_H: Pixels = px(44.);
pub const PALETTE_W: Pixels = px(512.);
pub const PALETTE_TOP: Pixels = px(80.);
pub const PALETTE_INPUT_H: Pixels = px(44.);
pub const PALETTE_ITEM_H: Pixels = px(36.);
pub const SHEET_W: Pixels = px(480.);
pub const DIALOG_W: Pixels = px(560.);
pub const SETTINGS_W: Pixels = px(640.);
pub const WIDE_W: Pixels = px(720.);
pub const CHAT_W: Pixels = px(760.);

/// 幅を測り直して一行に収める。
pub fn single_line(text: impl Into<SharedString>) -> Div {
    div().min_w_0().overflow_hidden().child(SingleLine(text.into()))
}

struct SingleLine(SharedString);

impl IntoElement for SingleLine {
    type Element = Self;

    fn into_element(self) -> Self { self }
}

impl Element for SingleLine {
    type RequestLayoutState = ShapedLine;
    type PrepaintState = Option<ShapedLine>;

    fn id(&self) -> Option<ElementId> { None }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> { None }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, ShapedLine) {
        let text = if self.0.contains('\n') {
            self.0.split_whitespace().collect::<Vec<_>>().join(" ").into()
        } else {
            self.0.clone()
        };
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let line = window.text_system().shape_line(text.clone(), font_size, &[style.to_run(text.len())], None);
        let width = line.width.ceil();
        let height = window.line_height();
        let id = window.request_measured_layout(gpui::Style::default(), move |known, available, _, _| {
            let available = match available.width {
                AvailableSpace::Definite(width) => width,
                _ => width,
            };
            size(known.width.unwrap_or(width.min(available)), height)
        });
        (id, line)
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        line: &mut ShapedLine,
        window: &mut Window,
        _: &mut App,
    ) -> Option<ShapedLine> {
        let width = bounds.size.width;
        if line.width <= width {
            return Some(line.clone());
        }
        // レイアウト後の実幅とフォールバック書体の字幅で省略位置を決める。
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let shape = |text: SharedString| {
            window.text_system().shape_line(text.clone(), font_size, &[style.to_run(text.len())], None)
        };
        let suffix = shape("…".into());
        if suffix.width > width {
            return None;
        }
        let mut end = line.text.char_indices().take_while(|(index, _)| {
            line.x_for_index(*index) <= width - suffix.width
        }).last().map_or(0, |(index, _)| index);
        while end > 0 {
            let shortened = shape(format!("{}…", line.text[..end].trim_end()).into());
            if shortened.width <= width {
                return Some(shortened);
            }
            end = line.text[..end].char_indices().next_back().map_or(0, |(index, _)| index);
        }
        Some(suffix)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut ShapedLine,
        line: &mut Option<ShapedLine>,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some(line) = line {
            let _ = line.paint(bounds.origin, window.line_height(), window, cx);
        }
    }
}

struct Tooltip(SharedString);

struct HideHoverTooltips(bool);

impl Global for HideHoverTooltips {}

pub(crate) fn hide_hover_tooltips(cx: &mut App, hide: bool) {
    if cx.try_global::<HideHoverTooltips>().is_none_or(|state| state.0 != hide) {
        cx.set_global(HideHoverTooltips(hide));
    }
}

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        div().when(hover_tooltips_visible(cx), |_| tooltip_panel().child(self.0.clone()))
    }
}

pub(crate) fn hover_tooltips_visible(cx: &App) -> bool {
    !cx.try_global::<HideHoverTooltips>().is_some_and(|state| state.0)
}

pub(crate) fn tooltip_panel() -> Div {
    let theme = Theme::current();
    div().max_w(px(360.)).px_2().py_1().rounded(R_SM).bg(rgb(theme.card))
        .border_1().border_color(rgb(theme.line_strong))
        .text_size(TEXT_XS).text_color(rgb(theme.fg[0]))
}

pub fn tooltip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let text = text.into();
    move |_, cx| cx.new(|_| Tooltip(text.clone())).into()
}

pub fn logo() -> std::sync::Arc<gpui::Image> {
    static LOGO: std::sync::LazyLock<std::sync::Arc<gpui::Image>> = std::sync::LazyLock::new(|| {
        std::sync::Arc::new(gpui::Image::from_bytes(
            gpui::ImageFormat::Png, include_bytes!("../assets/logo-48.png").to_vec(),
        ))
    });
    LOGO.clone()
}

/// 状態を示す小さな点（6px）。縦帯や色付きの下地は使わない。
pub fn dot(color: u32) -> gpui::Div {
    gpui::div()
        .flex_shrink_0()
        .size(px(6.))
        .rounded(R_FULL)
        .bg(rgb(color))
}

/// 本文と等幅のフォント。macOS は和文の読めるもの、他は既定。
pub fn font_sans() -> Option<&'static str> {
    if cfg!(target_os = "macos") {
        Some("Hiragino Sans")
    } else {
        None
    }
}

pub fn font_mono() -> &'static str {
    if cfg!(target_os = "macos") {
        "Menlo"
    } else {
        "monospace"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mix_blends_like_color_mix() {
        assert_eq!(mix_u32(0xFFFFFF, 0x000000, 50), 0x808080);
        assert_eq!(mix_u32(0x8EE0B8, 0x1C1E2A, 0), 0x1C1E2A);
        assert_eq!(mix_u32(0x8EE0B8, 0x1C1E2A, 100), 0x8EE0B8);
    }

    #[test]
    fn both_themes_keep_text_readable() {
        // 文字と背景の明るさの差が十分にあること（大まかな確認）。
        fn luma(c: u32) -> i32 {
            let r = ((c >> 16) & 0xFF) as i32;
            let g = ((c >> 8) & 0xFF) as i32;
            let b = (c & 0xFF) as i32;
            (r * 299 + g * 587 + b * 114) / 1000
        }
        for theme in [Theme::DARK, Theme::LIGHT] {
            assert!((luma(theme.fg[0]) - luma(theme.bg[1])).abs() > 150);
            assert!((luma(theme.fg[1]) - luma(theme.card)).abs() > 70);
        }
    }

    #[test]
    fn no_colored_side_bars_or_gradients_on_screens() {
        // 状態は小さな点か文字で示す。左端の色帯・グラデーションは使わない（利用者の指示）。
        for (name, src) in [
            ("root.rs", include_str!("root.rs")),
            ("session_list.rs", include_str!("session_list.rs")),
            ("palette.rs", include_str!("palette.rs")),
            ("composer.rs", include_str!("composer.rs")),
            ("settings.rs", include_str!("settings.rs")),
            ("live.rs", include_str!("live.rs")),
        ] {
            for banned in [".border_l(", ".border_l_1(", ".border_l_2(", ".border_l_4(", "linear_gradient", ".shadow_"] {
                assert!(!src.contains(banned), "{name} uses {banned}");
            }
        }
    }

    #[test]
    fn previous_palette_values() {
        assert_eq!(Theme::DARK.bg[1], 0x14161F);
        assert_eq!(Theme::DARK.card, 0x1C1E2A);
        assert_eq!(Theme::LIGHT.bg[1], 0xF3EEE6);
        assert_eq!(R_MD, px(10.));
        assert_eq!(TEXT_SM, px(13.));
    }
}
