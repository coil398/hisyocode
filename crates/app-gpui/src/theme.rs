//! デザイントークン。値の正本は design-system.config.json。
//! ダーク基準、ライトは同名の別値。切替は Theme の差し替えだけ。画面側は色や寸法をここから取る。

#[cfg(test)]
use std::cell::Cell;
#[cfg(not(test))]
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};

use std::{cell::RefCell, collections::HashMap, time::Duration};

use gpui::prelude::*;
use gpui::{
    AnyView, App, AvailableSpace, Bounds, Div, Element, ElementId, Font, Global, GlobalElementId,
    Hsla, InspectorElementId, LayoutId, Pixels, Rems, Render, Rgba, ShapedLine, SharedString, TextRun, Window,
    div, px, rgb, rgba, size,
};

#[cfg(not(test))]
static LIGHT: AtomicBool = AtomicBool::new(false);
#[cfg(not(test))]
static PRESET: AtomicU8 = AtomicU8::new(0);

#[cfg(test)]
thread_local! {
    static LIGHT: Cell<bool> = const { Cell::new(false) };
    static PRESET: Cell<u8> = const { Cell::new(0) };
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ThemePreset {
    #[default]
    Default,
    Claude,
    Codex,
    Antigravity,
    Grok,
    /// 自分で作った・取り込んだテーマ。`custom_theme` の一覧の番号。
    Custom(u8),
}

impl ThemePreset {
    pub const ALL: [Self; 5] = [
        Self::Default,
        Self::Claude,
        Self::Codex,
        Self::Antigravity,
        Self::Grok,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Antigravity => "antigravity",
            Self::Grok => "grok",
            Self::Custom(index) => crate::custom_theme::get(index).map_or("default", |custom| custom.id),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Default => "標準",
            Self::Claude => "Claude",
            Self::Codex => "Codex",
            Self::Antigravity => "Antigravity",
            Self::Grok => "Grok",
            Self::Custom(index) => crate::custom_theme::get(index).map_or("標準", |custom| custom.name),
        }
    }

    pub fn from_id(id: &str) -> Self {
        match id.trim().to_ascii_lowercase().as_str() {
            "claude" => Self::Claude,
            "codex" => Self::Codex,
            "antigravity" | "agy" => Self::Antigravity,
            "grok" => Self::Grok,
            id => crate::custom_theme::find(id).map_or(Self::Default, Self::Custom),
        }
    }

    pub const fn next(self) -> Self {
        match self {
            Self::Default => Self::Claude,
            Self::Claude => Self::Codex,
            Self::Codex => Self::Antigravity,
            Self::Antigravity => Self::Grok,
            Self::Grok | Self::Custom(_) => Self::Default,
        }
    }

    const fn to_u8(self) -> u8 {
        match self {
            Self::Default => 0,
            Self::Claude => 1,
            Self::Codex => 2,
            Self::Antigravity => 3,
            Self::Grok => 4,
            Self::Custom(index) => 16 + index,
        }
    }

    const fn from_u8(v: u8) -> Self {
        match v {
            16.. => Self::Custom(v - 16),
            1 => Self::Claude,
            2 => Self::Codex,
            3 => Self::Antigravity,
            4 => Self::Grok,
            _ => Self::Default,
        }
    }

    pub fn theme(self, light: bool) -> Theme {
        if let Self::Custom(index) = self {
            return crate::custom_theme::get(index)
                .and_then(|custom| if light { custom.light } else { custom.dark })
                .unwrap_or(if light { DEFAULT_LIGHT } else { DEFAULT_DARK });
        }
        match (self, light) {
            (Self::Default, false) => DEFAULT_DARK,
            (Self::Default, true) => DEFAULT_LIGHT,
            (Self::Claude, false) => CLAUDE_DARK,
            (Self::Claude, true) => CLAUDE_LIGHT,
            (Self::Codex, false) => CODEX_DARK,
            (Self::Codex, true) => CODEX_LIGHT,
            (Self::Antigravity, false) => ANTIGRAVITY_DARK,
            (Self::Antigravity, true) => ANTIGRAVITY_LIGHT,
            (Self::Grok, false) => GROK_DARK,
            (Self::Grok, true) => GROK_LIGHT,
            (Self::Custom(_), _) => unreachable!(),
        }
    }
}

const DEFAULT_DARK: Theme = Theme {
    bg: [0x16171A, 0x1B1C20, 0x282A30],
    fg: [0xE8EAEE, 0xB6BAC4, 0xA1A6B2],
    card: 0x212328,
    log: 0x131417,
    line: 0x2F323A,
    line_strong: 0x7D8290,
    ring: 0x7FA8DC,
    accent: 0x7FA8DC,
    on_accent: 0x13171F,
    success: 0x74C99E,
    warn: 0xDFB76D,
    danger: 0xEA8A8A,
    info: 0x82BEDC,
    idle: 0xA4A9B5,
    done: 0x9EB5DA,
};

const DEFAULT_LIGHT: Theme = Theme {
    bg: [0xF1F1EE, 0xF9F9F7, 0xE7E7E2],
    fg: [0x1D1F23, 0x4C5058, 0x575B64],
    card: 0xFFFFFF,
    log: 0xF3F3EF,
    line: 0xDCDCD6,
    line_strong: 0x70737C,
    ring: 0x2B5B96,
    accent: 0x2B5B96,
    on_accent: 0xFFFFFF,
    success: 0x1E694C,
    warn: 0x7D5010,
    danger: 0xAB3039,
    info: 0x205C7D,
    idle: 0x545861,
    done: 0x335484,
};

const CLAUDE_DARK: Theme = Theme {
    bg: [0x181614, 0x1F1C19, 0x2D2925],
    fg: [0xEFECE6, 0xC2BCB2, 0xACA59A],
    card: 0x26221F,
    log: 0x141210,
    line: 0x37322D,
    line_strong: 0x8A8278,
    ring: 0xE68F6E,
    accent: 0xE68F6E,
    on_accent: 0x1C1410,
    success: 0x7BC999,
    warn: 0xE5BA6B,
    danger: 0xEE8B84,
    info: 0x87BEDA,
    idle: 0xADA69B,
    done: 0xE0A88A,
};

const CLAUDE_LIGHT: Theme = Theme {
    bg: [0xF2EDE5, 0xFAF7F2, 0xE8E1D6],
    fg: [0x221E1A, 0x504942, 0x5B544C],
    card: 0xFFFFFF,
    log: 0xF4EFE7,
    line: 0xDED6CA,
    line_strong: 0x776E64,
    ring: 0xA94424,
    accent: 0xA94424,
    on_accent: 0xFFFFFF,
    success: 0x1D6949,
    warn: 0x7D4F0E,
    danger: 0xAC2F34,
    info: 0x1F5B7B,
    idle: 0x58514A,
    done: 0x8F4B2C,
};

const CODEX_DARK: Theme = Theme {
    bg: [0x121318, 0x17181E, 0x242630],
    fg: [0xECEEF5, 0xB8BCD0, 0xA0A6BD],
    card: 0x1D1F27,
    log: 0x0F1014,
    line: 0x2C2F3D,
    line_strong: 0x7C8299,
    ring: 0x8EA4FF,
    accent: 0x8EA4FF,
    on_accent: 0x111424,
    success: 0x70CCA2,
    warn: 0xDFB86E,
    danger: 0xEC8A92,
    info: 0x7EC0E4,
    idle: 0xA2A8BE,
    done: 0xA9A6F5,
};

const CODEX_LIGHT: Theme = Theme {
    bg: [0xEFF1F7, 0xF8F9FC, 0xE3E6F0],
    fg: [0x181A24, 0x464A5E, 0x52576E],
    card: 0xFFFFFF,
    log: 0xF2F4FA,
    line: 0xD8DCE8,
    line_strong: 0x6C7188,
    ring: 0x3945BE,
    accent: 0x3945BE,
    on_accent: 0xFFFFFF,
    success: 0x1B694D,
    warn: 0x7C5010,
    danger: 0xAA2F3D,
    info: 0x1E5A82,
    idle: 0x50556B,
    done: 0x4B49A8,
};

const ANTIGRAVITY_DARK: Theme = Theme {
    bg: [0x11151E, 0x151B26, 0x212938],
    fg: [0xEBF0F8, 0xB4C0D4, 0x9CA9C0],
    card: 0x1B2230,
    log: 0x0E1219,
    line: 0x293346,
    line_strong: 0x77869F,
    ring: 0x75B0FF,
    accent: 0x75B0FF,
    on_accent: 0x0D1624,
    success: 0x63D19B,
    warn: 0xE8C064,
    danger: 0xF28B88,
    info: 0x72C4EB,
    idle: 0x9FAAC0,
    done: 0x8EB8F5,
};

const ANTIGRAVITY_LIGHT: Theme = Theme {
    bg: [0xECF1F8, 0xF6F9FD, 0xDFE7F2],
    fg: [0x161E2B, 0x434E61, 0x4E5B70],
    card: 0xFFFFFF,
    log: 0xF0F4FA,
    line: 0xD4DEEC,
    line_strong: 0x67758C,
    ring: 0x1A5FC8,
    accent: 0x1A5FC8,
    on_accent: 0xFFFFFF,
    success: 0x166A46,
    warn: 0x7D500A,
    danger: 0xB22C34,
    info: 0x145E86,
    idle: 0x4D596E,
    done: 0x2659A8,
};

const GROK_DARK: Theme = Theme {
    bg: [0x111112, 0x161618, 0x242427],
    fg: [0xF0F0F2, 0xBCBCC2, 0xA4A4AC],
    card: 0x1D1D20,
    log: 0x0D0D0E,
    line: 0x2D2D32,
    line_strong: 0x82828A,
    ring: 0xD6D8DE,
    accent: 0xE4E6EB,
    on_accent: 0x121214,
    success: 0x78C89E,
    warn: 0xDEC074,
    danger: 0xEA8C8C,
    info: 0x8ABEDC,
    idle: 0xA6A6AE,
    done: 0xC2C4CC,
};

const GROK_LIGHT: Theme = Theme {
    bg: [0xEFEFEF, 0xFAFAFA, 0xE5E5E5],
    fg: [0x161618, 0x4A4A50, 0x56565C],
    card: 0xFFFFFF,
    log: 0xF3F3F3,
    line: 0xDADADE,
    line_strong: 0x6E6E76,
    ring: 0x26262B,
    accent: 0x222226,
    on_accent: 0xFFFFFF,
    success: 0x1D684B,
    warn: 0x7C5112,
    danger: 0xA93038,
    info: 0x225B7A,
    idle: 0x53535A,
    done: 0x3E3E45,
};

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
    /// 主操作・フォーカス枠・オンスイッチ用の控えめなアクセント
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
    /// WCAG 2.1 のコントラスト比。
    pub fn contrast(a: u32, b: u32) -> f64 {
        fn channel(c: u32) -> f64 {
            let s = f64::from(c & 0xFF) / 255.0;
            if s <= 0.03928 { s / 12.92 } else { ((s + 0.055) / 1.055).powf(2.4) }
        }
        fn luminance(rgb: u32) -> f64 {
            0.2126 * channel(rgb >> 16) + 0.7152 * channel(rgb >> 8) + 0.0722 * channel(rgb)
        }
        let (la, lb) = (luminance(a), luminance(b));
        (la.max(lb) + 0.05) / (la.min(lb) + 0.05)
    }

    /// 面に対して基準（文字 4.5、枠・フォーカス 3.0）を満たさない組み合わせ。
    pub fn contrast_issues(&self) -> Vec<String> {
        let surfaces = [
            ("サイドバー", self.bg[0]),
            ("背景", self.bg[1]),
            ("控えめな面", self.bg[2]),
            ("カード", self.card),
            ("コード面", self.log),
        ];
        let texts = [
            ("文字", self.fg[0]),
            ("補助文字", self.fg[1]),
            ("弱い文字", self.fg[2]),
            ("アクセント", self.accent),
            ("実行中", self.success),
            ("要対応", self.warn),
            ("エラー", self.danger),
            ("応答中", self.info),
            ("待機", self.idle),
            ("完了", self.done),
        ];
        let edges = [("フォーカス枠", self.ring), ("枠線", self.line_strong)];
        let mut issues = Vec::new();
        for (group, minimum) in [(&texts[..], 4.5), (&edges[..], 3.0)] {
            for (name, color) in group {
                for (surface, background) in surfaces {
                    let ratio = Self::contrast(*color, background);
                    if ratio < minimum {
                        issues.push(format!("{name}と{surface}のコントラストが {ratio:.1}:1 です（{minimum:.1}:1 以上が必要）"));
                    }
                }
            }
        }
        let ratio = Self::contrast(self.on_accent, self.accent);
        if ratio < 4.5 {
            issues.push(format!("アクセント上の文字のコントラストが {ratio:.1}:1 です（4.5:1 以上が必要）"));
        }
        issues
    }

    pub fn scrim(self) -> Rgba {
        rgba((self.bg[1] << 8) | 0xB3)
    }

    pub fn set_light(on: bool) {
        #[cfg(not(test))]
        LIGHT.store(on, Ordering::Relaxed);
        #[cfg(test)]
        LIGHT.with(|cell| cell.set(on));
    }

    pub fn is_light() -> bool {
        #[cfg(not(test))]
        {
            LIGHT.load(Ordering::Relaxed)
        }
        #[cfg(test)]
        {
            LIGHT.with(Cell::get)
        }
    }

    pub fn set_preset(preset: ThemePreset) {
        #[cfg(not(test))]
        PRESET.store(preset.to_u8(), Ordering::Relaxed);
        #[cfg(test)]
        PRESET.with(|cell| cell.set(preset.to_u8()));
    }

    pub fn preset() -> ThemePreset {
        #[cfg(not(test))]
        let raw = PRESET.load(Ordering::Relaxed);
        #[cfg(test)]
        let raw = PRESET.with(Cell::get);
        ThemePreset::from_u8(raw)
    }

    pub fn current() -> Theme {
        Self::preset().theme(Self::is_light())
    }

    pub const DARK: Theme = DEFAULT_DARK;
    pub const LIGHT: Theme = DEFAULT_LIGHT;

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

/// 角丸。xs 3 / sm 5 / md 8 / lg 12 / xl 16 / 丸。
pub const R_XS: Pixels = px(3.);
pub const R_SM: Pixels = px(5.);
pub const R_MD: Pixels = px(8.);
pub const R_LG: Pixels = px(12.);
pub const R_XL: Pixels = px(16.);
pub const R_FULL: Pixels = px(999.);
pub const R_CHIP: Pixels = R_FULL;
pub const R_CTRL: Pixels = R_SM;
pub const R_CARD: Pixels = R_MD;
pub const R_SHEET: Pixels = R_LG;

/// 独自テーマの色の選択肢。アクセント色を差し替えた独自テーマを作る。
pub const ACCENTS: [(&str, u32); 8] = [
    ("青", ACCENT_BLUE),
    ("水色", ACCENT_CYAN),
    ("緑", ACCENT_GREEN),
    ("黄", ACCENT_YELLOW),
    ("橙", ACCENT_ORANGE),
    ("赤", ACCENT_RED),
    ("桃", ACCENT_PINK),
    ("紫", ACCENT_PURPLE),
];
pub const ACCENT_BLUE: u32 = 0x4F8CF7;
pub const ACCENT_CYAN: u32 = 0x2FB3D1;
pub const ACCENT_GREEN: u32 = 0x3FAE74;
pub const ACCENT_YELLOW: u32 = 0xD9A92B;
pub const ACCENT_RED: u32 = 0xE0545C;
pub const ACCENT_ORANGE: u32 = 0xE0803A;
pub const ACCENT_PINK: u32 = 0xE060A0;
pub const ACCENT_PURPLE: u32 = 0x9B73E0;
pub const BLACK: u32 = 0x000000;
pub const WHITE: u32 = 0xFFFFFF;

pub const QR_DARK: u32 = BLACK;
pub const QR_LIGHT: u32 = WHITE;

const STANDARD_REM_PX: f32 = 16.;

pub fn text_rem_size(text_size: hisyocode_core::ui_prefs::TextSize) -> Pixels {
    use hisyocode_core::ui_prefs::TextSize;
    px(STANDARD_REM_PX * match text_size {
        TextSize::Small => 0.9,
        TextSize::Standard => 1.,
        TextSize::Large => 1.1,
    })
}

/// 標準時のピクセル値を、文字と一緒に伸縮する寸法にする。
pub const fn text_units(pixels: f32) -> Rems {
    Rems(pixels / STANDARD_REM_PX)
}

/// 文字。標準は sm（13px）。
pub const TEXT_MICRO: Rems = text_units(11.);
pub const TEXT_XS: Rems = text_units(12.);
pub const TEXT_SM: Rems = text_units(13.);
pub const TEXT_BASE: Rems = text_units(15.);
pub const TEXT_LG: Rems = text_units(18.);
pub const TEXT_XL: Rems = text_units(22.);
pub const TEXT_TITLE: Rems = text_units(24.);

/// 寸法。
pub const TOPBAR_H: Rems = text_units(44.);
pub const CODE_HEADER_H: Rems = text_units(28.);
pub const COPY_FEEDBACK: Duration = Duration::from_millis(1500);
pub const CONTROL_SM_H: Rems = text_units(26.);
pub const CONTROL_H: Rems = text_units(32.);
/// 差分の1行・ハンク見出し・ファイル見出しの高さ。次の変更への移動がこの値で位置を数える。
pub const DIFF_LINE_H: Rems = text_units(18.);
pub const DIFF_HUNK_H: Rems = CONTROL_SM_H;
pub const DIFF_FILE_H: Rems = text_units(34.);
pub const ROW_MIN_H: Rems = text_units(44.);
pub const SIDEBAR_ROW_MIN_H: Rems = text_units(40.);
pub const PALETTE_W: Pixels = px(512.);
pub const PALETTE_TOP: Pixels = px(80.);
pub const PALETTE_INPUT_H: Rems = text_units(44.);
pub const PALETTE_ITEM_H: Rems = text_units(36.);
pub const SHEET_W: Pixels = px(480.);
pub const DIALOG_W: Pixels = px(560.);
pub const SETTINGS_W: Pixels = px(640.);
pub const WIDE_W: Pixels = px(720.);
/// この幅以下では右パネルを会話の上に重ねる。
pub const NARROW_W: Pixels = px(1024.);
/// サイドセッションを会話と並べるときに会話へ残す最小幅。
pub const SIDE_FLOW_MIN_W: Pixels = px(480.);
pub const SIDEBAR_FOOTER_INLINE_W: Pixels = px(264.);
pub const THREAD_MENU_MAX_H: Pixels = px(490.);
pub const THREAD_INFO_COST_W: Pixels = px(60.);
pub const CHAT_W: Pixels = px(760.);

pub const RIGHT_PANEL_W_MIN_PX: f32 = 248.;
pub const RIGHT_PANEL_W_MIN: Pixels = px(RIGHT_PANEL_W_MIN_PX);
pub const SETTINGS_NAV_W: Pixels = px(212.);
pub const MENU_W_MIN: Pixels = px(200.);
pub const MENU_W_MAX: Pixels = px(320.);
pub const TOUCH_TARGET: Pixels = px(44.);

pub const Z_INLINE: usize = 0;
pub const Z_FLOAT: usize = 1;
pub const Z_POPOVER: usize = 2;
pub const Z_MENU: usize = 3;
pub const Z_TOAST: usize = 4;

pub const MOTION_FAST: Duration = Duration::from_millis(120);
pub const MOTION_POP: Duration = Duration::from_millis(160);
pub const MOTION_BASE: Duration = Duration::from_millis(220);
pub const MOTION_DELIBERATE: Duration = Duration::from_millis(420);
pub const MOTION_SHIMMER: Duration = Duration::from_millis(1800);
pub const MOTION_PULSE: Duration = Duration::from_millis(1600);
pub const MOTION_DELAY_TOOLTIP: Duration = Duration::from_millis(500);
pub const MOTION_DELAY_SKELETON: Duration = Duration::from_millis(300);
pub const MOTION_SHIFT: Pixels = px(4.);
const EASING: [f32; 4] = [0.2, 0.8, 0.2, 1.];
const EASING_EXIT: [f32; 4] = [0.4, 0., 1., 1.];

pub(crate) const FLOATING_SHADOW_RGBA: u32 = 0x00000033;
pub(crate) const FLOATING_SHADOW_OFFSET: gpui::Point<Pixels> = gpui::Point { x: px(0.), y: px(4.) };
pub(crate) const FLOATING_SHADOW_BLUR: Pixels = px(16.);
pub(crate) const FLOATING_SHADOW_SPREAD: Pixels = px(0.);

pub fn ease_out(t: f32) -> f32 { cubic_bezier(t, EASING) }

pub fn ease_exit(t: f32) -> f32 { cubic_bezier(t, EASING_EXIT) }

fn cubic_bezier(t: f32, [x1, y1, x2, y2]: [f32; 4]) -> f32 {
    if t <= 0. || t >= 1. {
        return t.clamp(0., 1.);
    }
    let sample = |u: f32, a: f32, b: f32| {
        let inverse = 1. - u;
        3. * inverse * inverse * u * a + 3. * inverse * u * u * b + u * u * u
    };
    let (mut lo, mut hi) = (0., 1.);
    for _ in 0..16 {
        let mid = (lo + hi) / 2.;
        if sample(mid, x1, x2) < t {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    sample((lo + hi) / 2., y1, y2)
}

pub(crate) struct MotionPreference {
    pub system: bool,
    pub setting: hisyocode_core::ui_prefs::ReducedMotion,
}

impl Global for MotionPreference {}

pub fn reduce_motion(cx: &App) -> bool {
    // Headless views opt into animation explicitly. The application always initializes its setting.
    cx.try_global::<MotionPreference>()
        .is_none_or(|preference| preference.setting.enabled(preference.system))
}

pub fn remeasure_text_rows(list: &gpui::ListState, scale_change: f32) {
    let count = list.item_count();
    let mut top = list.logical_scroll_top();
    list.reset(count);
    if top.item_ix < count {
        top.offset_in_item *= scale_change;
        list.scroll_to(top);
    }
}

/// 幅を測り直して一行に収める。
pub fn single_line(text: impl Into<SharedString>) -> Div {
    single_line_element(text.into(), None)
}

#[cfg(test)]
pub(crate) mod hover_test {
    use super::*;
    use gpui::{canvas, FontWeight, Hsla, Size};
    use std::collections::HashMap;

    #[derive(Clone, Copy, Debug)]
    pub(crate) struct LabelMetrics {
        pub bounds: Bounds<Pixels>,
        pub text_size: Size<Pixels>,
        pub weight: FontWeight,
        pub color: Hsla,
    }

    pub(crate) struct Labels(pub HashMap<SharedString, Option<LabelMetrics>>);
    impl Global for Labels {}

    // Hover styles are applied during paint, after layout has measured the text.
    pub(crate) fn measure_label(label: Div, text: SharedString) -> Div {
        label.child(canvas(|_, _, _| (), move |bounds, (), window, cx| {
            record_label(&text, bounds, window, cx);
        }).absolute().inset_0())
    }

    pub(super) fn record_label(text: &SharedString, bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        if !cx.has_global::<Labels>() {
            return;
        }
        if let Some(metrics) = cx.global_mut::<Labels>().0.get_mut(text) {
            let style = window.text_style();
            let font_size = style.font_size.to_pixels(window.rem_size());
            let run = style.to_run(text.len());
            let line = window.text_system().shape_line(text.clone(), font_size, &[run], None);
            *metrics = Some(LabelMetrics {
                bounds,
                text_size: size(line.width, window.line_height()),
                weight: style.font_weight,
                color: style.color,
            });
        }
    }
}

type SingleLinePaint = Box<dyn Fn(Bounds<Pixels>, &ShapedLine, usize, &mut Window, &mut App)>;

pub(crate) fn single_line_with_paint(
    text: SharedString,
    after_paint: impl Fn(Bounds<Pixels>, &ShapedLine, usize, &mut Window, &mut App) + 'static,
) -> Div {
    single_line_element(text, Some(Box::new(after_paint)))
}

fn single_line_element(text: SharedString, after_paint: Option<SingleLinePaint>) -> Div {
    div().min_w_0().overflow_hidden().child(SingleLine { text, after_paint })
}

struct SingleLine {
    text: SharedString,
    after_paint: Option<SingleLinePaint>,
}

type TruncatedLine = Option<(ShapedLine, Hsla, usize)>;

struct Truncation {
    width: Pixels,
    layout_font: Font,
    layout_font_size: Pixels,
    font_size: Pixels,
    run: TextRun,
    line: TruncatedLine,
}

#[derive(Default)]
struct SingleLineCache {
    ellipsis_widths: RefCell<HashMap<(Font, Pixels), Pixels>>,
    truncations: RefCell<HashMap<SharedString, Truncation>>,
}

impl Global for SingleLineCache {}

fn ellipsis_prefix(line: &ShapedLine, available: Pixels) -> usize {
    let mut boundaries = Vec::new();
    let mut required_width = px(0.);
    // x_for_index uses the first glyph whose byte index covers the boundary.
    // Keep those glyphs in paint order, including when bidi reorders indices.
    for glyph in line.runs.iter().flat_map(|run| &run.glyphs) {
        if boundaries.last().is_none_or(|&(index, _)| glyph.index > index) {
            required_width = required_width.max(glyph.position.x);
            boundaries.push((glyph.index, required_width));
        }
    }
    let fit = boundaries.partition_point(|&(_, width)| width <= available);
    let end = boundaries[..fit].last().map_or(0, |&(index, _)| index);
    line.text.floor_char_boundary(end.min(line.text.len().saturating_sub(1)))
}

fn truncate_line(
    line: &ShapedLine,
    width: Pixels,
    ellipsis_width: Pixels,
    color: Hsla,
    shape: impl Fn(SharedString) -> ShapedLine,
) -> TruncatedLine {
    if ellipsis_width > width {
        return None;
    }

    let mut prefix = line.text[..ellipsis_prefix(line, width - ellipsis_width)].trim_end();
    while !prefix.is_empty() {
        let shortened = shape(format!("{prefix}…").into());
        if shortened.width <= width {
            return Some((shortened, color, prefix.len()));
        }
        // The ellipsis can change the shaping of the preceding cluster. Test
        // remaining candidates in order so contextual substitutions stay exact.
        let (end, _) = prefix.char_indices().next_back().unwrap();
        prefix = prefix[..end].trim_end();
    }
    Some((shape("…".into()), color, 0))
}

impl IntoElement for SingleLine {
    type Element = Self;

    fn into_element(self) -> Self { self }
}

impl Element for SingleLine {
    type RequestLayoutState = (ShapedLine, TextRun);
    type PrepaintState = TruncatedLine;

    fn id(&self) -> Option<ElementId> { None }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> { None }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        _: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let text = if self.text.contains('\n') {
            self.text.split_whitespace().collect::<Vec<_>>().join(" ").into()
        } else {
            self.text.clone()
        };
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let run = style.to_run(text.len());
        let line = window.text_system().shape_line(text, font_size, std::slice::from_ref(&run), None);
        let width = line.width.ceil();
        let height = window.line_height();
        let id = window.request_measured_layout(gpui::Style::default(), move |known, available, _, _| {
            let available = match available.width {
                AvailableSpace::Definite(width) => width,
                _ => width,
            };
            size(known.width.unwrap_or(width.min(available)), height)
        });
        (id, (line, run))
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        state: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let (line, layout_run) = state;
        let width = bounds.size.width;
        if line.width <= width {
            return Some((line.clone(), layout_run.color, line.len()));
        }
        let style = window.text_style();
        let font_size = style.font_size.to_pixels(window.rem_size());
        let run = style.to_run(line.text.len());
        if cx.try_global::<SingleLineCache>().is_none() {
            cx.set_global(SingleLineCache::default());
        }
        let cache = cx.global::<SingleLineCache>();
        let mut truncations = cache.truncations.borrow_mut();
        if let Some(cached) = truncations.get(&line.text).filter(|cached| {
            cached.width == width && cached.layout_font == layout_run.font
                && cached.layout_font_size == line.font_size
                && cached.font_size == font_size && cached.run == run
        }) {
            return cached.line.clone();
        }

        let shape = |text: SharedString| {
            window.text_system().shape_line(text.clone(), font_size, &[style.to_run(text.len())], None)
        };
        let ellipsis_width = {
            let mut widths = cache.ellipsis_widths.borrow_mut();
            let key = (run.font.clone(), font_size);
            if let Some(&width) = widths.get(&key) {
                width
            } else {
                if widths.len() == 64 {
                    widths.clear();
                }
                let width = shape("…".into()).width;
                widths.insert(key, width);
                width
            }
        };
        let shortened = truncate_line(line, width, ellipsis_width, run.color, shape);
        if truncations.len() == 1024 && !truncations.contains_key(&line.text) {
            truncations.clear();
        }
        truncations.insert(line.text.clone(), Truncation {
            width,
            layout_font: layout_run.font.clone(),
            layout_font_size: line.font_size,
            font_size,
            run,
            line: shortened.clone(),
        });
        shortened
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        line: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        if let Some((line, shaped_color, visible_len)) = line {
            #[cfg(test)]
            hover_test::record_label(&self.text, bounds, window, cx);
            let current = window.text_style();
            let height = window.line_height();
            let recolored;
            let painted = if current.color != *shaped_color {
                let font_size = current.font_size.to_pixels(window.rem_size());
                recolored = window.text_system().shape_line(
                    line.text.clone(),
                    font_size,
                    &[current.to_run(line.text.len())],
                    None,
                );
                &recolored
            } else {
                line
            };
            let _ = painted.paint(bounds.origin, height, window, cx);
            if let Some(after_paint) = &self.after_paint {
                after_paint(bounds, painted, *visible_len, window, cx);
            }
        }
    }
}

struct Tooltip(SharedString, Option<&'static str>);

struct HideHoverTooltips(bool);

impl Global for HideHoverTooltips {}

/// 開いているポップオーバーのきっかけ。そのツールチップは消す。
struct OpenTriggers(Vec<&'static str>);

impl Global for OpenTriggers {}

pub(crate) fn set_open_triggers(cx: &mut App, open: Vec<&'static str>) {
    if cx.try_global::<OpenTriggers>().is_none_or(|state| state.0 != open) {
        cx.set_global(OpenTriggers(open));
    }
}

pub(crate) fn hide_hover_tooltips(cx: &mut App, hide: bool) {
    if cx.try_global::<HideHoverTooltips>().is_none_or(|state| state.0 != hide) {
        cx.set_global(HideHoverTooltips(hide));
    }
}

impl Render for Tooltip {
    fn render(&mut self, _: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let trigger_open = self.1.is_some_and(|id| cx.try_global::<OpenTriggers>().is_some_and(|state| state.0.contains(&id)));
        div().when(hover_tooltips_visible(cx) && !trigger_open, |tooltip| tooltip.child(crate::ui::surface_motion(
            "tooltip-motion", tooltip_panel().child(self.0.clone()), MOTION_POP, MOTION_SHIFT,
        )))
    }
}

pub(crate) fn hover_tooltips_visible(cx: &App) -> bool {
    !cx.try_global::<HideHoverTooltips>().is_some_and(|state| state.0)
}

pub(crate) fn tooltip_panel() -> Div {
    let theme = Theme::current();
    div().max_w(px(360.)).px(SP_2_5).py(SP_1_5).rounded(R_SM).bg(rgb(theme.card))
        .border_1().border_color(rgb(theme.line_strong))
        .text_size(TEXT_XS).text_color(rgb(theme.fg[0]))
}

pub fn tooltip(text: impl Into<SharedString>) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let text = text.into();
    move |_, cx| cx.new(|_| Tooltip(text.clone(), None)).into()
}

/// ポップオーバーを開くボタンのツールチップ。`trigger` が開いている間は出さない。
pub fn trigger_tooltip(
    text: impl Into<SharedString>, trigger: &'static str, command: Option<&'static str>,
) -> impl Fn(&mut Window, &mut App) -> AnyView {
    let text: SharedString = text.into();
    move |_, cx| {
        let text = match command.and_then(crate::keys::command_shortcut) {
            Some(key) => SharedString::from(format!("{text} · {key}")),
            None => text.clone(),
        };
        cx.new(|_| Tooltip(text, Some(trigger))).into()
    }
}

/// 「名前 · キー」。キーは表示するときにコマンドの割当から引く。
pub fn command_tooltip(text: SharedString, command: &'static str) -> impl Fn(&mut Window, &mut App) -> AnyView {
    move |_, cx| {
        let text = match crate::keys::command_shortcut(command) {
            Some(key) => SharedString::from(format!("{text} · {key}")),
            None => text.clone(),
        };
        cx.new(|_| Tooltip(text, None)).into()
    }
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

/// 会話の本文とコードに選んだ書体。空は標準。
struct ConversationFonts {
    body: String,
    code: String,
}

impl Global for ConversationFonts {}

pub(crate) fn set_conversation_fonts(cx: &mut App, body: &str, code: &str) {
    if cx.try_global::<ConversationFonts>().is_none_or(|fonts| fonts.body != body || fonts.code != code) {
        cx.set_global(ConversationFonts { body: body.to_owned(), code: code.to_owned() });
    }
}

pub(crate) fn conversation_body_font(cx: &App) -> Option<SharedString> {
    cx.try_global::<ConversationFonts>().filter(|fonts| !fonts.body.is_empty())
        .map(|fonts| SharedString::from(fonts.body.clone()))
}

pub(crate) fn conversation_code_font(cx: &App) -> Option<SharedString> {
    cx.try_global::<ConversationFonts>().filter(|fonts| !fonts.code.is_empty())
        .map(|fonts| SharedString::from(fonts.code.clone()))
}

/// 設定で選べる書体。この PC に入っているものだけ。
pub(crate) fn font_choices(cx: &App, code: bool) -> &'static [String] {
    static BODY: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    static CODE: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    let (cell, candidates): (_, &[&str]) = match (code, cfg!(target_os = "windows"), cfg!(target_os = "macos")) {
        (false, true, _) => (&BODY, &["Yu Gothic UI", "Meiryo UI", "Yu Mincho", "Segoe UI"]),
        (false, _, true) => (&BODY, &["Hiragino Sans", "Hiragino Mincho ProN", "Helvetica Neue", "Avenir Next"]),
        (false, _, _) => (&BODY, &["Noto Sans CJK JP", "Noto Serif CJK JP", "DejaVu Sans", "Liberation Sans"]),
        (true, true, _) => (&CODE, &["Consolas", "Cascadia Mono", "Courier New", "MS Gothic"]),
        (true, _, true) => (&CODE, &["Menlo", "Monaco", "SF Mono", "Courier New"]),
        (true, _, _) => (&CODE, &["DejaVu Sans Mono", "Liberation Mono", "Noto Sans Mono", "Noto Sans Mono CJK JP"]),
    };
    cell.get_or_init(|| {
        let installed = cx.text_system().all_font_names();
        candidates.iter().filter(|family| installed.iter().any(|name| name == *family))
            .map(|family| (*family).to_owned()).collect()
    })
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

    #[gpui::test]
    fn single_line_ellipsis_matches_the_previous_cutoff(cx: &mut gpui::TestAppContext) {
        let cx = cx.add_empty_window();
        cx.update(|window, _| {
            let style = window.text_style();
            let font_size = px(14.);
            let shape = |text: SharedString| {
                let run = style.to_run(text.len());
                window.text_system().shape_line(text, font_size, &[run], None)
            };
            let suffix = shape("…".into());
            for text in [
                "A long  thread title with spaces",
                "差分のある長いファイル名.txt",
                "AV office affinity — combining e\u{301}",
                "hello 👩‍💻 あいうえお",
                "שלום world אבגדה",
                "محادثة طويلة with a mixed-direction title",
            ] {
                let full = shape(text.into());
                for width in (0..32).map(|i| full.width * (i as f32 / 32.)) {
                    let expected = if suffix.width > width {
                        None
                    } else {
                        let candidates: Vec<_> = text.char_indices()
                            .take_while(|&(end, _)| full.x_for_index(end) <= width - suffix.width)
                            .map(|(end, _)| text[..end].trim_end())
                            .collect();
                        candidates.into_iter().rev().find_map(|prefix| {
                            let candidate = shape(format!("{prefix}…").into());
                            (candidate.width <= width).then_some((candidate.text, prefix.len()))
                        }).or_else(|| Some((suffix.text.clone(), 0)))
                    };
                    let actual = truncate_line(&full, width, suffix.width, style.color, shape)
                        .map(|(line, _, len)| (line.text, len));
                    assert_eq!(actual, expected, "{text:?} at {width:?}");
                }
            }
        });
    }

    #[test]
    fn mix_blends_like_color_mix() {
        assert_eq!(mix_u32(0xFFFFFF, 0x000000, 50), 0x808080);
        assert_eq!(mix_u32(0x8EE0B8, 0x1C1E2A, 0), 0x1C1E2A);
        assert_eq!(mix_u32(0x8EE0B8, 0x1C1E2A, 100), 0x8EE0B8);
    }

    #[test]
    fn web_design_tokens_match_desktop() {
        let design: serde_json::Value =
            serde_json::from_str(include_str!("../../../design-system.config.json")).unwrap();
        let colors = &design["tokens"]["colors"];
        let tokens_of = |theme: Theme| [
            ("bg_rail", theme.bg[0]),
            ("bg_canvas", theme.bg[1]),
            ("bg_elevated", theme.bg[2]),
            ("fg_primary", theme.fg[0]),
            ("fg_secondary", theme.fg[1]),
            ("fg_muted", theme.fg[2]),
            ("card", theme.card),
            ("log", theme.log),
            ("line", theme.line),
            ("line_strong", theme.line_strong),
            ("ring", theme.ring),
            ("accent", theme.accent),
            ("on_accent", theme.on_accent),
            ("success", theme.success),
            ("warn", theme.warn),
            ("danger", theme.danger),
            ("info", theme.info),
            ("idle", theme.idle),
            ("done", theme.done),
        ];
        for (mode, light) in [("dark", false), ("light", true)] {
            for (name, color) in tokens_of(ThemePreset::Default.theme(light)) {
                assert_eq!(colors[mode][name], format!("#{color:06X}"), "{mode} {name}");
            }
        }
        let presets = colors["presets"].as_object().unwrap();
        assert_eq!(presets.len(), ThemePreset::ALL.len());
        for preset in ThemePreset::ALL {
            for (mode, light) in [("dark", false), ("light", true)] {
                let values = &presets[preset.id()][mode];
                let expected = tokens_of(preset.theme(light));
                assert_eq!(values.as_object().unwrap().len(), expected.len(), "{} {mode}", preset.id());
                for (name, color) in expected {
                    assert_eq!(values[name], format!("#{color:06X}"), "{} {mode} {name}", preset.id());
                }
            }
        }

        for (name, radius) in [
            ("R_XS", R_XS),
            ("R_SM", R_SM),
            ("R_MD", R_MD),
            ("R_LG", R_LG),
            ("R_XL", R_XL),
        ] {
            assert_eq!(design["tokens"]["radii"][name], format!("{radius}"));
        }
        let tokens = &design["tokens"];
        let spacing = [
            ("SP_HALF", SP_HALF),
            ("SP_1", SP_1),
            ("SP_1_5", SP_1_5),
            ("SP_2", SP_2),
            ("SP_2_5", SP_2_5),
            ("SP_3", SP_3),
            ("SP_4", SP_4),
            ("SP_5", SP_5),
            ("SP_6", SP_6),
            ("SP_8", SP_8),
            ("SP_12", SP_12),
        ];
        let layout = [
            ("CHAT_W", CHAT_W),
            ("WIDE_W", WIDE_W),
            ("NARROW_W", NARROW_W),
            ("SIDE_FLOW_MIN_W", SIDE_FLOW_MIN_W),
            ("SETTINGS_W", SETTINGS_W),
            ("PALETTE_W", PALETTE_W),
            ("PALETTE_TOP", PALETTE_TOP),
            ("SHEET_W", SHEET_W),
            ("DIALOG_W", DIALOG_W),
            ("RIGHT_PANEL_W_MIN", RIGHT_PANEL_W_MIN),
            ("SETTINGS_NAV_W", SETTINGS_NAV_W),
            ("MENU_W_MIN", MENU_W_MIN),
            ("MENU_W_MAX", MENU_W_MAX),
            ("TOUCH_TARGET", TOUCH_TARGET),
        ];
        let z = [
            ("Z_INLINE", Z_INLINE),
            ("Z_FLOAT", Z_FLOAT),
            ("Z_POPOVER", Z_POPOVER),
            ("Z_MENU", Z_MENU),
            ("Z_TOAST", Z_TOAST),
        ];
        for (group, values) in [("spacing", spacing.as_slice()), ("layout", layout.as_slice())] {
            assert_eq!(tokens[group].as_object().unwrap().len(), values.len());
            for (key, value) in values {
                assert_eq!(tokens[group][key], value.to_string(), "{key}");
            }
        }
        assert_eq!(tokens["z"].as_object().unwrap().len(), z.len());
        for (key, value) in z {
            assert_eq!(tokens["z"][key], value, "{key}");
        }
        let motion = &tokens["motion"];
        let durations = [
            ("motion-fast", MOTION_FAST),
            ("motion-pop", MOTION_POP),
            ("motion-base", MOTION_BASE),
            ("motion-deliberate", MOTION_DELIBERATE),
            ("motion-shimmer", MOTION_SHIMMER),
            ("motion-pulse", MOTION_PULSE),
            ("motion-delay-tooltip", MOTION_DELAY_TOOLTIP),
            ("motion-delay-skeleton", MOTION_DELAY_SKELETON),
        ];
        assert_eq!(motion.as_object().unwrap().len(), durations.len() + 3);
        for (key, duration) in durations {
            assert_eq!(motion[key], format!("{}ms", duration.as_millis()), "{key}");
        }
        assert_eq!(motion["motion-shift"], MOTION_SHIFT.to_string());
        for (key, [x1, y1, x2, y2]) in [("easing", EASING), ("easing-exit", EASING_EXIT)] {
            assert_eq!(motion[key], format!("cubic-bezier({x1}, {y1}, {x2}, {y2})"));
        }
        let floating = &tokens["shadow"]["floating"];
        assert_eq!(floating["color"], format!("#{FLOATING_SHADOW_RGBA:08X}"));
        assert_eq!(floating["offset_x"], FLOATING_SHADOW_OFFSET.x.to_string());
        assert_eq!(floating["offset_y"], FLOATING_SHADOW_OFFSET.y.to_string());
        assert_eq!(floating["blur"], FLOATING_SHADOW_BLUR.to_string());
        assert_eq!(floating["spread"], FLOATING_SHADOW_SPREAD.to_string());
        let system = &design["system"];
        let scale = &system["typography"]["scale"];
        let heights = &system["spacing_and_radii"]["control_heights"];
        for (tokens, name, size) in [
            (scale, "TEXT_MICRO", TEXT_MICRO),
            (scale, "TEXT_XS", TEXT_XS),
            (scale, "TEXT_SM", TEXT_SM),
            (scale, "TEXT_BASE", TEXT_BASE),
            (scale, "TEXT_LG", TEXT_LG),
            (scale, "TEXT_XL", TEXT_XL),
            (scale, "TEXT_TITLE", TEXT_TITLE),
            (heights, "CONTROL_SM_H", CONTROL_SM_H),
            (heights, "CONTROL_H", CONTROL_H),
            (heights, "TOPBAR_H", TOPBAR_H),
            (heights, "ROW_MIN_H", ROW_MIN_H),
        ] {
            let css = tokens[name].as_str().unwrap().split(" (").next().unwrap();
            assert_eq!(css, format!("{}", size.to_pixels(px(STANDARD_REM_PX))), "{name}");
        }
    }

    #[test]
    fn no_colored_side_bars_or_gradients_on_screens() {
        // 状態は小さな点か文字で示す。左端の色帯・グラデーションは使わない（利用者の指示）。
        for (name, src) in [
            ("root.rs", include_str!("root.rs")),
            ("session_list.rs", include_str!("session_list.rs")),
            ("palette.rs", include_str!("palette.rs")),
            ("projects.rs", include_str!("projects.rs")),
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
        assert_eq!(Theme::DARK.bg[1], 0x1B1C20);
        assert_eq!(Theme::DARK.card, 0x212328);
        assert_eq!(Theme::LIGHT.bg[1], 0xF9F9F7);
        assert_eq!(R_MD, px(8.));
        assert_eq!(TEXT_SM.to_pixels(text_rem_size(Default::default())), px(13.));
    }

    #[test]
    fn wcag_aa_contrast_holds_for_both_themes() {
        for preset in ThemePreset::ALL {
            for light in [false, true] {
                let issues = preset.theme(light).contrast_issues();
                assert!(issues.is_empty(), "{} light={light}: {issues:?}", preset.id());
            }
        }
    }

    #[test]
    fn theme_presets_round_trip_and_cycle() {
        assert_eq!(ThemePreset::from_id("agy"), ThemePreset::Antigravity);
        assert_eq!(ThemePreset::from_id("CLAUDE"), ThemePreset::Claude);
        assert_eq!(ThemePreset::from_id("unknown"), ThemePreset::Default);

        let mut cur = ThemePreset::Default;
        let mut visited = Vec::new();
        for _ in 0..ThemePreset::ALL.len() {
            assert_eq!(ThemePreset::from_id(cur.id()), cur);
            visited.push(cur);
            cur = cur.next();
        }
        assert_eq!(visited, ThemePreset::ALL);
        assert_eq!(cur, ThemePreset::Default);
    }
}
