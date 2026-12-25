//! 共通 UI プリミティブ。色・角丸・文字サイズは `theme` に準拠する。

use std::{borrow::Cow, cell::Cell, rc::Rc, time::{Duration, Instant}};

use gpui::{
    canvas, div, img, point, prelude::*, px, rgb, size, svg, AnyElement, App, AssetSource, AvailableSpace,
    Bounds, Canvas, DispatchPhase, Div, Element, ElementId, FontWeight, GlobalElementId, Hitbox,
    HitboxBehavior, InspectorElementId, LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent,
    MouseUpEvent, Pixels, ScrollHandle, ScrollWheelEvent, SharedString, Stateful, Svg, Window,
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
    ArrowUpDown => "arrow-up-down",
    ArrowLeft => "arrow-left",
    ArrowRight => "arrow-right",
    ArrowUp => "arrow-up",
    Bookmark => "bookmark",
    Check => "check",
    ChevronDown => "chevron-down",
    ChevronRight => "chevron-right",
    CircleAlert => "circle-alert",
    CircleStop => "circle-stop",
    Columns2 => "columns-2",
    Copy => "copy",
    Download => "download",
    Ellipsis => "ellipsis",
    ExternalLink => "external-link",
    Eye => "eye",
    EyeOff => "eye-off",
    File => "file",
    FileDiff => "file-diff",
    Folder => "folder",
    GitBranch => "git-branch",
    GitMerge => "git-merge",
    Globe => "globe",
    GripVertical => "grip-vertical",
    Image => "image",
    Info => "info",
    ListFilter => "list-filter",
    ListOrdered => "list-ordered",
    LoaderCircle => "loader-circle",
    MessageCircle => "message-circle",
    MessageSquare => "message-square",
    Maximize2 => "maximize-2",
    Minimize2 => "minimize-2",
    Minus => "minus",
    Pencil => "pencil",
    PanelRight => "panel-right",
    Plus => "plus",
    Quote => "quote",
    RefreshCw => "refresh-cw",
    Reply => "reply",
    Search => "search",
    Send => "send",
    Settings => "settings",
    Shield => "shield",
    ShieldAlert => "shield-alert",
    ShieldCheck => "shield-check",
    SmilePlus => "smile-plus",
    Square => "square",
    Star => "star",
    StarFilled => "star-filled",
    Terminal => "terminal",
    Video => "video",
    X => "x",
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
    "deepseek" => "deepseek", false;
    "sakana" => "sakana-color", true;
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
            .chain(std::iter::once(("licenses/lucide", include_bytes!("../assets/icons/LICENSE-lucide").as_slice())))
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
        ("deepseek", "deepseek"),
        ("sakana", "sakana-color"),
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
    icon_button_with(id, glyph, theme::tooltip(tooltip.into()), variant, selected, enabled, theme)
}

/// ツールチップに、コマンドに割り当てたキーを「名前 · キー」で添えるアイコンボタン。
pub fn command_icon_button(
    id: impl Into<ElementId>,
    glyph: Icon,
    name: impl Into<SharedString>,
    command: &'static str,
    variant: ButtonVariant,
    selected: bool,
    enabled: bool,
    theme: Theme,
) -> Stateful<Div> {
    icon_button_with(id, glyph, theme::command_tooltip(name.into(), command), variant, selected, enabled, theme)
}

/// ポップオーバーを開くアイコンボタン。開いている間はツールチップを出さない。
pub fn trigger_icon_button(
    id: &'static str,
    glyph: Icon,
    tooltip: impl Into<SharedString>,
    open: bool,
    theme: Theme,
) -> Stateful<Div> {
    icon_button_with(id, glyph, theme::trigger_tooltip(tooltip.into(), id, None), ButtonVariant::Ghost, open, true, theme)
}

fn icon_button_with(
    id: impl Into<ElementId>,
    glyph: Icon,
    tooltip: impl Fn(&mut gpui::Window, &mut gpui::App) -> gpui::AnyView + 'static,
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
    button_shell(id, variant, selected, enabled, theme)
        .size(CONTROL_SM_H)
        .px_0()
        .flex_shrink_0()
        .gap_1()
        .text_size(TEXT_XS)
        .text_color(rgb(color))
        .when(variant == ButtonVariant::Primary, |button| button.rounded_full())
        .tooltip(tooltip)
        .child(icon(glyph, px(16.), color))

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
        let pressed = gpui::Hsla::from(hover_bg).blend(gpui::Hsla { a: 0.10, ..rgb(text_color).into() });
        let hover_text = if variant == ButtonVariant::Ghost { theme.fg[0] } else { text_color };
        transition_colors(
            base.cursor_pointer()
                .tab_index(0)
                .focus_visible(move |style| style.border_color(rgb(theme.ring)))
                .hover(move |style| style.bg(hover_bg).border_color(hover_border).text_color(rgb(hover_text)))
                .active(move |style| style.bg(pressed)),
        )
    } else {
        base.opacity(0.65)
    }
}

/// ホバーかキーボードフォーカスのときだけ現れる操作。隠れている間も Tab で届く。
pub fn reveal_on_hover(button: Stateful<Div>, group: impl Into<SharedString>, theme: Theme) -> Stateful<Div> {
    button.opacity(0.)
        .group_hover(group, |style| style.opacity(1.))
        .focus_visible(move |style| style.border_color(rgb(theme.ring)).opacity(1.))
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
        .child(theme::single_line(label).text_size(TEXT_XS))
}

pub(crate) fn preview_chart_bar(fraction: f32, theme: Theme) -> Div {
    div().w_full().h(theme::SP_2).rounded(R_SM).bg(theme.chip_bg(false))
        .child(div().w(gpui::relative(fraction)).h_full().rounded(R_SM).bg(rgb(theme.accent)))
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
    transition_colors(div().id(id.clone()).debug_selector(move || id.to_string())
        .w(px(36.)).h(px(20.)).px(px(3.))
        .flex().items_center().flex_shrink_0()
        .when(on, |track| track.justify_end())
        .tab_index(1).cursor_pointer()
        .rounded(px(10.)).border_1().border_color(rgb(if on { theme.accent } else { theme.line_strong }))
        .focus_visible(move |style| style.border_color(rgb(theme.ring)))
        .bg(rgb(if on { theme.accent } else { theme.bg[2] }))
        .tooltip(theme::tooltip(format!("{label} · {state}")))
        .child(MoveControl {
            id: "switch-motion".into(),
            value: if on { 1. } else { 0. },
            motion: ControlMotion::Translate {
                child: div().id(SharedString::from(knob.clone())).debug_selector(move || knob.clone())
                    .size(px(12.)).rounded_full().bg(rgb(if on { theme.on_accent } else { theme.fg[1] })).into_any_element(),
                distance: px(16.),
            },
        }))
}

/// 検索欄・バナー・パネル用の閉じるボタン。
pub fn icon_close_button(id: impl Into<ElementId>, tooltip: impl Into<SharedString>, theme: Theme) -> Stateful<Div> {
    icon_button(id, Icon::X, tooltip, ButtonVariant::Ghost, false, true, theme)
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

pub(crate) fn floating_surface(element: Div) -> Div {
    element.shadow(vec![gpui::BoxShadow {
        color: gpui::rgba(theme::FLOATING_SHADOW_RGBA).into(),
        offset: theme::FLOATING_SHADOW_OFFSET,
        blur_radius: theme::FLOATING_SHADOW_BLUR,
        spread_radius: theme::FLOATING_SHADOW_SPREAD,
    }])
}

/// ポップオーバー・ドロップダウン面。
pub fn popover_surface(theme: Theme) -> Div {
    floating_surface(div()
        .rounded(R_LG)
        .border_1()
        .border_color(rgb(theme.line_strong))
        .bg(rgb(theme.card))
        .text_color(rgb(theme.fg[0]))
        .occlude())
}

pub(crate) fn preview_card_surface(theme: Theme) -> Div {
    div()
        .rounded(R_LG)
        .border_1()
        .border_color(rgb(theme.line))
        .bg(rgb(theme.card))
        .text_color(rgb(theme.fg[0]))
}

/// 会話上のフロートに使う半透明の面。
pub fn thread_info_float_surface(theme: Theme) -> Div {
    floating_surface(div()
        .rounded(R_LG)
        .border_1()
        .border_color(rgb(theme.line_strong))
        .bg(gpui::rgba((theme.card << 8) | 0xD9))
        .text_color(rgb(theme.fg[0]))
        .occlude()
    )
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
        let gap = theme::SP_1_5;
        let width = (viewport.width - margin * 2.).max(px(0.));
        let above = (anchor.top() - gap - margin).max(px(0.));
        let below = (viewport.height - anchor.bottom() - gap - margin).max(px(0.));
        let available = above.max(below);
        let height = max_height.map_or(available, |limit| limit.min(available));
        let shift = Rc::new(Cell::new(point(px(0.), theme::MOTION_SHIFT)));
        let mut panel = SurfaceMotion {
            id: Some("trigger-surface".into()),
            child: surface.max_w(width).max_h(height).into_any_element(),
            duration: theme::MOTION_POP,
            shift: shift.clone(),
            started: None,
        }.into_any_element();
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
        shift.set(point(px(0.), if prefer_above == use_preferred { theme::MOTION_SHIFT } else { -theme::MOTION_SHIFT }));
        window.defer_draw(panel, point(x, y), theme::Z_POPOVER);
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
    let tint = mix_u32(theme.danger, theme.card, 8);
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
        .gap_2()
        .text_size(TEXT_SM)
        .text_color(rgb(theme.fg[0]))
        .child(div().flex_shrink_0().child(icon(Icon::CircleAlert, px(16.), theme.danger)))
}

pub fn error_banner_details(detail: String, theme: Theme) -> Stateful<Div> {
    div().id("error-details").flex().flex_col().items_end().gap(theme::SP_1).p(theme::SP_2)
        .bg(rgb(theme.log)).rounded(R_MD)
        .child(div().w_full().max_h(px(148.)).id("error-detail-text").overflow_y_scroll()
            .font_family(theme::font_mono()).text_size(TEXT_XS).text_color(rgb(theme.fg[0]))
            .whitespace_normal().child(detail.clone()))
        .child(compact_button("copy-error-detail", "コピー", ButtonVariant::Secondary, false, true, theme)
            .on_click(move |_, _, cx| cx.write_to_clipboard(gpui::ClipboardItem::new_string(detail.clone()))))
}

pub(crate) fn scrim(id: &'static str, theme: Theme) -> Div {
    div().child(surface_motion(id, div().absolute().inset_0().bg(theme.scrim()),
        theme::MOTION_BASE, px(0.)))
}

/// セクション見出し。
pub fn section_heading(title: impl Into<SharedString>, theme: Theme) -> Div {
    div()
        .text_size(TEXT_XS)
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(theme.fg[1]))
        .child(title.into())
}

/// 一覧内に置く一行。文言がない場合は高さを取らない。
pub fn empty_message(message: Option<SharedString>, theme: Theme) -> Div {
    match message {
        Some(message) => div().px(theme::SP_3).pt(theme::SP_4)
            .text_size(TEXT_SM).text_color(rgb(theme.fg[2])).child(message),
        None => div().hidden(),
    }
}

/// ページ全体が空のときの案内。
pub fn empty_page(glyph: Icon, title: impl Into<SharedString>, theme: Theme) -> Div {
    div().flex_1().w_full().flex().flex_col().items_center().justify_center()
        .gap(theme::SP_3).text_size(theme::TEXT_BASE).text_color(rgb(theme.fg[0]))
        .child(icon(glyph, px(20.), theme.fg[1])).child(title.into())
}

/// ステータスを短く知らせる面。操作を含む場合は child で追加する。
pub fn toast(id: impl Into<ElementId>, theme: Theme) -> Stateful<Div> {
    floating_surface(div().rounded(theme::R_FULL).border_1().border_color(rgb(theme.line_strong))
        .bg(rgb(theme.card)).text_color(rgb(theme.fg[0])).text_size(TEXT_SM).occlude())
        .id(id).min_h(CONTROL_H).px(theme::SP_3).flex().items_center().gap(theme::SP_2)
}

pub fn menu_row(
    id: impl Into<ElementId>, glyph: Option<Icon>, label: impl Into<SharedString>,
    selected: bool, enabled: bool, theme: Theme,
) -> Stateful<Div> {
    let color = if enabled { theme.fg[0] } else { theme.fg[2] };
    menu_row_shell(id, enabled, theme)
        .children(glyph.map(|glyph| icon(glyph, px(16.), theme.fg[1])))
        .child(theme::single_line(label).flex_1().min_w_0().text_color(rgb(color)))
        .children(selected.then(|| icon(Icon::Check, px(16.), color)))
}

/// 説明付きのメニューの行。質問の選択肢に使う。説明は折り返す。
pub fn choice_row(
    id: impl Into<ElementId>, label: impl Into<SharedString>, description: impl Into<SharedString>,
    selected: bool, theme: Theme,
) -> Stateful<Div> {
    let description = description.into();
    menu_row_shell(id, true, theme)
        .h_auto().min_h(CONTROL_H).py(theme::SP_1)
        .child(div().flex().flex_col().flex_1().min_w_0()
            .child(theme::single_line(label).min_w_0().text_color(rgb(theme.fg[0])))
            .when(!description.is_empty(), |text| text.child(
                div().min_w_0().whitespace_normal().text_size(TEXT_XS).font_weight(FontWeight::NORMAL)
                    .text_color(rgb(theme.fg[1])).child(description))))
        .children(selected.then(|| icon(Icon::Check, px(16.), theme.fg[0])))
}

pub(crate) fn menu_row_shell(
    id: impl Into<ElementId>, enabled: bool, theme: Theme,
) -> Stateful<Div> {
    button_shell(id, ButtonVariant::Ghost, false, enabled, theme)
        .w_full().flex_shrink_0().px(theme::SP_2).justify_start().gap(theme::SP_2)
}

pub fn favorite_icon(selected: bool, size: Pixels, color: u32) -> Svg {
    icon(if selected { Icon::StarFilled } else { Icon::Star }, size, color)
}

pub fn animated_disclosure_icon(open: bool, size: Pixels, color: u32) -> impl IntoElement {
    let glyph = MoveControl {
        id: "disclosure-glyph".into(),
        value: if open { 1. } else { 0. },
        motion: ControlMotion::Rotate { size, color },
    };
    div().size(size).flex_shrink_0().child(glyph)
}

enum ControlMotion {
    Rotate { size: Pixels, color: u32 },
    Translate { child: AnyElement, distance: Pixels },
}

struct MoveControl {
    id: ElementId,
    value: f32,
    motion: ControlMotion,
}

impl IntoElement for MoveControl {
    type Element = Self;

    fn into_element(self) -> Self { self }
}

impl Element for MoveControl {
    type RequestLayoutState = ();
    type PrepaintState = (Option<AnyElement>, Option<(gpui::PaintTiming, gpui::PaintTransition)>);

    fn id(&self) -> Option<ElementId> { Some(self.id.clone()) }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> { None }

    fn request_layout(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        window: &mut Window, cx: &mut App,
    ) -> (LayoutId, ()) {
        let layout = match &mut self.motion {
            ControlMotion::Translate { child, .. } => child.request_layout(window, cx),
            ControlMotion::Rotate { .. } => window.request_layout(gpui::Style::default(), None, cx),
        };
        (layout, ())
    }

    fn prepaint(
        &mut self, id: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App,
    ) -> Self::PrepaintState {
        let now = cx.background_executor().now();
        let target = self.value;
        let animate = can_animate(bounds, window, cx);
        let motion = window.with_element_state(id.unwrap(), |state: Option<Tween<f32>>, _| {
            let mut tween = state.unwrap_or(Tween { from: target, to: target, start: now });
            let moving = tween.retarget(target, now, theme::MOTION_FAST, theme::ease_out, animate,
                |a, b, t| a + (b - a) * t).1;
            (moving.then_some((tween.start, tween.from - target)), tween)
        });
        let (glyph, transition) = match &mut self.motion {
            ControlMotion::Rotate { size, color } => {
                let mut glyph = icon(Icon::ChevronRight, *size, *color)
                    .with_transformation(gpui::Transformation::rotate(gpui::percentage(target * 0.25)))
                    .into_any_element();
                glyph.prepaint_as_root(bounds.origin, gpui::size(*size, *size).into(), window, cx);
                (Some(glyph), motion.map(|(_, d)| gpui::PaintTransition::SvgRotation {
                    turns: d * 0.25, center: bounds.center(),
                }))
            }
            ControlMotion::Translate { child, distance } => {
                child.prepaint(window, cx);
                (None, motion.map(|(_, d)| gpui::PaintTransition::Offset(gpui::point(*distance * d, px(0.)))))
            }
        };
        (glyph, motion.zip(transition).map(|((started, _), effect)| (
            gpui::PaintTiming { started, duration: theme::MOTION_FAST, easing: theme::ease_out }, effect,
        )))
    }

    fn paint(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        _: Bounds<Pixels>, _: &mut (), (glyph, motion): &mut Self::PrepaintState, window: &mut Window, cx: &mut App,
    ) {
        let mut paint = |window: &mut Window| match &mut self.motion {
            ControlMotion::Rotate { .. } => glyph.as_mut().unwrap().paint(window, cx),
            ControlMotion::Translate { child, .. } => child.paint(window, cx),
        };
        if let Some((timing, transition)) = *motion {
            window.paint_with_transition(timing, transition, paint);
        } else {
            paint(window);
        }
    }
}

fn transition_colors(element: Stateful<Div>) -> Stateful<Div> {
    element.transition_colors(theme::MOTION_FAST, theme::ease_out, |cx| !theme::reduce_motion(cx))
}

/// One selection mark shared by every item. Its bounds follow the selected
/// item's measured position, including when labels have different widths.
pub struct TabStrip {
    id: ElementId,
    selection: Rc<Cell<Option<Bounds<Pixels>>>>,
    segment: bool,
    theme: Theme,
}

pub fn tabs(id: impl Into<ElementId>, theme: Theme) -> TabStrip {
    TabStrip { id: id.into(), selection: Rc::default(), segment: false, theme }
}

pub fn segment_control(id: impl Into<ElementId>, theme: Theme) -> TabStrip {
    TabStrip { segment: true, ..tabs(id, theme) }
}

impl TabStrip {
    pub fn item(
        &self, id: impl Into<ElementId>, label: impl Into<SharedString>,
        selected: bool, enabled: bool,
    ) -> Stateful<Div> {
        let theme = self.theme;
        let selection = self.selection.clone();
        let color = if !enabled { theme.fg[2] } else if selected { theme.fg[0] } else { theme.fg[1] };
        button_shell(id, ButtonVariant::Ghost, false, enabled, theme)
            .relative().h(CONTROL_SM_H).px(theme::SP_2).min_w_0().text_color(rgb(color))
            .when(enabled, |tab| tab.tab_index(0))
            .child(theme::single_line(label).text_size(TEXT_SM)
                .when(selected, |label| label.font_weight(FontWeight::MEDIUM)))
            .when(selected, |item| item.child(gpui::canvas(
                move |bounds, _, _| selection.set(Some(bounds)), |_, (), _, _| {},
            ).absolute().inset_0()))
    }

    pub fn row<E: IntoElement>(&self, items: impl IntoIterator<Item = E>) -> Stateful<Div> {
        let mark = div().absolute().inset_0().child(SelectionMark {
            selection: self.selection.clone(), segment: self.segment, theme: self.theme,
        });
        let row = div().id(self.id.clone()).relative().flex().items_center();
        if self.segment {
            row.rounded(R_SM).border_1().border_color(rgb(self.theme.line)).child(mark).children(items)
        } else {
            row.gap(theme::SP_1).children(items).child(mark)
        }
    }
}

/// 横スクロールのバーが取る高さ。つまみより広くして掴みやすくする。
const SCROLLBAR_H: Pixels = theme::SP_4;

/// 横スクロールの位置と、ドラッグ中につまみのどこを持っているか。
#[derive(Clone, Default)]
pub(crate) struct HorizontalScrollState {
    pub(crate) scroll: ScrollHandle,
    drag: Rc<Cell<Option<Pixels>>>,
}

/// 横スクロールのつまみ。置いた枠いっぱいで操作を受け、あふれていなければ何も描かない。
pub(crate) fn horizontal_scrollbar(state: HorizontalScrollState, theme: Theme) -> Canvas<Hitbox> {
    let HorizontalScrollState { scroll, drag } = state;
    canvas(
        |bounds, window, _| window.insert_hitbox(bounds, HitboxBehavior::Normal),
        move |bounds, hitbox, window, _| {
            let max = scroll.max_offset().width;
            if max <= px(0.) || bounds.size.width <= px(0.) {
                return;
            }
            let visible = scroll.bounds().size.width;
            let thumb_width = (bounds.size.width * (visible / (visible + max)))
                .clamp(theme::SP_8.min(bounds.size.width / 2.), bounds.size.width);
            let travel = bounds.size.width - thumb_width;
            if travel <= px(0.) {
                return;
            }
            window.set_cursor_style(gpui::CursorStyle::PointingHand, &hitbox);
            let thumb_left = bounds.left() + travel * (-scroll.offset().x / max);
            let track = Bounds::new(
                point(bounds.left(), bounds.center().y - theme::SP_2 / 2.),
                size(bounds.size.width, theme::SP_2),
            );
            window.paint_quad(gpui::fill(track, rgb(theme.line)).corner_radii(theme::R_FULL));
            window.paint_quad(gpui::fill(
                Bounds::new(point(thumb_left, track.top()), size(thumb_width, track.size.height)),
                rgb(theme.fg[2]),
            ).corner_radii(theme::R_FULL));

            let view = window.current_view();
            let scroll_to = move |x: Pixels, grab: Pixels, cx: &mut App| {
                let fraction = ((x - bounds.left() - grab) / travel).clamp(0., 1.);
                scroll.set_offset(point(-max * fraction, scroll.offset().y));
                cx.notify(view);
            };
            window.on_mouse_event({
                let drag = drag.clone();
                let scroll_to = scroll_to.clone();
                move |event: &MouseDownEvent, phase, window, cx| {
                    if phase != DispatchPhase::Bubble || event.button != MouseButton::Left
                        || !hitbox.is_hovered(window)
                    {
                        return;
                    }
                    let grab = event.position.x - thumb_left;
                    let grab = if (px(0.)..=thumb_width).contains(&grab) { grab } else { thumb_width / 2. };
                    drag.set(Some(grab));
                    scroll_to(event.position.x, grab, cx);
                    cx.stop_propagation();
                }
            });
            window.on_mouse_event({
                let drag = drag.clone();
                move |event: &MouseMoveEvent, phase, _, cx| {
                    if phase == DispatchPhase::Capture && event.dragging() {
                        if let Some(grab) = drag.get() {
                            scroll_to(event.position.x, grab, cx);
                        }
                    }
                }
            });
            window.on_mouse_event(move |event: &MouseUpEvent, phase, _, _| {
                if phase == DispatchPhase::Capture && event.button == MouseButton::Left {
                    drag.set(None);
                }
            });
        },
    )
}

/// 中身が枠より広いときだけ、バーの高さを取る。幅が決まるのと同じレイアウトで決めるので、後からずれない。
struct ScrollbarSpace {
    content_width: Pixels,
}

impl IntoElement for ScrollbarSpace {
    type Element = Self;

    fn into_element(self) -> Self { self }
}

impl Element for ScrollbarSpace {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> { None }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> { None }

    fn request_layout(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        window: &mut Window, _: &mut App,
    ) -> (LayoutId, ()) {
        let content = self.content_width;
        let mut style = gpui::Style::default();
        style.flex_shrink = 0.;
        (window.request_measured_layout(style, move |known, available, _, _| {
            let width = known.width.unwrap_or(match available.width {
                AvailableSpace::Definite(width) => width,
                AvailableSpace::MinContent | AvailableSpace::MaxContent => px(0.),
            });
            size(width, if overflows(content, width) { SCROLLBAR_H } else { px(0.) })
        }), ())
    }

    fn prepaint(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        _: Bounds<Pixels>, _: &mut (), _: &mut Window, _: &mut App,
    ) {}

    fn paint(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        _: Bounds<Pixels>, _: &mut (), _: &mut (), _: &mut Window, _: &mut App,
    ) {}
}

/// 端数の丸めで 1px 未満だけ広いときは、あふれたとみなさない。
fn overflows(content: Pixels, visible: Pixels) -> bool {
    content >= visible + px(1.)
}

/// 自分でスクロールする枠（`uniform_list` など）のすぐ下に置く横スクロールバー。
#[derive(IntoElement)]
pub(crate) struct HorizontalScrollbarRow {
    id: ElementId,
    scroll: ScrollHandle,
    widest: AnyElement,
    theme: Theme,
}

impl HorizontalScrollbarRow {
    /// `widest` はいちばん幅の広い行と同じ幅になる要素。幅を測るだけで描かない。
    pub(crate) fn new(id: impl Into<ElementId>, scroll: ScrollHandle, widest: impl IntoElement, theme: Theme) -> Self {
        Self { id: id.into(), scroll, widest: widest.into_any_element(), theme }
    }
}

impl RenderOnce for HorizontalScrollbarRow {
    fn render(mut self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let content_width = natural_size(&mut self.widest, window, cx).width;
        let drag = window.use_keyed_state(self.id.clone(), cx, |_, _| Rc::<Cell<Option<Pixels>>>::default()).read(cx).clone();
        let selector = self.id;
        div().relative().w_full().flex_shrink_0()
            .child(ScrollbarSpace { content_width })
            .child(horizontal_scrollbar(HorizontalScrollState { scroll: self.scroll, drag }, self.theme)
                .absolute().inset_0())
            .debug_selector(move || format!("{selector}-scrollbar"))
    }
}

fn natural_size(element: &mut AnyElement, window: &mut Window, cx: &mut App) -> gpui::Size<Pixels> {
    element.layout_as_root(size(AvailableSpace::MaxContent, AvailableSpace::MaxContent), window, cx)
}

enum ScrollRow {
    Cells(Vec<AnyElement>),
    Pinned(AnyElement),
}

struct ScrollGroup {
    widest: AnyElement,
    first: bool,
    last: bool,
}

/// 折り返さない中身を横に動かす枠。あふれるときだけ下にバーを出し、横の位置は `id` ごとに覚える。
///
/// 枠の下端が画面の外にあるときは、バーを見えている範囲の下端に重ねる。
#[derive(IntoElement)]
pub(crate) struct HorizontalScroll {
    id: ElementId,
    theme: Theme,
    rows: Vec<ScrollRow>,
    group: Option<ScrollGroup>,
}

impl HorizontalScroll {
    pub(crate) fn new(id: impl Into<ElementId>, theme: Theme) -> Self {
        Self { id: id.into(), theme, rows: Vec::new(), group: None }
    }

    /// 一緒に横へ動く中身。何度足しても、いちばん広い中身に幅をそろえて同じ位置で動く。
    pub(crate) fn content(self, content: impl IntoElement) -> Self {
        self.cells([content.into_any_element()])
    }

    /// 横に並べ、列ごとに動かす中身。
    pub(crate) fn cells(mut self, cells: impl IntoIterator<Item = AnyElement>) -> Self {
        self.rows.push(ScrollRow::Cells(cells.into_iter().collect()));
        self
    }

    /// 枠の幅のまま横に動かさない中身。
    pub(crate) fn pinned(mut self, content: impl IntoElement) -> Self {
        self.rows.push(ScrollRow::Pinned(content.into_any_element()));
        self
    }

    /// 仮想リストの行に分かれた 1 つの中身。同じ `id` の行をまとめて動かし、バーは見えている最後の行に出す。
    pub(crate) fn group(mut self, widest: impl IntoElement, first: bool, last: bool) -> Self {
        self.group = Some(ScrollGroup { widest: widest.into_any_element(), first, last });
        self
    }
}

impl RenderOnce for HorizontalScroll {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Self { id, theme, rows, group } = self;
        let columns = rows.iter().map(|row| match row {
            ScrollRow::Cells(cells) => cells.len(),
            ScrollRow::Pinned(_) => 0,
        }).max().unwrap_or(0);
        let states = window.use_keyed_state((id.clone(), format!("columns-{columns}")), cx, |_, _| {
            (0..columns).map(|_| HorizontalScrollState::default()).collect::<Vec<_>>()
        }).read(cx).clone();

        let mut widths = vec![px(0.); columns];
        let grouped = group.is_some();
        let (first, last) = group.map_or((true, true), |mut group| {
            widths[0] = natural_size(&mut group.widest, window, cx).width;
            (group.first, group.last)
        });
        let mut measured = Vec::with_capacity(rows.len());
        for (index, row) in rows.into_iter().enumerate() {
            measured.push(match row {
                ScrollRow::Pinned(content) => Err(content),
                ScrollRow::Cells(cells) => Ok(cells.into_iter().enumerate().map(|(column, cell)| {
                    let cell_id = ElementId::from((id.clone(), format!("{index}-{column}")));
                    let selector = format!("{id}-content-{column}");
                    let mut content = div().flex().flex_col().w_full()
                        .debug_selector(move || selector.clone()).child(cell).into_any_element();
                    // Prepaint runs inside the viewport, so measure under the same element ID.
                    let natural = window.with_id(cell_id.clone(), |window| natural_size(&mut content, window, cx));
                    if !grouped {
                        widths[column] = widths[column].max(natural.width);
                    }
                    (cell_id, content, natural)
                }).collect::<Vec<_>>()),
            });
        }

        let divider = || div().w(px(1.)).flex_shrink_0().bg(rgb(theme.line));
        let split = |cells: Vec<AnyElement>| div().flex().w_full().flex_shrink_0()
            .children(cells.into_iter().enumerate().flat_map(|(column, cell)| {
                [(column > 0).then(|| divider().into_any_element()), Some(cell)].into_iter().flatten()
            }));
        let body: Vec<AnyElement> = measured.into_iter().map(|row| match row {
            Err(content) => content,
            Ok(cells) => split(cells.into_iter().enumerate().map(|(column, (cell_id, mut content, natural))| {
                let mut viewport = div().id(cell_id).flex().flex_1().min_w_0()
                    .overflow_x_scroll().track_scroll(&states[column].scroll);
                viewport.style().restrict_scroll_to_axis = Some(true);
                viewport.child(canvas(
                    move |bounds, window, cx| {
                        // The widest content already has its final layout from the measurement.
                        if overflows(bounds.size.width, natural.width) {
                            content.layout_as_root(bounds.size.into(), window, cx);
                        }
                        content.prepaint_at(bounds.origin, window, cx);
                        content
                    },
                    |_, mut content, window, cx| content.paint(window, cx),
                ).w(widths[column]).min_w(gpui::relative(1.)).h(natural.height).flex_shrink_0()).into_any_element()
            }).collect()).into_any_element(),
        }).collect();

        let scrolls: Vec<_> = states.iter().map(|state| state.scroll.clone()).collect();
        div().relative().flex().flex_col().w_full().min_w_0()
            // The viewport has already moved. Keep a vertical ancestor from reading the same delta.
            .on_scroll_wheel(move |event: &ScrollWheelEvent, window, cx| {
                let delta = event.delta.pixel_delta(window.line_height());
                if delta.x.abs() > delta.y.abs() && scrolls.iter().any(|scroll| scroll.max_offset().width > px(0.)) {
                    cx.stop_propagation();
                }
            })
            .children(body)
            .when(last, |root| root.child(split(widths.iter().map(|&content_width| {
                div().flex_1().min_w_0().child(ScrollbarSpace { content_width }).into_any_element()
            }).collect())))
            .child(split(states.into_iter().enumerate().map(|(column, state)| {
                floating_scrollbar(format!("{id}-scrollbar-{column}"), state, first, last, theme)
                    .flex_1().h_full().into_any_element()
            }).collect()).absolute().inset_0())
    }
}

/// `HorizontalScroll` の上に重ね、見えている下端にバーを置く。
fn floating_scrollbar(
    selector: String, state: HorizontalScrollState, first: bool, last: bool, theme: Theme,
) -> Canvas<Option<AnyElement>> {
    canvas(
        move |bounds, window, cx| {
            let edge = window.content_mask().bounds.bottom();
            let clipped = bounds.bottom() > edge;
            let enough_room = edge - bounds.top() >= if first { SCROLLBAR_H * 2. } else { px(1.) };
            let ends_here = last || bounds.bottom() == edge;
            if !overflows(state.scroll.max_offset().width, px(0.)) || !(if clipped { enough_room } else { ends_here }) {
                return None;
            }
            let bottom = bounds.bottom().min(edge);
            let mut bar = div().size_full().block_mouse_except_scroll().debug_selector(move || selector.clone())
                .when(clipped || !last, |bar| bar.bg(rgb(theme.log)))
                .child(horizontal_scrollbar(state, theme).size_full())
                .into_any_element();
            bar.prepaint_as_root(
                point(bounds.left(), bottom - SCROLLBAR_H),
                size(bounds.size.width, SCROLLBAR_H).into(), window, cx,
            );
            Some(bar)
        },
        |_, bar, window, cx| {
            if let Some(mut bar) = bar {
                bar.paint(window, cx);
            }
        },
    )
}

struct Tween<T> {
    from: T,
    to: T,
    start: Instant,
}

impl<T: Copy + PartialEq> Tween<T> {
    fn retarget(
        &mut self,
        target: T,
        now: Instant,
        duration: Duration,
        ease: fn(f32) -> f32,
        animate: bool,
        lerp: impl Fn(T, T, f32) -> T,
    ) -> (T, bool) {
        let sample = |tween: &Self| {
            let elapsed = now.saturating_duration_since(tween.start);
            if elapsed < duration && tween.from != tween.to {
                (lerp(tween.from, tween.to, ease(elapsed.as_secs_f32() / duration.as_secs_f32())), true)
            } else {
                (tween.to, false)
            }
        };
        if !animate {
            *self = Self { from: target, to: target, start: now };
        } else if self.to != target {
            *self = Self { from: sample(self).0, to: target, start: now };
        }
        sample(self)
    }
}

struct SelectionMark {
    selection: Rc<Cell<Option<Bounds<Pixels>>>>,
    segment: bool,
    theme: Theme,
}

impl IntoElement for SelectionMark {
    type Element = Self;

    fn into_element(self) -> Self { self }
}

impl Element for SelectionMark {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> { Some("selection-mark".into()) }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> { None }

    fn request_layout(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        window: &mut Window, cx: &mut App,
    ) -> (LayoutId, ()) {
        (window.request_layout(gpui::Style::default(), None, cx), ())
    }

    fn prepaint(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        _: Bounds<Pixels>, _: &mut (), _: &mut Window, _: &mut App,
    ) {}

    fn paint(
        &mut self, id: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        _: Bounds<Pixels>, _: &mut (), _: &mut (), window: &mut Window, cx: &mut App,
    ) {
        let Some(bounds) = self.selection.get() else { return };
        let target = if self.segment {
            bounds
        } else {
            Bounds::new(gpui::point(bounds.left(), bounds.bottom() - px(2.)),
                gpui::size(bounds.size.width, px(2.)))
        };
        let now = cx.background_executor().now();
        let animate = can_animate(bounds, window, cx);
        let motion = window.with_element_state(id.unwrap(), |state: Option<Tween<Bounds<Pixels>>>, _| {
            let mut tween = state.unwrap_or(Tween { from: target, to: target, start: now });
            let lerp = |a: Pixels, b: Pixels, t: f32| a + (b - a) * t;
            let moving = tween.retarget(target, now, theme::MOTION_BASE, theme::ease_out, animate,
                |a, b, t| Bounds::new(
                    gpui::point(lerp(a.left(), b.left(), t), lerp(a.top(), b.top(), t)),
                    gpui::size(lerp(a.size.width, b.size.width, t), lerp(a.size.height, b.size.height, t)),
                )).1;
            (moving.then_some((tween.start, tween.from)), tween)
        });
        let quad = if self.segment {
            gpui::quad(target, R_SM, rgb(self.theme.bg[2]),
                gpui::Edges::default(), gpui::transparent_black(), gpui::BorderStyle::default())
        } else {
            gpui::fill(target, rgb(self.theme.fg[0]))
        };
        if let Some((started, from)) = motion {
            let timing = gpui::PaintTiming { started, duration: theme::MOTION_BASE, easing: theme::ease_out };
            window.paint_with_transition(timing, gpui::PaintTransition::QuadBounds(from), |window| window.paint_quad(quad));
        } else {
            window.paint_quad(quad);
        }
    }
}

fn can_animate(bounds: Bounds<Pixels>, window: &Window, cx: &App) -> bool {
    !theme::reduce_motion(cx) && bounds.intersects(&window.content_mask().bounds)
}

pub(crate) fn animated_height(
    id: &'static str, width: Pixels, child: impl IntoElement, duration: Duration,
) -> impl IntoElement {
    AnimatedHeight { id: id.into(), width, child: child.into_any_element(), duration }
}

struct AnimatedHeight {
    id: ElementId,
    width: Pixels,
    child: AnyElement,
    duration: Duration,
}

impl IntoElement for AnimatedHeight {
    type Element = Self;
    fn into_element(self) -> Self { self }
}

impl Element for AnimatedHeight {
    type RequestLayoutState = Option<(Pixels, bool)>;
    type PrepaintState = Option<gpui::ContentMask<Pixels>>;

    fn id(&self) -> Option<ElementId> { Some(self.id.clone()) }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> { None }

    fn request_layout(
        &mut self, id: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        window: &mut Window, cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        if theme::reduce_motion(cx) || !window.is_window_active() {
            return (self.child.request_layout(window, cx), None);
        }

        // Measure the content at its final width. Only the outside box changes height.
        let available = gpui::size(gpui::AvailableSpace::Definite(self.width), gpui::AvailableSpace::MinContent);
        let natural = self.child.layout_as_root(available, window, cx);
        let now = cx.background_executor().now();
        let (height, moving) = window.with_element_state(id.unwrap(), |state: Option<Tween<Pixels>>, _| {
            let mut tween = state.unwrap_or(Tween { from: natural.height, to: natural.height, start: now });
            let shrinking = natural.height < tween.from || natural.height < tween.to;
            let (duration, easing) = if shrinking {
                (theme::MOTION_FAST, theme::ease_exit as fn(f32) -> f32)
            } else {
                (self.duration, theme::ease_out as fn(f32) -> f32)
            };
            let value = tween.retarget(natural.height, now, duration, easing, true,
                |from, to, t| from + (to - from) * t);
            (value, tween)
        });
        let mut style = gpui::Style::default();
        style.size = gpui::size(self.width.into(), height.into());
        style.flex_shrink = 0.;
        (window.request_layout(style, None, cx), Some((natural.height, moving)))
    }

    fn prepaint(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>, state: &mut Self::RequestLayoutState, window: &mut Window, cx: &mut App,
    ) -> Self::PrepaintState {
        let Some((natural, moving)) = *state else {
            self.child.prepaint(window, cx);
            return None;
        };
        let mask = moving.then_some(gpui::ContentMask { bounds });
        if moving && Bounds::new(bounds.origin, gpui::size(bounds.size.width, natural.max(bounds.size.height)))
            .intersects(&window.content_mask().bounds)
        {
            window.request_animation_frame();
        }
        window.with_content_mask(mask.clone(), |window| self.child.prepaint_at(bounds.origin, window, cx));
        mask
    }

    fn paint(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        _: Bounds<Pixels>, _: &mut Self::RequestLayoutState, mask: &mut Self::PrepaintState, window: &mut Window, cx: &mut App,
    ) {
        window.with_content_mask(mask.clone(), |window| self.child.paint(window, cx));
    }
}

pub fn surface_motion(
    id: impl Into<ElementId>, child: impl IntoElement, duration: Duration, shift: Pixels,
) -> impl IntoElement {
    offset_surface_motion(id, child, duration, gpui::point(px(0.), shift))
}

pub(crate) fn offset_surface_motion(
    id: impl Into<ElementId>, child: impl IntoElement, duration: Duration, shift: gpui::Point<Pixels>,
) -> impl IntoElement {
    SurfaceMotion { id: Some(id.into()), child: child.into_any_element(), duration, shift: Rc::new(Cell::new(shift)), started: None }
}

/// Callers drop this wrapper once the fade ends. It adds no element ID, so the child keeps its state.
pub(crate) fn timed_appearance(
    child: impl IntoElement, started: std::time::Instant, duration: Duration, shift: Pixels,
) -> impl IntoElement {
    SurfaceMotion { id: None, child: child.into_any_element(), duration, shift: Rc::new(Cell::new(gpui::point(px(0.), shift))), started: Some(started) }
}

struct SurfaceMotion {
    id: Option<ElementId>,
    child: AnyElement,
    duration: Duration,
    shift: Rc<Cell<gpui::Point<Pixels>>>,
    started: Option<std::time::Instant>,
}

impl IntoElement for SurfaceMotion {
    type Element = Self;

    fn into_element(self) -> Self { self }
}

impl Element for SurfaceMotion {
    type RequestLayoutState = ();
    type PrepaintState = bool;

    fn id(&self) -> Option<ElementId> { self.id.clone() }
    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> { None }

    fn request_layout(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        window: &mut Window, cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self, _: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>, _: &mut (), window: &mut Window, cx: &mut App,
    ) -> bool {
        self.child.prepaint(window, cx);
        bounds.intersects(&window.content_mask().bounds)
    }

    fn paint(
        &mut self, id: Option<&GlobalElementId>, _: Option<&InspectorElementId>,
        _: Bounds<Pixels>, _: &mut (), visible: &mut bool, window: &mut Window, cx: &mut App,
    ) {
        if *visible && !theme::reduce_motion(cx) {
            let now = cx.background_executor().now();
            if let Some(started) = self.started {
                if window.is_window_active() && now.saturating_duration_since(started) < self.duration {
                    let timing = gpui::PaintTiming { started, duration: self.duration, easing: theme::ease_out };
                    window.paint_with_transition(timing, gpui::PaintTransition::Appear(self.shift.get()),
                        |window| self.child.paint(window, cx));
                    return;
                }
            } else {
                window.paint_fading_surface(id.unwrap(), now, self.duration, theme::MOTION_FAST,
                    theme::ease_out, theme::ease_exit, self.shift.get(), |window| self.child.paint(window, cx));
                return;
            }
        }
        self.child.paint(window, cx);
    }
}

#[cfg(test)]
pub(crate) mod scroll_tests {
    use super::*;
    use gpui::{Modifiers, Render, ScrollDelta, VisualTestContext};

    fn bounds_of(cx: &mut VisualTestContext, selector: String) -> Bounds<Pixels> {
        let name: &'static str = Box::leak(selector.into_boxed_str());
        cx.debug_bounds(name).unwrap_or_else(|| panic!("missing {name}"))
    }

    pub(crate) fn draw(cx: &mut VisualTestContext) {
        cx.update(crate::ui_diagnostics::draw_for_bounds);
    }

    pub(crate) fn wheel(cx: &mut VisualTestContext, position: gpui::Point<Pixels>, x: f32, y: f32) {
        cx.simulate_event(ScrollWheelEvent {
            position,
            delta: ScrollDelta::Pixels(point(px(x), px(y))),
            ..Default::default()
        });
        draw(cx);
    }

    /// つまみを左端から右端、また左端へ動かす。`content` が枠の右端とそろい、元に戻ることを確かめる。
    fn drag_to_both_ends(cx: &mut VisualTestContext, bar: String, content: impl Fn(&mut VisualTestContext) -> Bounds<Pixels>) {
        let bar = bounds_of(cx, bar);
        assert!(bar.size.height >= theme::SP_4 && bar.size.width > theme::SP_8, "{bar:?}");
        let at = |x| point(x, bar.center().y);
        let right = at(bar.right() + px(40.));
        // Start clear of the panel edges, which have their own resize handles.
        for (from, to) in [(at(bar.left() + px(12.)), right), (at(bar.right() - px(12.)), at(bar.left() - px(40.)))] {
            cx.simulate_mouse_move(from, None, Modifiers::default());
            cx.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_move(to, MouseButton::Left, Modifiers::default());
            cx.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
            draw(cx);
            draw(cx);
            let content = content(cx);
            if to == right {
                assert!((content.right() - bar.right()).abs() <= px(1.5), "right end: {content:?} {bar:?}");
            } else {
                assert!((content.left() - bar.left()).abs() <= px(1.5), "left end: {content:?} {bar:?}");
            }
        }
    }

    /// `HorizontalScroll` の `column` 列目が、横ホイールとバーのドラッグの両方で動き、描き直しても戻らない。
    pub(crate) fn assert_scrolls_sideways(cx: &mut VisualTestContext, id: &str, column: usize) {
        draw(cx);
        let content = |cx: &mut VisualTestContext| bounds_of(cx, format!("{id}-content-{column}"));
        let bar = bounds_of(cx, format!("{id}-scrollbar-{column}"));
        let start = content(cx);
        assert!(start.right() > bar.right() + px(80.), "{start:?} {bar:?}");
        wheel(cx, point(bar.center().x, bar.top() - px(3.)), -40., 0.);
        assert_eq!(content(cx).left(), start.left() - px(40.), "{id}: wheel");
        draw(cx);
        assert_eq!(content(cx).left(), start.left() - px(40.), "{id}: redraw");
        drag_to_both_ends(cx, format!("{id}-scrollbar-{column}"), content);
    }

    /// 自分でスクロールする枠の下に置いたバーのドラッグで、中身が両端まで動く。`first` は左端、`last` は右端の部品。
    pub(crate) fn assert_bar_row_drags(cx: &mut VisualTestContext, id: &str, first: &'static str, last: &'static str) {
        draw(cx);
        drag_to_both_ends(cx, format!("{id}-scrollbar"), |cx| {
            cx.debug_bounds(first).unwrap().union(&cx.debug_bounds(last).unwrap())
        });
    }

    struct Page {
        columns: usize,
        width: Pixels,
        rows: usize,
        scroll: ScrollHandle,
        renders: usize,
    }

    impl Render for Page {
        fn render(&mut self, _: &mut Window, _: &mut gpui::Context<Self>) -> impl IntoElement {
            self.renders += 1;
            let theme = Theme::current();
            let block = |width| div().h(px(20.) * self.rows).w(width).into_any_element();
            div().id("page").size_full().overflow_y_scroll().track_scroll(&self.scroll).child(
                div().h(px(2000.)).child(div().debug_selector(|| "block".into()).child(
                    HorizontalScroll::new("wide", theme)
                        .cells((0..self.columns).map(|column| block(self.width * (column + 1) as f32)))
                        .pinned(div().debug_selector(|| "pinned".into()).h(px(10.)).child("コメント".repeat(80)))
                        .cells((0..self.columns).map(|_| block(px(10.)))),
                )),
            )
        }
    }

    fn page(cx: &mut gpui::TestAppContext, columns: usize, width: f32, rows: usize)
        -> (gpui::Entity<Page>, &mut VisualTestContext)
    {
        let (view, cx) = cx.add_window_view(|_, _| Page {
            columns, width: px(width), rows, scroll: ScrollHandle::new(), renders: 0,
        });
        cx.simulate_resize(size(px(400.), px(300.)));
        draw(cx);
        (view, cx)
    }

    #[gpui::test]
    fn a_wide_block_scrolls_sideways_without_taking_the_vertical_wheel(cx: &mut gpui::TestAppContext) {
        let (view, cx) = page(cx, 1, 900., 5);
        let vertical = |cx: &mut VisualTestContext| view.read_with(cx, |page, _| page.scroll.offset().y);
        assert_scrolls_sideways(cx, "wide", 0);
        assert_eq!(vertical(cx), px(0.), "a sideways wheel leaves the page alone");
        assert_eq!(cx.debug_bounds("pinned").unwrap().size.width, px(400.), "notes keep the visible width");

        wheel(cx, point(px(200.), px(30.)), -60., 0.);
        let moved = bounds_of(cx, "wide-content-0".into()).left();
        wheel(cx, point(px(200.), px(30.)), 0., -70.);
        assert_eq!((vertical(cx), bounds_of(cx, "wide-content-0".into()).left()), (px(-70.), moved));
    }

    #[gpui::test]
    fn columns_scroll_separately(cx: &mut gpui::TestAppContext) {
        let (view, cx) = page(cx, 2, 500., 5);
        let other = bounds_of(cx, "wide-content-1".into());
        assert_scrolls_sideways(cx, "wide", 0);
        assert_eq!(bounds_of(cx, "wide-content-1".into()), other);
        assert_scrolls_sideways(cx, "wide", 1);

        for columns in [0, 1] {
            view.update(cx, |page, cx| { page.columns = columns; cx.notify(); });
            draw(cx);
        }
        assert_scrolls_sideways(cx, "wide", 0);
    }

    #[gpui::test]
    fn the_bar_takes_room_only_when_the_block_overflows(cx: &mut gpui::TestAppContext) {
        let (view, cx) = page(cx, 1, 390., 5);
        assert!(cx.debug_bounds("wide-scrollbar-0").is_none());
        assert_eq!(cx.debug_bounds("block").unwrap().size.height, px(210.));

        // The first frame already has the final height, so nothing below shifts afterwards.
        let before = view.read_with(cx, |page, _| page.renders);
        view.update(cx, |page, cx| { page.width = px(900.); cx.notify(); });
        assert_eq!(view.read_with(cx, |page, _| page.renders), before + 1);
        assert_eq!(cx.debug_bounds("block").unwrap().size.height, px(210.) + SCROLLBAR_H);
        assert!(cx.debug_bounds("wide-scrollbar-0").is_some());
    }

    #[gpui::test]
    fn the_bar_stays_in_view_when_the_block_is_taller_than_the_page(cx: &mut gpui::TestAppContext) {
        let (_, cx) = page(cx, 1, 900., 40);
        assert_eq!(bounds_of(cx, "wide-scrollbar-0".into()).bottom(), px(300.));
        assert_scrolls_sideways(cx, "wide", 0);
        wheel(cx, point(px(200.), px(30.)), 0., -1500.);
        let block = cx.debug_bounds("block").unwrap();
        assert!(block.bottom() < px(300.));
        assert_eq!(bounds_of(cx, "wide-scrollbar-0".into()).bottom(), block.bottom());
    }

    #[test]
    fn the_thumb_stands_out_from_the_track_and_surfaces() {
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
                let thumb = luminance(theme.fg[2]);
                for behind in [theme.line, theme.log, theme.card, theme.bg[1]] {
                    let behind = luminance(behind);
                    let ratio = (thumb.max(behind) + 0.05) / (thumb.min(behind) + 0.05);
                    assert!(ratio >= 3.0, "{preset:?} light={light} ratio={ratio:.2}");
                }
            }
        }
    }
}

#[cfg(test)]
mod motion_tests {
    use super::*;
    use gpui::{ClickEvent, Context, Render};
    use hisyocode_core::ui_prefs::ReducedMotion;

    struct Controls {
        selected: usize,
        open: bool,
        offscreen: bool,
        renders: Rc<Cell<usize>>,
    }

    impl Render for Controls {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            window.set_paint_motion_enabled(!theme::reduce_motion(cx));
            self.renders.set(self.renders.get() + 1);
            let theme = Theme::current();
            let strip = tabs("test-tabs", theme);
            div().size_full().child(strip.row(["短い", "長いラベル", "無効"].into_iter().enumerate().map(|(index, label)| {
                strip.item(("test-tab", index), label, self.selected == index, index != 2)
                    .debug_selector(move || format!("test-tab-{index}"))
                    .when(index != 2, |item| {
                        item.on_click(cx.listener(move |view, _: &ClickEvent, _, cx| {
                            view.selected = index;
                            cx.notify();
                        }))
                    })
            })))
                .when(self.open, |root| {
                    root.child(div().absolute().left_4().top(if self.offscreen { px(900.) } else { px(100.) })
                        .child(surface_motion("test-surface", popover_surface(theme).w(px(180.)).h(px(80.)),
                            theme::MOTION_POP, theme::MOTION_SHIFT)))
                })
        }
    }

    #[gpui::test]
    fn transitions_present_without_rendering_the_view_and_stop_at_rest(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(theme::MotionPreference { system: false, setting: ReducedMotion::System }));
        let clock = cx.executor();
        let renders = Rc::new(Cell::new(0));
        let (view, cx) = cx.add_window_view(|_, _| Controls {
            selected: 0, open: false, offscreen: false, renders: renders.clone(),
        });
        cx.simulate_resize(gpui::size(px(450.), px(300.)));
        cx.update(crate::ui_diagnostics::draw_for_bounds);

        let click = |cx: &mut gpui::VisualTestContext, index| {
            let bounds = cx.debug_bounds(["test-tab-0", "test-tab-1", "test-tab-2"][index]).unwrap();
            cx.simulate_click(bounds.center(), gpui::Modifiers::default());
        };
        let motion = |cx: &mut gpui::VisualTestContext| cx.update(|window, cx| window.sample_paint_motion(cx));
        assert!(!motion(cx));
        click(cx, 2);
        assert_eq!(view.read_with(cx, |view, _| view.selected), 0);
        click(cx, 1);
        assert_eq!(view.read_with(cx, |view, _| view.selected), 1);
        assert!(motion(cx), "selection is moving");
        let after_click = renders.get();
        clock.advance_clock(theme::MOTION_BASE / 2);
        assert!(motion(cx));
        assert_eq!(renders.get(), after_click);
        clock.advance_clock(theme::MOTION_BASE);
        assert!(!motion(cx), "the selection mark stops presenting frames");
        assert_eq!(renders.get(), after_click);

        view.update(cx, |view, cx| { view.open = true; cx.notify(); });
        assert!(motion(cx), "surface enters");
        clock.advance_clock(theme::MOTION_POP);
        assert!(!motion(cx));
        view.update(cx, |view, cx| { view.open = false; cx.notify(); });
        let after_dismiss = renders.get();
        assert!(motion(cx), "the dismissed surface retains paint only");
        clock.advance_clock(theme::MOTION_FAST);
        assert!(!motion(cx));
        assert_eq!(renders.get(), after_dismiss);

        view.update(cx, |view, cx| { view.offscreen = true; view.open = true; cx.notify(); });
        assert!(!motion(cx), "an offscreen surface has no presentation frames");
    }

    struct Appearing {
        started: std::time::Instant,
        initialized: Rc<Cell<usize>>,
    }

    impl Render for Appearing {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let initialized = self.initialized.clone();
            let child = div().id("child").child(gpui::canvas(move |_, window, cx| {
                window.use_keyed_state("state", cx, |_, _| initialized.set(initialized.get() + 1));
            }, |_, _, _, _| {}).size_full());
            let elapsed = cx.background_executor().now().saturating_duration_since(self.started);
            if elapsed < theme::MOTION_BASE {
                timed_appearance(child, self.started, theme::MOTION_BASE, px(0.)).into_any_element()
            } else {
                child.into_any_element()
            }
        }
    }

    #[gpui::test]
    fn finished_appearance_keeps_the_state_of_its_child(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(theme::MotionPreference { system: false, setting: ReducedMotion::System }));
        let clock = cx.executor();
        let initialized = Rc::new(Cell::new(0));
        let (view, cx) = cx.add_window_view(|_, cx| Appearing {
            started: cx.background_executor().now(), initialized: initialized.clone(),
        });
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(initialized.get(), 1);
        clock.advance_clock(theme::MOTION_BASE);
        view.update(cx, |_, cx| cx.notify());
        cx.update(crate::ui_diagnostics::draw_for_bounds);
        assert_eq!(initialized.get(), 1, "removing the fade rebuilt its child");
    }

    #[gpui::test]
    fn reduced_motion_applies_the_final_state_immediately(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| cx.set_global(theme::MotionPreference { system: false, setting: ReducedMotion::On }));
        let (view, cx) = cx.add_window_view(|_, _| Controls {
            selected: 0, open: false, offscreen: false, renders: Rc::default(),
        });
        cx.simulate_resize(gpui::size(px(450.), px(300.)));
        view.update(cx, |view, cx| {
            view.selected = 1;
            view.open = true;
            assert!(theme::reduce_motion(cx));
            cx.notify();
        });
        assert!(!cx.update(|window, cx| window.sample_paint_motion(cx)));
        cx.update(|_, cx| cx.set_global(theme::MotionPreference { system: true, setting: ReducedMotion::Off }));
        view.update(cx, |_, cx| assert!(!theme::reduce_motion(cx)));
        cx.update(|_, cx| cx.set_global(theme::MotionPreference { system: true, setting: ReducedMotion::System }));
        view.update(cx, |_, cx| assert!(theme::reduce_motion(cx)));
    }
}
