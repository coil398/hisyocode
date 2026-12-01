//! 共通 UI プリミティブ。色・角丸・文字サイズは `theme` に準拠する。

use std::borrow::Cow;

use gpui::{
    div, img, prelude::*, px, rgb, svg, AssetSource, Div, ElementId, FontWeight, Pixels, SharedString,
    Stateful, Svg,
};

use crate::theme::{
    self, CONTROL_H, CONTROL_SM_H, R_LG, R_MD, R_SM, R_XS, TEXT_MICRO, TEXT_SM, TEXT_XS, Theme,
};

/// Keep decoded file images for the lifetime of their element and file path.
pub(crate) fn file_image_cache(path: &std::path::Path) -> gpui::RetainAllImageCacheProvider {
    gpui::retain_all(std::sync::Arc::<std::path::Path>::from(path))
}

/// ボタンの役割。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonVariant {
    Primary,
    Secondary,
    Ghost,
    Danger,
}

macro_rules! lucide_icons {
    ($($icon:ident => $name:literal),+ $(,)?) => {
        #[derive(Clone, Copy)]
        pub enum Icon {
            $($icon),+
        }

        impl Icon {
            fn path(self) -> &'static str {
                match self {
                    $(Self::$icon => concat!("icons/", $name, ".svg")),+
                }
            }
        }

        const ICON_ASSETS: &[(Icon, &[u8])] = &[
            $((Icon::$icon, include_bytes!(concat!("../assets/icons/", $name, ".svg")))),+
        ];
    };
}

lucide_icons! {
    Activity => "activity",
    ArrowDown => "arrow-down",
    ArrowLeft => "arrow-left",
    ArrowRight => "arrow-right",
    ArrowUp => "arrow-up",
    Bookmark => "bookmark",
    ChevronDown => "chevron-down",
    ChevronRight => "chevron-right",
    CircleStop => "circle-stop",
    Copy => "copy",
    Ellipsis => "ellipsis",
    ExternalLink => "external-link",
    Eye => "eye",
    EyeOff => "eye-off",
    File => "file",
    FileDiff => "file-diff",
    Folder => "folder",
    GitBranch => "git-branch",
    Globe => "globe",
    Info => "info",
    ListOrdered => "list-ordered",
    LoaderCircle => "loader-circle",
    MessageSquare => "message-square",
    Maximize2 => "maximize-2",
    Minimize2 => "minimize-2",
    PanelRight => "panel-right",
    Plus => "plus",
    RefreshCw => "refresh-cw",
    Search => "search",
    Send => "send",
    Settings => "settings",
    Shield => "shield",
    ShieldAlert => "shield-alert",
    ShieldCheck => "shield-check",
    Square => "square",
    Terminal => "terminal",
}

pub struct IconAssets;

pub(crate) struct ProviderAsset {
    pub(crate) id: &'static str,
    pub(crate) path: &'static str,
    pub(crate) bytes: &'static [u8],
    pub(crate) color: bool,
}

macro_rules! provider_assets {
    ($($id:literal => $name:literal, $color:literal);+ $(;)?) => {
        const PROVIDER_ASSETS: &[ProviderAsset] = &[
            $(ProviderAsset {
                id: $id,
                path: concat!("providers/", $name, ".svg"),
                bytes: include_bytes!(concat!("../assets/providers/", $name, ".svg")),
                color: $color,
            }),+
        ];
    };
}

provider_assets! {
    "claude" => "claude-color", true;
    "codex" => "codex-color", true;
    "cursor" => "cursor", false;
    "grok" => "grok", false;
    "agy" => "antigravity-color", true;
    "devin" => "devin", false;
    "opencode" => "opencode", false;
    "muse" => "muse", false;
    "openai" => "openai", false;
    "gemini" => "gemini-color", true;
}

fn provider_assets() -> impl Iterator<Item = &'static ProviderAsset> {
    PROVIDER_ASSETS.iter().chain(
        crate::root::plugin_host::NATIVE_PLUGINS.iter().filter_map(|plugin| plugin.logo()),
    )
}

impl IconAssets {
    fn entries() -> impl Iterator<Item = (&'static str, &'static [u8])> {
        ICON_ASSETS.iter().map(|(icon, bytes)| (icon.path(), *bytes))
            .chain(provider_assets().map(|asset| (asset.path, asset.bytes)))
    }
}

impl AssetSource for IconAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        Ok(Self::entries()
            .find(|(asset, _)| *asset == path)
            .map(|(_, bytes)| Cow::Borrowed(bytes)))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        Ok(Self::entries()
            .map(|(path, _)| path)
            .filter(|asset| asset.starts_with(path))
            .map(SharedString::from)
            .collect())
    }
}

pub fn icon(icon: Icon, size: Pixels, color: u32) -> Svg {
    svg().path(icon.path()).size(size).flex_shrink_0().text_color(rgb(color))
}

fn provider_asset(provider_id: &str) -> Option<&'static ProviderAsset> {
    let id = match provider_id {
        "antigravity" => "agy",
        id => id,
    };
    provider_assets().find(|asset| asset.id == id)
}

pub fn provider_logo(provider_id: &str, size: Pixels) -> Option<Div> {
    let asset = provider_asset(provider_id)?;
    let logo = div().size(size).flex_shrink_0();
    Some(if asset.color {
        logo.child(img(asset.path).size_full())
    } else {
        logo.child(svg().path(asset.path).size_full().text_color(rgb(Theme::current().fg[0])))
    })
}

#[cfg(test)]
#[test]
fn provider_logos_resolve_to_embedded_assets() {
    let assets = IconAssets;
    for (id, name) in [
        ("claude", "claude-color"),
        ("codex", "codex-color"),
        ("cursor", "cursor"),
        ("grok", "grok"),
        ("agy", "antigravity-color"),
        ("antigravity", "antigravity-color"),
        ("devin", "devin"),
        ("opencode", "opencode"),
        ("hermes", "nousresearch"),
        ("muse", "muse"),
        ("openai", "openai"),
        ("gemini", "gemini-color"),
    ] {
        let path = provider_asset(id).expect(id).path;
        assert_eq!(path, format!("providers/{name}.svg"));
        let bytes = assets.load(path).unwrap().expect(path);
        assert!(bytes.starts_with(b"<svg"), "{path}");
    }
    assert!(provider_logo("unknown", px(14.)).is_none());
}

pub fn icon_button(
    id: impl Into<ElementId>,
    glyph: Icon,
    tooltip: impl Into<SharedString>,
    variant: ButtonVariant,
    selected: bool,
    enabled: bool,
    theme: Theme,
) -> Stateful<Div> {
    let color = match variant {
        _ if !enabled => theme.fg[2],
        ButtonVariant::Primary => theme.on_accent,
        ButtonVariant::Danger => theme.danger,
        _ if selected => theme.fg[0],
        _ => theme.fg[1],
    };
    let pressed_base = if variant == ButtonVariant::Primary { theme.accent } else { theme.bg[2] };
    button_shell(id, variant, selected, enabled, theme)
        .size(CONTROL_SM_H)
        .px_0()
        .flex_shrink_0()
        .gap_1()
        .text_size(TEXT_XS)
        .text_color(rgb(color))
        .when(variant == ButtonVariant::Primary, |button| button.rounded_full())
        .tooltip(theme::tooltip(tooltip.into()))
        .child(icon(glyph, px(16.), color))
        .when(enabled, |button| {
            button.focusable()
                .focus(move |style| style.border_color(rgb(theme.ring)))
                .active(move |style| style.bg(Theme::mix(color, pressed_base, 20)))
        })
}

fn mix_u32(fg: u32, bg: u32, pct: u32) -> u32 {
    let blend = |shift: u32| -> u32 {
        let a = (fg >> shift) & 0xFF;
        let b = (bg >> shift) & 0xFF;
        (a * pct + b * (100 - pct) + 50) / 100
    };
    (blend(16) << 16) | (blend(8) << 8) | blend(0)
}

fn danger_button_backgrounds(theme: Theme) -> (u32, u32) {
    (mix_u32(theme.danger, theme.card, 18), mix_u32(theme.danger, theme.card, 10))
}

#[cfg(test)]
#[test]
fn danger_button_text_meets_aa_in_normal_and_hover_states() {
    fn luminance(color: u32) -> f64 {
        let channel = |shift: u32| {
            let srgb = f64::from((color >> shift) & 0xff) / 255.0;
            if srgb <= 0.04045 { srgb / 12.92 } else { ((srgb + 0.055) / 1.055).powf(2.4) }
        };
        0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
    }

    for preset in theme::ThemePreset::ALL {
        for light in [false, true] {
            let theme = preset.theme(light);
            let text = luminance(theme.danger);
            let (normal, hover) = danger_button_backgrounds(theme);
            for background in [normal, hover] {
                let bg = luminance(background);
                let ratio = (text.max(bg) + 0.05) / (text.min(bg) + 0.05);
                assert!(ratio >= 4.5, "{preset:?} light={light} bg={background:06x} ratio={ratio:.2}");
            }
        }
    }
}

/// 共通ボタン枠を返す。ホバーと無効状態を含めて一貫させる。
pub fn button_shell(
    id: impl Into<ElementId>,
    variant: ButtonVariant,
    active: bool,
    enabled: bool,
    theme: Theme,
) -> Stateful<Div> {
    let transparent = gpui::rgba(0x0000_0000);
    let (bg, border, text_color, hover_bg, hover_border) = match variant {
        ButtonVariant::Primary => {
            if !enabled {
                (rgb(theme.bg[2]), rgb(theme.line), theme.fg[2], rgb(theme.bg[2]), rgb(theme.line))
            } else {
                let hover = mix_u32(theme.on_accent, theme.accent, 14);
                (rgb(theme.accent), rgb(theme.accent), theme.on_accent, rgb(hover), rgb(hover))
            }
        }
        ButtonVariant::Secondary => {
            if !enabled {
                (rgb(theme.bg[0]), rgb(theme.line), theme.fg[2], rgb(theme.bg[0]), rgb(theme.line))
            } else if active {
                (rgb(theme.bg[2]), rgb(theme.line_strong), theme.fg[0], rgb(theme.bg[2]), rgb(theme.line_strong))
            } else {
                (rgb(theme.card), rgb(theme.line), theme.fg[0], rgb(theme.bg[2]), rgb(theme.line_strong))
            }
        }
        ButtonVariant::Ghost => {
            if !enabled {
                (transparent, transparent, theme.fg[2], transparent, transparent)
            } else if active {
                (rgb(theme.bg[2]), rgb(theme.line), theme.fg[0], rgb(theme.bg[2]), rgb(theme.line_strong))
            } else {
                (transparent, transparent, theme.fg[1], rgb(theme.bg[2]), transparent)
            }
        }
        ButtonVariant::Danger => {
            if !enabled {
                (rgb(theme.bg[0]), rgb(theme.line), theme.fg[2], rgb(theme.bg[0]), rgb(theme.line))
            } else {
                let (tint, hover) = danger_button_backgrounds(theme);
                (rgb(tint), rgb(theme.danger), theme.danger, rgb(hover), rgb(theme.danger))
            }
        }
    };

    let base = div()
        .id(id)
        .h(CONTROL_H)
        .px_3()
        .rounded(R_SM)
        .border_1()
        .border_color(border)
        .bg(bg)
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
            .hover(move |style| style.bg(hover_bg).border_color(hover_border))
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

pub(crate) const PAIRING_QR_SIDE: f32 = 205.;

pub(crate) fn pairing_qr(qr: &crate::qr::Qr) -> impl IntoElement {
    let size = qr.size;
    let cell = (PAIRING_QR_SIDE / (size + 8) as f32).floor();
    let quiet = ((PAIRING_QR_SIDE - cell * size as f32) / 2.).floor();
    div().id("pairing-qr").debug_selector(|| "pairing-qr".into())
        .size(px(PAIRING_QR_SIDE)).flex().flex_col().p(px(quiet)).bg(rgb(theme::QR_LIGHT))
        .children((0..size).map(move |row| {
            div().flex().children((0..size).map(move |col| {
                let color = if qr.module(row, col) { theme::QR_DARK } else { theme::QR_LIGHT };
                div().size(px(cell)).bg(rgb(color))
            }))
        }))
}

pub(crate) fn toggle_switch(
    id: impl Into<SharedString>,
    label: &str,
    on: bool,
    theme: Theme,
) -> gpui::Stateful<gpui::Div> {
    let id = id.into();
    let knob = format!("{id}-knob");
    let state = if on { "オン" } else { "オフ" };
    div().id(id.clone()).debug_selector(move || id.to_string())
        .w(px(36.)).h(px(20.)).px(px(3.))
        .flex().items_center().flex_shrink_0()
        .when(on, |track| track.justify_end())
        .tab_index(1).cursor_pointer()
        .rounded(px(10.)).border_1().border_color(rgb(if on { theme.accent } else { theme.line_strong }))
        .focus(move |style| style.border_color(rgb(theme.ring)))
        .bg(rgb(if on { theme.accent } else { theme.bg[2] }))
        .tooltip(theme::tooltip(format!("{label} · {state}")))
        .child(div().id(SharedString::from(knob.clone())).debug_selector(move || knob.clone())
            .size(px(12.)).rounded(px(6.)).bg(rgb(if on { theme.on_accent } else { theme.fg[1] })))
}

/// 検索欄・バナー・パネル用の統一閉じるボタン（×）。
pub fn icon_close_button(id: impl Into<ElementId>, theme: Theme) -> Stateful<Div> {
    div()
        .id(id)
        .w(CONTROL_SM_H)
        .h(CONTROL_SM_H)
        .flex_shrink_0()
        .rounded(R_SM)
        .border_1()
        .border_color(gpui::rgba(0x0000_0000))
        .bg(gpui::rgba(0x0000_0000))
        .hover(|style| {
            style
                .bg(rgb(theme.bg[2]))
                .border_color(rgb(theme.line))
                .text_color(rgb(theme.fg[0]))
        })
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .text_color(rgb(theme.fg[1]))
        .child(div().text_size(TEXT_SM).font_weight(FontWeight::MEDIUM).child("×"))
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
    let radius = if compact { R_SM } else { R_MD };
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
        .rounded(R_LG)
        .border_1()
        .border_color(rgb(theme.line_strong))
        .bg(rgb(theme.card))
        .text_color(rgb(theme.fg[0]))
        .occlude()
}

/// 会話上のフロートに使う半透明の面。
pub fn thread_info_float_surface(theme: Theme) -> Div {
    div()
        .rounded(R_LG)
        .border_1()
        .border_color(rgb(theme.line_strong))
        .bg(gpui::rgba((theme.card << 8) | 0xD9))
        .text_color(rgb(theme.fg[0]))
        .shadow_sm()
}

/// ボタンと同じ大きさのアンカーに、メニューを独立してレイアウトする。
pub fn trigger_popover(
    corner: gpui::Corner,
    surface: Stateful<Div>,
    max_height: Option<Pixels>,
) -> impl IntoElement {
    use gpui::{point, size, AvailableSpace, Corner};

    gpui::canvas(move |anchor, window, cx| {
        let viewport = window.viewport_size();
        let margin = theme::SP_2 + window.client_inset().unwrap_or_default();
        let gap = px(6.);
        let width = (viewport.width - margin * 2.).max(px(0.));
        let above = (anchor.top() - gap - margin).max(px(0.));
        let below = (viewport.height - anchor.bottom() - gap - margin).max(px(0.));
        let available = above.max(below);
        let height = max_height.map_or(available, |limit| limit.min(available));
        let mut panel = surface.max_w(width).max_h(height).into_any_element();
        let measured = panel.layout_as_root(
            size(AvailableSpace::Definite(width), AvailableSpace::MaxContent), window, cx,
        );

        let prefer_above = matches!(corner, Corner::BottomLeft | Corner::BottomRight);
        let (preferred, opposite) = if prefer_above { (above, below) } else { (below, above) };
        let use_preferred = measured.height <= preferred || preferred >= opposite;
        let y = if prefer_above == use_preferred {
            anchor.top() - gap - measured.height
        } else {
            anchor.bottom() + gap
        };
        let x = match corner {
            Corner::BottomRight | Corner::TopRight => anchor.right() - measured.width,
            Corner::BottomLeft | Corner::TopLeft => anchor.left(),
        };
        let x = x.min(viewport.width - margin - measured.width).max(margin);
        window.defer_draw(panel, point(x, y), 2);
    }, |_, (), _, _| {}).absolute().inset_0()
}

#[gpui::test]
fn trigger_popover_opens_below_and_scrolls_only_when_needed(cx: &mut gpui::TestAppContext) {
    use gpui::{px, size, Context, Corner, Render, Window};

    struct Menu {
        rows: usize,
    }

    impl Render for Menu {
        fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
            div().size_full().child(
                div().absolute().top(px(24.)).left(px(50.)).w(px(100.)).h(px(28.))
                    .debug_selector(|| "trigger".into())
                    .child(trigger_popover(
                        Corner::BottomLeft,
                        popover_surface(Theme::current()).id("menu")
                            .debug_selector(|| "menu".into())
                            .w(px(240.)).flex().flex_col().overflow_y_scroll()
                            .children((0..self.rows).map(|index| {
                                div().debug_selector(move || format!("row-{index}"))
                                    .h(px(40.)).flex_shrink_0()
                            })),
                        None,
                    )),
            )
        }
    }

    let (view, cx) = cx.add_window_view(|_, _| Menu { rows: 4 });
    cx.simulate_resize(size(px(400.), px(320.)));
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let trigger = cx.debug_bounds("trigger").unwrap();
    let menu = cx.debug_bounds("menu").unwrap();
    assert_eq!(menu.top(), trigger.bottom() + px(6.));
    assert_eq!(menu.size.height, px(162.));

    view.update(cx, |menu, cx| {
        menu.rows = 10;
        cx.notify();
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    let clipped = cx.debug_bounds("menu").unwrap();
    assert_eq!(clipped.top(), menu.top());
    assert_eq!(clipped.bottom(), px(320.) - theme::SP_2);
    assert!(!clipped.contains(&cx.debug_bounds("row-9").unwrap().center()));
    cx.simulate_event(gpui::ScrollWheelEvent {
        position: clipped.center(),
        delta: gpui::ScrollDelta::Pixels(gpui::point(px(0.), px(-240.))),
        modifiers: gpui::Modifiers::default(),
        touch_phase: gpui::TouchPhase::Moved,
    });
    cx.update(crate::ui_diagnostics::draw_for_bounds);
    assert!(clipped.contains(&cx.debug_bounds("row-9").unwrap().center()));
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
        .rounded(R_XS)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.log))
        .font_family(theme::font_mono())
        .text_size(TEXT_MICRO)
        .text_color(rgb(theme.fg[1]))
        .whitespace_nowrap()
        .child(key.into())
}

pub(crate) fn unread_badge(count: u64, theme: Theme) -> Option<Div> {
    (count > 0).then(|| div()
        .flex_shrink_0()
        .px_1p5()
        .rounded(theme::R_FULL)
        .bg(Theme::tint(theme.accent))
        .font_family(theme::font_mono())
        .text_size(TEXT_MICRO)
        .text_color(rgb(theme.accent))
        .whitespace_nowrap()
        .child(count.to_string())
        .debug_selector(move || format!("unread-count-{count}")))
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
