use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    fmt::Write,
    fs,
    path::PathBuf,
};

use serde_json::Value;

/// Each reply opens a new connection, so the page loads joined files instead of every module.
/// Modules run in this order. The first one of a file also decides how that file starts.
const SCRIPTS: &[(&str, &[&str])] = &[
    (
        "app",
        &[
            "dom",
            "session",
            "motion",
            "connection",
            "images",
            "list",
            "project",
            "turns",
            "approvals",
            "outbox",
            "conversation",
            "composer",
            "launch",
            "diff",
            "push",
            "views",
            "thread-menu",
            "sheet",
            "route",
            "secure",
            "app",
        ],
    ),
    ("markdown", &["markdown", "scroll"]),
    ("settings", &["settings"]),
    ("workspace", &["workspace"]),
    ("share", &["share"]),
];

const STYLES: &[&str] = &[
    "base",
    "parts",
    "list",
    "conversation",
    "composer",
    "sheet",
    "settings",
    "workspace",
    "images",
    "wide",
    "motion",
];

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
    for name in STYLES {
        css.push_str(&compact_css(&source(&format!("webapp/css/{name}.css"))));
    }
    fs::write(out.join("app.css"), css).unwrap();

    let light = colors["light"]["bg_rail"].as_str().unwrap();
    let dark = colors["dark"]["bg_rail"].as_str().unwrap();
    let manifest = source("webapp/manifest.webmanifest").replace("__THEME_DARK__", dark);
    fs::write(out.join("manifest.webmanifest"), manifest).unwrap();

    for (name, modules) in SCRIPTS {
        fs::write(out.join(format!("{name}.js")), join_modules(modules)).unwrap();
    }

    let mut sprite = String::from("<svg class=\"icon-sprite\" aria-hidden=\"true\">\n");
    for name in [
        "arrow-down",
        "arrow-left",
        "arrow-up",
        "arrow-right",
        "check",
        "chevron-down",
        "chevron-right",
        "circle-alert",
        "copy",
        "download",
        "ellipsis",
        "eye",
        "eye-off",
        "file",
        "file-diff",
        "folder",
        "globe",
        "grip-vertical",
        "image",
        "message-square",
        "pencil",
        "plus",
        "quote",
        "refresh-cw",
        "search",
        "settings",
        "shield",
        "shield-alert",
        "square",
        "terminal",
        "x",
    ] {
        symbol(
            &mut sprite,
            name,
            &format!("../app-gpui/assets/icons/{name}"),
        );
    }
    for name in ["archive", "circle-user-round", "message-square-plus", "pin"] {
        symbol(&mut sprite, name, &format!("webapp/icons/{name}"));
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
            &format!("../app-gpui/assets/providers/{asset}"),
        );
    }
    sprite.push_str("</svg>\n");
    let html = source("webapp/index.html")
        .replace("__THEME_LIGHT__", light)
        .replace("__THEME_DARK__", dark)
        .replace("<!-- desktop icons -->", &sprite);
    let html: String = html
        .lines()
        .map(|line| line.trim_start().to_owned() + "\n")
        .collect();
    fs::write(out.join("index.html"), html).unwrap();
}

/// The declared name of a top-level line such as `export async function name(`.
fn declared(line: &str) -> Option<&str> {
    let mut rest = line.strip_prefix("export ").unwrap_or(line);
    rest = rest.strip_prefix("async ").unwrap_or(rest);
    let rest = ["function ", "const ", "let ", "class "]
        .iter()
        .find_map(|keyword| rest.strip_prefix(keyword))?;
    let end = rest
        .find(|c: char| !c.is_alphanumeric() && c != '_' && c != '$')
        .unwrap_or(rest.len());
    Some(&rest[..end]).filter(|name| !name.is_empty())
}

/// Joins modules that share one scope. Imports between them go away, and the others are listed
/// once at the end, where they still load first.
fn join_modules(modules: &[&str]) -> String {
    let owner = |module: &str| {
        SCRIPTS
            .iter()
            .find(|(_, modules)| modules.contains(&module))
            .unwrap_or_else(|| panic!("webapp/{module}.js is not in SCRIPTS"))
            .0
    };
    let mut joined = String::new();
    let mut imports: BTreeMap<&str, BTreeSet<String>> = BTreeMap::new();
    let mut names = BTreeMap::new();
    for module in modules {
        let path = format!("webapp/{module}.js");
        for line in source(&path).lines() {
            if let Some(import) = line.strip_prefix("import ") {
                let (wanted, from) = import
                    .rsplit_once("\"./")
                    .unwrap_or_else(|| panic!("{path}: {line}"));
                let from = from
                    .strip_suffix(".js\";")
                    .unwrap_or_else(|| panic!("{path}: {line}"));
                if modules.contains(&from) {
                    continue;
                }
                let wanted = wanted
                    .strip_prefix("{ ")
                    .and_then(|wanted| wanted.strip_suffix(" } from "))
                    .unwrap_or_else(|| panic!("{path}: {line}"));
                imports
                    .entry(owner(from))
                    .or_default()
                    .extend(wanted.split(", ").map(str::to_owned));
                continue;
            }
            if let Some(name) = declared(line) {
                if let Some(other) = names.insert(name.to_owned(), module) {
                    panic!("{path}: {name} is also declared in webapp/{other}.js");
                }
            }
            // Indentation can go because no template string continues on a second line.
            assert!(
                line.replace("\\`", "").matches('`').count() % 2 == 0,
                "{path}: {line}"
            );
            let line = line.trim();
            if !line.is_empty() && !line.starts_with("//") {
                joined.push_str(line);
                joined.push('\n');
            }
        }
    }
    for (file, names) in imports {
        let names: Vec<_> = names.into_iter().collect();
        writeln!(
            joined,
            "import {{ {} }} from \"./{file}.js\";",
            names.join(", ")
        )
        .unwrap();
    }
    joined
}

fn compact_css(css: &str) -> String {
    let mut compact = String::new();
    let mut rest = css;
    while let Some((before, comment)) = rest.split_once("/*") {
        compact.push_str(before);
        rest = comment.split_once("*/").unwrap().1;
    }
    compact.push_str(rest);
    compact
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .fold(String::new(), |css, line| css + line + "\n")
}

fn symbol(sprite: &mut String, id: &str, asset: &str) {
    let svg = source(&format!("{asset}.svg"));
    let (license, svg) = svg.split_once("<svg").unwrap();
    let license = if sprite.contains(license.trim()) {
        ""
    } else {
        license
    };
    let (attributes, content) = svg.split_once('>').unwrap();
    // Keep the desktop drawing attributes, without its standalone SVG layout.
    let attributes = attributes
        .replace("width=\"24\"", "")
        .replace("height=\"24\"", "")
        .replace("width=\"1em\"", "")
        .replace("height=\"1em\"", "")
        .replace("style=\"flex:none;line-height:1\"", "");
    let attributes = if asset.contains("/icons/") {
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
