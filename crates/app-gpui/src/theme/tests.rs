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
        serde_json::from_str(include_str!("../../../../design-system.config.json")).unwrap();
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
    let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for source in crate::test_sources::production(&src) {
        // 表の列を分ける細い罫線だけは、面と同じ無彩色の線なので残す。
        let compact: String = source.text.split_whitespace().collect::<String>()
            .replace(".border_l_1().border_color(rgb(theme.line))", "");
        for banned in [".border_l(", ".border_l_1(", ".border_l_2(", ".border_l_4(", "linear_gradient", ".shadow_"] {
            assert!(!compact.contains(banned), "{} uses {banned}", source.path.display());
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
