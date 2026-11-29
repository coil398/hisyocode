use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SkillDoc {
    pub rel: String,
    pub kind: String,
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
    pub enabled: bool,
    pub body: String,
    pub docs: Vec<SkillDoc>,
    pub path: String,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct SkillFileIn {
    pub rel: String,
    pub text: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillDocBody {
    pub kind: String,
    pub text: String,
    pub title: String,
    pub html: String,
}

pub fn root() -> PathBuf {
    crate::secretary::home_dir().join("skills")
}

pub fn ensure() -> Result<PathBuf, String> {
    let dir = root();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    seed_if_empty(&dir)?;
    seed_guide(&dir)?;
    seed_bug(&dir)?;
    Ok(dir)
}

pub fn list() -> Result<Vec<Skill>, String> {
    let dir = ensure()?;
    let mut out = Vec::new();
    let rd = fs::read_dir(&dir).map_err(|e| e.to_string())?;
    for ent in rd.flatten() {
        let path = ent.path();
        if !path.is_dir() {
            continue;
        }
        if let Some(s) = read_skill(&path) {
            out.push(s);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

pub fn context_block() -> String {
    let Ok(skills) = list() else {
        return String::new();
    };
    let on: Vec<_> = skills.into_iter().filter(|s| s.enabled).collect();
    if on.is_empty() {
        return String::new();
    }
    let mut lines = vec!["# SKILLS".into()];
    for s in &on {
        lines.push(format!("- {}: {}", s.id, s.description));
    }
    let mut used = 0usize;
    for s in &on {
        let body = s.body.trim();
        if body.is_empty() {
            continue;
        }
        let take: String = body.chars().take(1200).collect();
        let chunk = format!("\n# SKILL {}\n{}", s.id, take);
        if used + chunk.len() > 4000 {
            break;
        }
        used += chunk.len();
        lines.push(chunk);
    }
    lines.join("\n")
}

pub fn import_paths(paths: Vec<String>) -> Result<Vec<Skill>, String> {
    let dest_root = ensure()?;
    for p in paths {
        let src = PathBuf::from(&p);
        if !src.exists() {
            continue;
        }
        if src.is_dir() {
            import_dir(&src, &dest_root)?;
        } else if is_doc(&src) {
            import_single_file(&src, &dest_root)?;
        }
    }
    list()
}

pub fn import_files(files: Vec<SkillFileIn>) -> Result<Vec<Skill>, String> {
    if files.is_empty() {
        return list();
    }
    let dest_root = ensure()?;
    let groups = group_files(files);
    for group in groups {
        write_group(&dest_root, group)?;
    }
    list()
}

pub fn set_enabled(id: &str, enabled: bool) -> Result<Vec<Skill>, String> {
    let dir = ensure()?.join(sanitize_id(id));
    let path = dir.join("SKILL.md");
    let raw = fs::read_to_string(&path).unwrap_or_default();
    let next = set_frontmatter_enabled(&raw, enabled);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    fs::write(path, next).map_err(|e| e.to_string())?;
    list()
}

pub fn remove(id: &str) -> Result<Vec<Skill>, String> {
    let dir = ensure()?.join(sanitize_id(id));
    if dir.exists() {
        fs::remove_dir_all(dir).map_err(|e| e.to_string())?;
    }
    list()
}

pub fn reveal(id: &str) -> Result<(), String> {
    let dir = ensure()?.join(sanitize_id(id));
    crate::sys::reveal(&dir)
}

pub fn pick_folder() -> Result<Option<String>, String> {
    crate::sys::pick_folder("スキルのフォルダ")
}

pub fn doc(id: &str, rel: &str) -> Result<SkillDocBody, String> {
    let skill = list()?
        .into_iter()
        .find(|s| s.id == id)
        .ok_or_else(|| "スキルがない".to_string())?;
    let rel = rel.trim_start_matches('/');
    let (kind, text, title) = if rel.is_empty() || rel.eq_ignore_ascii_case("SKILL.md") {
        (
            "md".to_string(),
            format!("# {}\n\n{}", skill.name, skill.body),
            skill.name.clone(),
        )
    } else {
        let path = PathBuf::from(&skill.path).join(rel);
        if !path.starts_with(&skill.path) {
            return Err("不正なパス".into());
        }
        let text = fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let kind = if rel.ends_with(".html") || rel.ends_with(".htm") {
            "html"
        } else {
            "md"
        };
        (kind.into(), text, format!("{} · {}", skill.name, rel))
    };
    let html = if kind == "html" {
        if text.to_lowercase().contains("<html") {
            text.clone()
        } else {
            wrap_html(&title, &text)
        }
    } else {
        wrap_html(&title, &md_to_html(&text))
    };
    Ok(SkillDocBody {
        kind,
        text,
        title,
        html,
    })
}

fn import_dir(src: &Path, dest_root: &Path) -> Result<(), String> {
    if src.join("SKILL.md").exists() || src.join("skill.md").exists() {
        let id = sanitize_id(
            src.file_name()
                .and_then(|s| s.to_str())
                .unwrap_or("skill"),
        );
        let dest = unique_dir(dest_root, &id);
        return copy_dir(src, &dest);
    }
    let mut nested = false;
    if let Ok(rd) = fs::read_dir(src) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.is_dir() && (p.join("SKILL.md").exists() || p.join("skill.md").exists()) {
                nested = true;
                import_dir(&p, dest_root)?;
            }
        }
    }
    if nested {
        return Ok(());
    }
    let id = sanitize_id(
        src.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("skill"),
    );
    let dest = unique_dir(dest_root, &id);
    copy_dir(src, &dest)
}

fn import_single_file(src: &Path, dest_root: &Path) -> Result<(), String> {
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("skill");
    let id = sanitize_id(stem);
    let dest = unique_dir(dest_root, &id);
    fs::create_dir_all(dest.join("docs")).map_err(|e| e.to_string())?;
    let Some(name) = src.file_name() else {
        return Err("ファイル名がない".into());
    };
    let is_skill_md = src
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.eq_ignore_ascii_case("skill.md"))
        .unwrap_or(false);
    if is_skill_md {
        fs::copy(src, dest.join("SKILL.md")).map_err(|e| e.to_string())?;
        return Ok(());
    }
    if src.extension().and_then(|e| e.to_str()) == Some("md") {
        let text = fs::read_to_string(src).unwrap_or_default();
        if text.starts_with("---") {
            fs::copy(src, dest.join("SKILL.md")).map_err(|e| e.to_string())?;
            return Ok(());
        }
        write_minimal_skill(&dest, stem, &text)?;
        fs::copy(src, dest.join("docs").join(name)).map_err(|e| e.to_string())?;
        return Ok(());
    }
    write_minimal_skill(&dest, stem, "")?;
    fs::copy(src, dest.join("docs").join(name)).map_err(|e| e.to_string())?;
    Ok(())
}

fn group_files(files: Vec<SkillFileIn>) -> Vec<Vec<SkillFileIn>> {
    let mut skill_roots: Vec<String> = Vec::new();
    for f in &files {
        let rel = f.rel.replace('\\', "/").trim_start_matches('/').to_string();
        if rel.to_lowercase().ends_with("skill.md") {
            let root = Path::new(&rel)
                .parent()
                .and_then(|p| p.to_str())
                .unwrap_or("")
                .to_string();
            skill_roots.push(root);
        }
    }
    if skill_roots.is_empty() {
        let mut by: BTreeMap<String, Vec<SkillFileIn>> = BTreeMap::new();
        for f in files {
            let rel = f.rel.replace('\\', "/").trim_start_matches('/').to_string();
            let key = if rel.contains('/') {
                rel.split('/').next().unwrap_or("skill").to_string()
            } else {
                format!("__file__{rel}")
            };
            by.entry(key).or_default().push(SkillFileIn { rel, text: f.text });
        }
        return by.into_values().collect();
    }
    let mut groups: Vec<Vec<SkillFileIn>> = Vec::new();
    let mut used = vec![false; files.len()];
    for root in &skill_roots {
        let prefix = if root.is_empty() {
            String::new()
        } else {
            format!("{root}/")
        };
        let mut g = Vec::new();
        for (i, f) in files.iter().enumerate() {
            if used[i] {
                continue;
            }
            let rel = f.rel.replace('\\', "/").trim_start_matches('/').to_string();
            let matches = if prefix.is_empty() {
                !rel.contains('/') || rel.eq_ignore_ascii_case("skill.md")
            } else {
                rel.starts_with(&prefix)
            };
            if matches {
                used[i] = true;
                let stripped = if prefix.is_empty() {
                    rel
                } else {
                    rel[prefix.len()..].to_string()
                };
                g.push(SkillFileIn {
                    rel: stripped,
                    text: f.text.clone(),
                });
            }
        }
        if !g.is_empty() {
            groups.push(g);
        }
    }
    for (i, f) in files.into_iter().enumerate() {
        if used[i] {
            continue;
        }
        let rel = f.rel.replace('\\', "/").trim_start_matches('/').to_string();
        groups.push(vec![SkillFileIn { rel, text: f.text }]);
    }
    groups
}

fn write_group(dest_root: &Path, files: Vec<SkillFileIn>) -> Result<(), String> {
    if files.is_empty() {
        return Ok(());
    }
    let skill_file = files.iter().find(|f| f.rel.to_lowercase().ends_with("skill.md"));
    let id_src = skill_file
        .and_then(|f| {
            Path::new(&f.rel)
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|s| s.to_str())
        })
        .or_else(|| {
            files.first().and_then(|f| {
                Path::new(&f.rel).file_stem().and_then(|s| s.to_str())
            })
        })
        .unwrap_or("skill");
    let id = sanitize_id(id_src);
    let dest = unique_dir(dest_root, &id);
    fs::create_dir_all(&dest).map_err(|e| e.to_string())?;
    let mut wrote_skill = false;
    for f in &files {
        let rel = f.rel.replace('\\', "/").trim_start_matches('/').to_string();
        let target = if rel.to_lowercase().ends_with("skill.md") {
            wrote_skill = true;
            dest.join("SKILL.md")
        } else {
            dest.join(&rel)
        };
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        fs::write(target, &f.text).map_err(|e| e.to_string())?;
    }
    if !wrote_skill {
        write_minimal_skill(&dest, &id, "")?;
    }
    Ok(())
}

fn read_skill(dir: &Path) -> Option<Skill> {
    let md = dir.join("SKILL.md");
    let raw = if md.exists() {
        fs::read_to_string(&md).ok()?
    } else {
        String::new()
    };
    let fm = parse_frontmatter(&raw);
    let id = dir.file_name()?.to_str()?.to_string();
    let mut docs = Vec::new();
    collect_docs(dir, dir, &mut docs);
    Some(Skill {
        id: id.clone(),
        name: fm.name.unwrap_or(id.clone()),
        description: fm.description.unwrap_or_else(|| first_line(&fm.body)),
        enabled: fm.enabled,
        body: fm.body,
        docs,
        path: dir.to_string_lossy().into(),
    })
}

fn collect_docs(root: &Path, dir: &Path, out: &mut Vec<SkillDoc>) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            collect_docs(root, &p, out);
            continue;
        }
        let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let rel = p.strip_prefix(root).unwrap_or(&p).to_string_lossy().replace('\\', "/");
        if rel.eq_ignore_ascii_case("SKILL.md") {
            continue;
        }
        let kind = match ext {
            "md" => "md",
            "html" | "htm" => "html",
            _ => continue,
        };
        out.push(SkillDoc {
            rel,
            kind: kind.into(),
        });
    }
}

struct Front {
    name: Option<String>,
    description: Option<String>,
    enabled: bool,
    body: String,
}

fn parse_frontmatter(raw: &str) -> Front {
    let mut enabled = true;
    if !raw.starts_with("---") {
        return Front {
            name: None,
            description: None,
            enabled,
            body: raw.to_string(),
        };
    }
    let Some(end) = raw[3..].find("\n---") else {
        return Front {
            name: None,
            description: None,
            enabled,
            body: raw.to_string(),
        };
    };
    let fm = raw[3..3 + end].trim();
    let body = raw[3 + end + 4..].trim_start_matches('\n').to_string();
    let mut name = None;
    let mut description = None;
    for line in fm.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue;
        };
        let v = v.trim().trim_matches('"').trim_matches('\'');
        match k.trim() {
            "name" => name = Some(v.to_string()),
            "description" => description = Some(v.to_string()),
            "enabled" => enabled = v != "false" && v != "0",
            _ => {}
        }
    }
    Front {
        name,
        description,
        enabled,
        body,
    }
}

fn set_frontmatter_enabled(raw: &str, enabled: bool) -> String {
    let flag = if enabled { "true" } else { "false" };
    if raw.starts_with("---") {
        if let Some(end) = raw[3..].find("\n---") {
            let mut fm = raw[3..3 + end].to_string();
            if fm.contains("enabled:") {
                let rebuilt: String = fm
                    .lines()
                    .map(|l| {
                        if l.trim_start().starts_with("enabled:") {
                            format!("enabled: {flag}")
                        } else {
                            l.to_string()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                fm = rebuilt;
            } else {
                fm = format!("{fm}\nenabled: {flag}");
            }
            return format!("---{fm}\n---{}", &raw[3 + end + 4..]);
        }
    }
    format!("---\nenabled: {flag}\n---\n{raw}")
}

fn first_line(s: &str) -> String {
    s.lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())
        .unwrap_or("")
        .to_string()
}

fn sanitize_id(s: &str) -> String {
    let mut out = String::new();
    for c in s.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('-') && !out.is_empty() {
            out.push('-');
        }
    }
    let out = out.trim_matches('-').chars().take(48).collect::<String>();
    if out.is_empty() { "skill".into() } else { out }
}

fn unique_dir(root: &Path, id: &str) -> PathBuf {
    let p = root.join(id);
    if !p.exists() {
        return p;
    }
    let mut n = 2;
    loop {
        let c = root.join(format!("{id}-{n}"));
        if !c.exists() {
            return c;
        }
        n += 1;
    }
}

fn is_doc(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()).map(|s| s.to_ascii_lowercase()).as_deref(),
        Some("md" | "html" | "htm")
    )
}

fn copy_dir(src: &Path, dest: &Path) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    for ent in fs::read_dir(src).map_err(|e| e.to_string())? {
        let ent = ent.map_err(|e| e.to_string())?;
        let from = ent.path();
        let to = dest.join(ent.file_name());
        if from.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            fs::copy(&from, &to).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

fn write_minimal_skill(dest: &Path, name: &str, extra: &str) -> Result<(), String> {
    fs::create_dir_all(dest).map_err(|e| e.to_string())?;
    let body = if extra.is_empty() {
        format!("---\nname: {name}\ndescription: \n---\n")
    } else {
        format!("---\nname: {name}\ndescription: \n---\n\n{extra}\n")
    };
    fs::write(dest.join("SKILL.md"), body).map_err(|e| e.to_string())
}

fn wrap_html(title: &str, inner: &str) -> String {
    format!(
        r#"<!doctype html><html lang="ja"><head><meta charset="utf-8"><meta name="color-scheme" content="light dark"><title>{}</title>
<style>
:root{{color-scheme:light dark;--bg:#F9F9F7;--card:#FFFFFF;--log:#F3F3EF;--fg:#1D1F23;--muted:#4C5058;--line:#DCDCD6;--accent:#2B5B96}}
@media (prefers-color-scheme:dark){{:root{{--bg:#1B1C20;--card:#212328;--log:#131417;--fg:#E8EAEE;--muted:#B6BAC4;--line:#2F323A;--accent:#7FA8DC}}}}
html,body{{margin:0;background:var(--bg);color:var(--fg)}}
body{{font:15px/1.65 "Hiragino Sans","Yu Gothic UI",sans-serif;padding:28px 32px 48px;max-width:54rem}}
h1,h2,h3{{font-weight:700;letter-spacing:-.02em}}
h1{{font-size:1.4rem;margin:0 0 1rem}}
h2{{font-size:1.12rem;margin:1.6rem 0 .6rem}}
a{{color:var(--accent)}}
code{{font-family:ui-monospace,SFMono-Regular,monospace;font-size:.86em;background:var(--log);border:1px solid var(--line);padding:.1em .35em;border-radius:3px}}
pre{{background:var(--card);border:1px solid var(--line);padding:12px 14px;border-radius:8px;overflow:auto}}
pre code{{background:none;border:0;padding:0}}
hr{{border:0;border-top:1px solid var(--line);margin:1.4rem 0}}
blockquote{{margin:.8rem 0;padding:.25rem 0 .25rem .95rem;border-left:2px solid var(--accent);color:var(--muted)}}
</style></head><body>{}</body></html>"#,
        html_esc(title),
        inner
    )
}

fn html_esc(s: &str) -> String {
    s.replace('&', concat!("&", "amp;"))
        .replace('<', concat!("&", "lt;"))
        .replace('>', concat!("&", "gt;"))
        .replace('"', concat!("&", "quot;"))
}

fn md_to_html(src: &str) -> String {
    let mut out = String::new();
    let mut in_code = false;
    let mut code = String::new();
    let mut list: Option<&str> = None;
    let close_list = |list: &mut Option<&str>, out: &mut String| {
        if let Some(t) = list.take() {
            out.push_str(if t == "ul" { "</ul>" } else { "</ol>" });
        }
    };
    for line in src.replace("\r\n", "\n").lines() {
        if in_code {
            if line.starts_with("```") {
                out.push_str(&format!("<pre><code>{}</code></pre>", html_esc(&code)));
                code.clear();
                in_code = false;
            } else {
                if !code.is_empty() {
                    code.push('\n');
                }
                code.push_str(line);
            }
            continue;
        }
        if line.starts_with("```") {
            close_list(&mut list, &mut out);
            in_code = true;
            continue;
        }
        if line.trim().chars().all(|c| c == '-') && line.trim().len() >= 3 {
            close_list(&mut list, &mut out);
            out.push_str("<hr />");
            continue;
        }
        if let Some(rest) = line.strip_prefix("# ") {
            close_list(&mut list, &mut out);
            out.push_str(&format!("<h1>{}</h1>", md_inline(rest)));
            continue;
        }
        if let Some(rest) = line.strip_prefix("## ") {
            close_list(&mut list, &mut out);
            out.push_str(&format!("<h2>{}</h2>", md_inline(rest)));
            continue;
        }
        if let Some(rest) = line.strip_prefix("### ") {
            close_list(&mut list, &mut out);
            out.push_str(&format!("<h3>{}</h3>", md_inline(rest)));
            continue;
        }
        if let Some(rest) = line.strip_prefix("- ").or_else(|| line.strip_prefix("* ")) {
            if list != Some("ul") {
                close_list(&mut list, &mut out);
                out.push_str("<ul>");
                list = Some("ul");
            }
            out.push_str(&format!("<li>{}</li>", md_inline(rest)));
            continue;
        }
        if line.is_empty() {
            close_list(&mut list, &mut out);
            continue;
        }
        close_list(&mut list, &mut out);
        out.push_str(&format!("<p>{}</p>", md_inline(line)));
    }
    close_list(&mut list, &mut out);
    if in_code {
        out.push_str(&format!("<pre><code>{}</code></pre>", html_esc(&code)));
    }
    out
}

fn md_inline(s: &str) -> String {
    let mut t = html_esc(s);
    t = replace_wrap(&t, "`", "<code>", "</code>");
    t = replace_wrap(&t, "**", "<strong>", "</strong>");
    t
}

fn replace_wrap(s: &str, delim: &str, open: &str, close: &str) -> String {
    let parts: Vec<&str> = s.split(delim).collect();
    if parts.len() < 3 {
        return s.to_string();
    }
    let mut out = String::new();
    for (i, p) in parts.iter().enumerate() {
        if i > 0 {
            if i % 2 == 1 {
                out.push_str(open);
            } else {
                out.push_str(close);
            }
        }
        out.push_str(p);
    }
    out
}

fn seed_guide(dir: &Path) -> Result<(), String> {
    let g = dir.join("hisyocode-guide");
    fs::create_dir_all(g.join("docs")).map_err(|e| e.to_string())?;
    let skill = g.join("SKILL.md");
    fs::write(
        &skill,
        include_str!("../secretary-agent/skills/guide/SKILL.md"),
    )
    .map_err(|e| e.to_string())?;
    let _ = fs::remove_file(g.join("docs/使い方.md"));
    fs::write(
        g.join("docs/usage.md"),
        include_str!("../secretary-agent/skills/guide/docs/usage.md"),
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn seed_bug(dir: &Path) -> Result<(), String> {
    let g = dir.join("hisyocode-bug");
    fs::create_dir_all(&g).map_err(|e| e.to_string())?;
    fs::write(
        g.join("SKILL.md"),
        include_str!("../secretary-agent/skills/bug/SKILL.md"),
    )
    .map_err(|e| e.to_string())?;
    Ok(())
}

fn seed_if_empty(dir: &Path) -> Result<(), String> {
    let fleet = dir.join("fleet-glance");
    if !fleet.join("SKILL.md").exists() {
        fs::create_dir_all(fleet.join("docs")).map_err(|e| e.to_string())?;
        fs::write(
            fleet.join("SKILL.md"),
            "---\nname: 一覧の答え方\ndescription: エージェントの状態を聞かれたとき、待ちを先に言う\n---\n\n待ちがいるときは名前と最後の一文を先に出す。実行中はタスク名だけ。聞かれていない件数は言わない。\n",
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            fleet.join("docs/overview.md"),
            "# これは見本\n\n秘書に渡す手順の例。\n\n1. 左でこのスキルを選ぶ\n2. 「秘書に渡す」が ON か確認する\n3. 右下の秘書に「エージェントどう？」と聞く\n\n待ちのエージェントを先に答える手順。不要なら OFF にするか削除。\n",
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            fleet.join("docs/board.md"),
            "# 一覧\n\n左がセッション。色は状態。行をクリックするとログと会話。\n\n- 実行中: 今動いている\n- 待ち: 入力待ち。先に見る\n- 監視: 結果や変化を待っているだけ\n- 待機: 起動したまま止まっている\n- 完了: 終わった\n- エラー: 落ちた\n",
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            fleet.join("docs/colors.html"),
            r#"<!doctype html><html lang="ja"><head><meta charset="utf-8"><meta name="color-scheme" content="light dark"><title>状態の色</title>
<style>
:root{color-scheme:light dark;--bg:#F9F9F7;--fg:#1D1F23;--line:#DCDCD6;--run:#1E694C;--wait:#205C7D;--watch:#7D5010;--idle:#545861;--done:#335484;--err:#AB3039}
@media (prefers-color-scheme:dark){:root{--bg:#1B1C20;--fg:#E8EAEE;--line:#2F323A;--run:#74C99E;--wait:#82BEDC;--watch:#DFB76D;--idle:#A4A9B5;--done:#9EB5DA;--err:#EA8A8A}}
html,body{margin:0;background:var(--bg);color:var(--fg)}
body{font:15px/1.6 "Hiragino Sans","Yu Gothic UI",sans-serif;padding:28px 32px 48px}
h1{font-size:1.4rem;margin:0 0 1rem;font-weight:700}
table{border-collapse:collapse;width:100%}
th,td{border-bottom:1px solid var(--line);padding:.55rem .4rem;text-align:left}
.d{display:inline-block;width:.7em;height:.7em;border-radius:99px;margin-right:.5em;vertical-align:middle}
</style></head><body>
<h1>状態の色</h1>
<table>
<tr><th>状態</th><th>意味</th></tr>
<tr><td><span class="d" style="background:var(--run)"></span>実行中</td><td>今動いている</td></tr>
<tr><td><span class="d" style="background:var(--wait)"></span>待ち</td><td>入力待ち。先に見る</td></tr>
<tr><td><span class="d" style="background:var(--watch)"></span>監視</td><td>結果や変化を待っているだけ</td></tr>
<tr><td><span class="d" style="background:var(--idle)"></span>待機</td><td>起動したまま止まっている</td></tr>
<tr><td><span class="d" style="background:var(--done)"></span>完了</td><td>終わった</td></tr>
<tr><td><span class="d" style="background:var(--err)"></span>エラー</td><td>落ちた</td></tr>
</table>
</body></html>"#,
        )
        .map_err(|e| e.to_string())?;
    } else {
        let _ = fs::remove_file(fleet.join("docs/これは何.md"));
        if !fleet.join("docs/overview.md").exists() {
            let _ = fs::create_dir_all(fleet.join("docs"));
            let _ = fs::write(
                fleet.join("docs/overview.md"),
                "# これは見本\n\n秘書に渡す手順の例。ON にして右下の秘書に「エージェントどう？」と聞いてみる。\n",
            );
        }
    }
    let howto = dir.join("how-to");
    if !howto.join("SKILL.md").exists() {
        fs::create_dir_all(howto.join("docs")).map_err(|e| e.to_string())?;
        fs::write(
            howto.join("SKILL.md"),
            "---\nname: スキルの作り方\ndescription: 自分の手順書を足すときの見本\n---\n\nスキルの作り方を聞かれたら、フォルダに SKILL.md を置いて画面にドロップする、と短く案内する。docs は人が読む。秘書が読むのは SKILL.md だけ。\n",
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            howto.join("docs/guide.md"),
            "# 自分のスキルを足す\n\n1. フォルダを作る\n2. 中に SKILL.md を書く\n3. スキル画面にドロップする\n4. ON にして秘書に話しかけて試す\n\nSKILL.md の例:\n\n```\n---\nname: レビュー\ndescription: コードを見る順番\n---\n\n大きい差分から見る。テストが落ちていたら先にそれを言う。\n```\n\n人が読む説明を足すなら docs/ に .md か .html を置く。\n",
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            howto.join("docs/format.html"),
            r#"<!doctype html><html lang="ja"><head><meta charset="utf-8"><meta name="color-scheme" content="light dark"><title>フォルダの中身</title>
<style>
:root{color-scheme:light dark;--bg:#F9F9F7;--card:#FFFFFF;--log:#F3F3EF;--fg:#1D1F23;--muted:#4C5058;--line:#DCDCD6}
@media (prefers-color-scheme:dark){:root{--bg:#1B1C20;--card:#212328;--log:#131417;--fg:#E8EAEE;--muted:#B6BAC4;--line:#2F323A}}
html,body{margin:0;background:var(--bg);color:var(--fg)}
body{font:15px/1.6 "Hiragino Sans","Yu Gothic UI",sans-serif;padding:28px 32px 48px}
h1{font-size:1.4rem;margin:0 0 1rem;font-weight:700}
p{color:var(--muted)}
code{font-family:ui-monospace,SFMono-Regular,monospace;font-size:.86em;background:var(--log);border:1px solid var(--line);padding:.1em .35em;border-radius:3px}
pre{background:var(--card);border:1px solid var(--line);padding:12px 14px;border-radius:8px;overflow:auto}
pre code{background:none;border:0;padding:0}
</style></head><body>
<h1>フォルダの中身</h1>
<p>このフォルダをスキル画面にドロップすると追加できる。</p>
<pre><code>my-skill/
  SKILL.md
  docs/notes.md
  docs/diagram.html</code></pre>
<p><code>SKILL.md</code> が秘書への手順。<code>docs</code> は人がこの画面で読む説明。</p>
</body></html>"#,
        )
        .map_err(|e| e.to_string())?;
    }
    let voice = dir.join("voice-talk");
    if !voice.join("SKILL.md").exists() {
        fs::create_dir_all(voice.join("docs")).map_err(|e| e.to_string())?;
        fs::write(
            voice.join("SKILL.md"),
            "---\nname: 会話\ndescription: 声で話すときの返事の型。口で言う文と作業を分ける\n---\n\nユーザーが声で話しているときは、画面に出す文と口に出す文を分ける。\n\n口に出す文は <say>ここ</say>。40 字以内。ですます調。箇条書き・記号・英語のタグは入れない。数字は日本語で読む。\n\n作業が必要なら <do>コマンド</do> を別に付ける。口では作業の結果だけ言う。\n\nコマンド:\n- send:エージェント ID:本文 … そのエージェントに送る\n- permit:エージェント ID:allow または deny … 承認・拒否\n- whip:エージェント ID … やれと送る\n\nエージェントの状態を聞かれたら待ちを先に言う。分からないエージェント ID は作らない。\n",
        )
        .map_err(|e| e.to_string())?;
        fs::write(
            voice.join("docs/usage.md"),
            "# 会話モード\n\n秘書画面か右下のマイクを押す。話し終えて止めると文字になる。返事は macOS が読み上げる。\n\nもう一度押すと終わる。\n",
        )
        .map_err(|e| e.to_string())?;
    }
    Ok(())
}
