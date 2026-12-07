use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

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

const MANIFEST: &str = ".bundled-skills.json";
static SYNC: Mutex<()> = Mutex::new(());

const BUNDLED: &[(&str, &str)] = &[
    (
        "hisyocode-bug/SKILL.md",
        include_str!("../secretary-agent/skills/bug/SKILL.md"),
    ),
    (
        "hisyocode-db/SKILL.md",
        include_str!("../secretary-agent/skills/db/SKILL.md"),
    ),
    (
        "hisyocode-extend/SKILL.md",
        include_str!("../secretary-agent/skills/extend/SKILL.md"),
    ),
    (
        "hisyocode-guide/SKILL.md",
        include_str!("../secretary-agent/skills/guide/SKILL.md"),
    ),
    (
        "hisyocode-guide/docs/usage.md",
        include_str!("../secretary-agent/skills/guide/docs/usage.md"),
    ),
    (
        "hisyocode-inspect/SKILL.md",
        include_str!("../secretary-agent/skills/inspect/SKILL.md"),
    ),
    (
        "hisyocode-memory/SKILL.md",
        include_str!("../secretary-agent/skills/memory/SKILL.md"),
    ),
    (
        "hisyocode-ops/SKILL.md",
        include_str!("../secretary-agent/skills/ops/SKILL.md"),
    ),
    (
        "hisyocode-voice/SKILL.md",
        include_str!("../secretary-agent/skills/voice/SKILL.md"),
    ),
];

// Match the original bytes of samples installed before the manifest existed.
const LEGACY_SAMPLES: &[(&str, &str)] = &[
    (
        "fleet-glance/SKILL.md",
        "6a0d58613ed77d1cc3ef2b2665ed0e167e21a27e98e2e5e12438e9431767e23f",
    ),
    (
        "fleet-glance/SKILL.md",
        "bdb2bbe4091d9f4157490489b3931d654fb5d2b5bcd93c6372d894c445c24418",
    ),
    (
        "fleet-glance/docs/board.md",
        "6736d2727dbcd967380724fe0d20806c7d2d1ba701ae6293cad707946d36db7b",
    ),
    (
        "fleet-glance/docs/board.md",
        "eaa261887fd2415e56d4caed3b57acc9cb56401b402ca1d19d774e152b19c4ac",
    ),
    (
        "fleet-glance/docs/colors.html",
        "4f43400cbd4bec9aad784db86771dd241d001bf7b360498d7d65da2bdbe79b7d",
    ),
    (
        "fleet-glance/docs/colors.html",
        "a87fc3c7973f59382a6a1eae745fec7e6db944e40423b45cd6eaa3f0c9755234",
    ),
    (
        "fleet-glance/docs/overview.md",
        "01d1b52cb20e4cf3eff2918f24728d9ebbacbb52effb21301e979ad4ace46900",
    ),
    (
        "fleet-glance/docs/overview.md",
        "287e640ce81a19a02749f8f3b152952a38f7282397a3fb9161fe48caab35c4fe",
    ),
    (
        "fleet-glance/docs/これは何.md",
        "2a949a775dd5807ea8463b3cd07513174cd9968f35b99d9767315d188b8d9548",
    ),
    (
        "fleet-glance/docs/これは何.md",
        "e077c97bb42af5b7d9ef3be32d823d7b1823140e5e37ed8e10f7fcd2d6547e76",
    ),
    (
        "hisyocode-guide/docs/使い方.md",
        "850f929ca443f7f1e9a7478f66c1ea753203ce469c9c900f4f856021a53a79c4",
    ),
    (
        "how-to/SKILL.md",
        "6610f89778f8c7d4fc1a624046b784f12f882da749d439c88c7e551dbff708f0",
    ),
    (
        "how-to/docs/format.html",
        "1cbe45f97ad73ed02a26efbb39e6d55b2b6bfe2847d0ee7c1f42b9840ed9029b",
    ),
    (
        "how-to/docs/format.html",
        "3e6e8946a78c5b12353174d7fc003e1ee957a48ce94da961bceba9992e6505f1",
    ),
    (
        "how-to/docs/guide.md",
        "2e6f644db4232e7329ddcd3ca59b967ab19336839d4f86d1e67e751059ed7428",
    ),
    (
        "how-to/docs/作り方.md",
        "daa12d726a79efea1754b4cf527ca6dcd2bbe664a14d487a32693c26f27df1f0",
    ),
    (
        "voice-talk/SKILL.md",
        "81404a0a11537808c42f947152a67f21354d02d83cdf59a0fb43a119181ba8d9",
    ),
    (
        "voice-talk/SKILL.md",
        "f889d23796d0069d865bee09c1aed45e772f136226cd6acf533e939d0528160d",
    ),
    (
        "voice-talk/docs/usage.md",
        "f2a290c951f6c74e03233286134431b793cbbd036ea9f2d3846ac4f52dda155f",
    ),
    (
        "voice-talk/docs/使い方.md",
        "69c390e67410651aaee83fc5266d1cc70453f7cd73f9972204db4f47164243fb",
    ),
];

pub fn ensure() -> Result<PathBuf, String> {
    let dir = root();
    if !dir.join(MANIFEST).is_file() {
        sync_bundled()?;
    }
    Ok(dir)
}

pub(crate) fn sync_bundled() -> Result<(), String> {
    let _guard = SYNC.lock().unwrap_or_else(|error| error.into_inner());
    let dir = root();
    fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
    let manifest = dir.join(MANIFEST);
    let previous = match fs::read(&manifest) {
        Ok(raw) => Some(
            serde_json::from_slice::<BTreeSet<String>>(&raw)
                .map_err(|error| format!("{}: {error}", manifest.display()))?,
        ),
        Err(error) if error.kind() == ErrorKind::NotFound => None,
        Err(error) => return Err(error.to_string()),
    };
    let mut installed = BTreeSet::new();
    for &(rel, body) in BUNDLED {
        let Some(path) = managed_path(&dir, rel, true).map_err(|error| error.to_string())? else {
            continue;
        };
        let existing = fs::read_to_string(&path).ok();
        let body = if rel.ends_with("/SKILL.md")
            && existing.as_deref().is_some_and(|raw| !parse_frontmatter(raw).enabled)
        {
            Cow::Owned(set_frontmatter_enabled(body, false))
        } else {
            Cow::Borrowed(body)
        };
        if existing.as_deref() != Some(body.as_ref()) {
            crate::events::save_atomic(path.parent().unwrap(), &path, body.as_bytes())
                .map_err(|error| format!("{}: {error}", path.display()))?;
        }
        installed.insert(rel.to_owned());
    }

    if let Some(previous) = &previous {
        for rel in previous.difference(&installed) {
            if let Some(path) = managed_path(&dir, rel, false).map_err(|error| error.to_string())? {
                fs::remove_file(path).map_err(|error| error.to_string())?;
            }
        }
    } else {
        for &(rel, digest) in LEGACY_SAMPLES {
            let Some(path) = managed_path(&dir, rel, false).map_err(|error| error.to_string())?
            else {
                continue;
            };
            let body = fs::read(&path).map_err(|error| error.to_string())?;
            if format!("{:x}", Sha256::digest(body)) == digest {
                fs::remove_file(path).map_err(|error| error.to_string())?;
            }
        }
    }

    if previous.as_ref() != Some(&installed) {
        let bytes = serde_json::to_vec_pretty(&installed).map_err(|error| error.to_string())?;
        crate::events::save_atomic(&dir, &manifest, &bytes).map_err(str::to_owned)?;
    }
    Ok(())
}

// Only manage regular files below real directories, including when pruning a manifest.
fn managed_path(dir: &Path, rel: &str, create: bool) -> std::io::Result<Option<PathBuf>> {
    let mut path = dir.to_owned();
    let mut parts = Path::new(rel).components().peekable();
    while let Some(part) = parts.next() {
        let Component::Normal(name) = part else {
            return Ok(None);
        };
        path.push(name);
        let file = parts.peek().is_none();
        match fs::symlink_metadata(&path) {
            Ok(meta) if if file { meta.is_file() } else { meta.is_dir() } => {}
            Ok(_) => return Ok(None),
            Err(error) if error.kind() == ErrorKind::NotFound && create => {
                if !file {
                    fs::create_dir_all(&path)?;
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        }
    }
    Ok((path != dir).then_some(path))
}

pub(crate) fn enabled_skill_files() -> Result<Vec<PathBuf>, String> {
    let dir = ensure()?;
    let mut paths = Vec::new();
    for entry in fs::read_dir(dir)
        .map_err(|error| error.to_string())?
        .flatten()
    {
        let path = entry.path().join("SKILL.md");
        if fs::read_to_string(&path).is_ok_and(|raw| parse_frontmatter(&raw).enabled) {
            paths.push(path);
        }
    }
    paths.sort();
    Ok(paths)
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
        let chunk_chars = chunk.chars().count();
        if used + chunk_chars > 4000 {
            break;
        }
        used += chunk_chars;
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
        .ok_or_else(|| "スキルがありません".to_string())?;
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
        return Err("ファイル名がありません".into());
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
    let raw = fs::read_to_string(&md).ok()?.replace("\r\n", "\n");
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

pub(crate) fn set_frontmatter_enabled(raw: &str, enabled: bool) -> String {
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

pub(crate) fn bundle_details(raw: &str) -> (String, bool) {
    if let Some((opening, rest)) = raw.split_once('\n') {
        if opening.trim_end() == "---" {
            let mut offset = 0;
            for line in rest.split_inclusive('\n') {
                if line.trim_end() == "---" {
                    let metadata = &rest[..offset];
                    let hooks = yaml_rust2::YamlLoader::load_from_str(metadata)
                        .is_ok_and(|docs| docs.iter().any(|doc| {
                            doc.as_hash().is_some_and(|map| {
                                map.contains_key(&yaml_rust2::Yaml::String("hooks".into()))
                            })
                        }));
                    return (format!("---\n{metadata}---"), hooks);
                }
                offset += line.len();
            }
        }
    }
    (first_line(raw), false)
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
