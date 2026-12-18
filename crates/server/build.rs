use std::{env, fmt::Write, fs, path::PathBuf};

use serde_json::Value;

fn source(path: &str) -> String {
    println!("cargo:rerun-if-changed={path}");
    fs::read_to_string(path).unwrap_or_else(|error| panic!("{path}: {error}"))
}

fn variables(css: &mut String, tokens: &Value) {
    for (name, value) in tokens.as_object().unwrap() {
        let name = name.to_ascii_lowercase().replace('_', "-");
        // The typography scale annotates the default size after its CSS value.
        let value = value.as_str().unwrap().split(" (").next().unwrap();
        if name.starts_with("text-") {
            writeln!(css, "  --{name}: calc({value} * var(--text-scale));").unwrap();
        } else {
            writeln!(css, "  --{name}: {value};").unwrap();
        }
    }
}

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let design: Value = serde_json::from_str(&source("../../design-system.config.json")).unwrap();
    let tokens = &design["tokens"];
    let colors = &tokens["colors"];
    let system = &design["system"];

    let mut css = String::from(":root {\n");
    variables(&mut css, &colors["light"]);
    variables(&mut css, &tokens["radii"]);
    for group in ["motion", "spacing", "layout"] {
        variables(&mut css, &tokens[group]);
    }
    for (name, value) in tokens["z"].as_object().unwrap() {
        let name = name.to_ascii_lowercase().replace('_', "-");
        writeln!(css, "  --{name}: {value};").unwrap();
    }
    let shadow = &tokens["shadow"]["floating"];
    css.push_str("  --floating-shadow:");
    for part in ["offset_x", "offset_y", "blur", "spread", "color"] {
        write!(css, " {}", shadow[part].as_str().unwrap()).unwrap();
    }
    css.push_str(";\n");
    variables(&mut css, &tokens["typography"]["web"]);
    variables(&mut css, &system["typography"]["scale"]);
    variables(&mut css, &system["spacing_and_radii"]["control_heights"]);
    css.push_str("}\n:root[data-theme=dark] {\n");
    variables(&mut css, &colors["dark"]);
    css.push_str("}\n@media (prefers-color-scheme: dark) {\n:root:not([data-theme=light]) {\n");
    variables(&mut css, &colors["dark"]);
    css.push_str("}\n}\n");
    css.push_str(".image-dialog {\n");
    for (name, token) in [
        ("overlay", "bg_canvas"),
        ("control", "bg_elevated"),
        ("text", "fg_primary"),
        ("border", "line_strong"),
    ] {
        writeln!(
            css,
            "  --image-{name}: {};",
            colors["dark"][token].as_str().unwrap()
        )
        .unwrap();
    }
    css.push_str("}\n");
    css.push_str(&source("webapp/app.css"));
    fs::write(out.join("app.css"), css).unwrap();

    let light = colors["light"]["bg_rail"].as_str().unwrap();
    let dark = colors["dark"]["bg_rail"].as_str().unwrap();
    let manifest = source("webapp/manifest.webmanifest").replace("__THEME_DARK__", dark);
    fs::write(out.join("manifest.webmanifest"), manifest).unwrap();

    let mut sprite = String::from("<svg class=\"icon-sprite\" aria-hidden=\"true\">\n");
    for name in [
        "arrow-down",
        "arrow-left",
        "arrow-up",
        "check",
        "chevron-down",
        "chevron-right",
        "circle-alert",
        "copy",
        "download",
        "ellipsis",
        "file",
        "file-diff",
        "folder",
        "globe",
        "grip-vertical",
        "image",
        "message-square",
        "plus",
        "search",
        "settings",
        "shield",
        "shield-alert",
        "square",
        "star",
        "terminal",
        "x",
    ] {
        symbol(&mut sprite, name, &format!("icons/{name}"));
    }
    for (id, asset) in [
        ("agy", "antigravity-color"),
        ("claude", "claude-color"),
        ("codex", "codex-color"),
        ("cursor", "cursor"),
        ("deepseek", "deepseek"),
        ("devin", "devin"),
        ("grok", "grok"),
        ("opencode", "opencode"),
        ("sakana", "sakana-color"),
    ] {
        symbol(
            &mut sprite,
            &format!("provider-{id}"),
            &format!("providers/{asset}"),
        );
    }
    sprite.push_str("</svg>\n");
    let html = source("webapp/index.html")
        .replace("__THEME_LIGHT__", light)
        .replace("__THEME_DARK__", dark)
        .replace("<!-- desktop icons -->", &sprite);
    fs::write(out.join("index.html"), html).unwrap();
}

fn symbol(sprite: &mut String, id: &str, asset: &str) {
    let svg = source(&format!("../app-gpui/assets/{asset}.svg"));
    let (license, svg) = svg.split_once("<svg").unwrap();
    let (attributes, content) = svg.split_once('>').unwrap();
    // Keep the desktop drawing attributes, without its standalone SVG layout.
    let attributes = attributes
        .replace("width=\"24\"", "")
        .replace("height=\"24\"", "")
        .replace("width=\"1em\"", "")
        .replace("height=\"1em\"", "")
        .replace("style=\"flex:none;line-height:1\"", "");
    let attributes = if asset.starts_with("icons/") {
        attributes.replace("stroke-width=\"2\"", "stroke-width=\"1.5\"")
    } else {
        attributes
    };
    let content = content.trim_end().strip_suffix("</svg>").unwrap();
    writeln!(
        sprite,
        "{license}<symbol id=\"icon-{id}\"{attributes}>{content}</symbol>"
    )
    .unwrap();
}
