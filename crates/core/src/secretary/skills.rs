use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

pub fn root() -> PathBuf {
    crate::secretary::home_dir().join("skills")
}

const MANIFEST: &str = ".bundled-skills.json";
static SYNC: Mutex<()> = Mutex::new(());

const BUNDLED: &[(&str, &str)] = &[
    (
        "hisyocode-bug/SKILL.md",
        include_str!("../../secretary-agent/skills/bug/SKILL.md"),
    ),
    (
        "hisyocode-db/SKILL.md",
        include_str!("../../secretary-agent/skills/db/SKILL.md"),
    ),
    (
        "hisyocode-extend/SKILL.md",
        include_str!("../../secretary-agent/skills/extend/SKILL.md"),
    ),
    (
        "hisyocode-guide/SKILL.md",
        include_str!("../../secretary-agent/skills/guide/SKILL.md"),
    ),
    (
        "hisyocode-guide/docs/usage.md",
        include_str!("../../secretary-agent/skills/guide/docs/usage.md"),
    ),
    (
        "hisyocode-inspect/SKILL.md",
        include_str!("../../secretary-agent/skills/inspect/SKILL.md"),
    ),
    (
        "hisyocode-memory/SKILL.md",
        include_str!("../../secretary-agent/skills/memory/SKILL.md"),
    ),
    (
        "hisyocode-ops/SKILL.md",
        include_str!("../../secretary-agent/skills/ops/SKILL.md"),
    ),
    (
        "hisyocode-voice/SKILL.md",
        include_str!("../../secretary-agent/skills/voice/SKILL.md"),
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
            && existing.as_deref().is_some_and(|raw| !frontmatter_enabled(raw))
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

fn frontmatter_enabled(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("---") else {
        return true;
    };
    let Some(end) = rest.find("\n---") else {
        return true;
    };
    rest[..end]
        .trim()
        .lines()
        .filter_map(|line| line.split_once(':'))
        .filter(|(key, _)| key.trim() == "enabled")
        .last()
        .is_none_or(|(_, value)| {
            let value = value.trim().trim_matches('"').trim_matches('\'');
            value != "false" && value != "0"
        })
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

