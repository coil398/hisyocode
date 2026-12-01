//! ~/.hisyocode の使用量と、安全に再生成・削除できるデータの整理。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DAY_MS: u64 = 86_400_000;
const LOG_DAYS: u64 = 14;
const ORPHAN_DAYS: u64 = 14;
const ARCHIVE_DAYS: u64 = 90;
const TEMP_DAYS: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    Events,
    Attachments,
    Caches,
    Logs,
    Terminals,
    Archived,
    Other,
}

impl Category {
    pub fn label(self) -> &'static str {
        match self {
            Self::Events => "会話の記録",
            Self::Attachments => "添付",
            Self::Caches => "キャッシュ",
            Self::Logs => "ログ",
            Self::Terminals => "端末の保存",
            Self::Archived => "アーカイブ済みスレッド",
            Self::Other => "その他",
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Usage {
    pub bytes: u64,
    pub files: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Inventory {
    pub categories: BTreeMap<Category, Usage>,
    pub total: Usage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupItem {
    pub label: String,
    pub bytes: u64,
    path: PathBuf,
    root: PathBuf,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupPlan {
    pub items: Vec<CleanupItem>,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CleanupResult {
    pub bytes: u64,
    pub files: u64,
}

fn root(home: &Path) -> PathBuf {
    home.join(".hisyocode")
}

fn data_roots(home: &Path) -> Vec<(PathBuf, String)> {
    let mut roots = vec![(home.to_owned(), "この PC".to_owned())];
    // Test homes must not expand into the real Windows or WSL profiles.
    let isolated_test_home = home.ancestors().any(|path| {
        path.file_name()
            .is_some_and(|name| name.to_string_lossy().starts_with("hisyocode-test-"))
    });
    if home != crate::sys::home_dir() || isolated_test_home {
        return roots;
    }
    #[cfg(target_os = "linux")]
    if std::env::var_os("WSL_INTEROP").is_some() {
        if let Some(path) = windows_profile_home() {
            roots.push((path, "Windows".into()));
        }
    }
    #[cfg(windows)]
    for (distro, path) in wsl_homes() {
        roots.push((path, format!("WSL {distro}")));
    }
    roots.retain(|(path, _)| path == home || root(path).is_dir());
    roots
}

#[cfg(target_os = "linux")]
fn windows_profile_home() -> Option<PathBuf> {
    let output = crate::sys::cmd("cmd.exe")
        .args(["/d", "/c", "echo %USERPROFILE%"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let profile = String::from_utf8_lossy(&output.stdout)
        .trim()
        .replace('\\', "/");
    let (drive, rest) = profile.split_once(":/")?;
    let path = PathBuf::from(format!("/mnt/{}/{}", drive.to_ascii_lowercase(), rest));
    root(&path).is_dir().then_some(path)
}

#[cfg(windows)]
fn wsl_homes() -> Vec<(String, PathBuf)> {
    let Ok(output) = crate::sys::cmd("wsl.exe")
        .args(["--list", "--quiet"])
        .output()
    else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let bytes = &output.stdout;
    let names = if bytes.starts_with(&[0xFF, 0xFE]) {
        String::from_utf16_lossy(
            &bytes[2..]
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect::<Vec<_>>(),
        )
    } else {
        String::from_utf8_lossy(bytes).into_owned()
    };
    names
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.starts_with("docker-desktop"))
        .filter_map(|name| {
            let output = crate::sys::cmd("wsl.exe")
                .args(["-d", name, "--exec", "sh", "-lc", "printf %s \"$HOME\""])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let user_home = String::from_utf8_lossy(&output.stdout)
                .trim()
                .replace('/', "\\");
            let share = PathBuf::from(format!("\\\\wsl.localhost\\{name}{user_home}\\.hisyocode"));
            share.is_dir().then(|| {
                (
                    name.to_owned(),
                    PathBuf::from(format!("\\\\wsl.localhost\\{name}{user_home}")),
                )
            })
        })
        .collect()
}

fn walk_files(path: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_files(&path, out);
        } else if meta.is_file() {
            out.push(path);
        }
    }
}

fn webview_cache_path(path: &Path, base: &Path) -> bool {
    let Ok(relative) = path.strip_prefix(base) else {
        return false;
    };
    let mut components = relative
        .components()
        .map(|part| part.as_os_str().to_string_lossy().to_ascii_lowercase());
    if components.next().as_deref() != Some("webview") {
        return false;
    }
    components.any(|name| {
        matches!(
            name.as_str(),
            "cache"
                | "code cache"
                | "gpucache"
                | "dawngraphitecache"
                | "dawnwebgpucache"
                | "shadercache"
                | "gpupersistentcache"
                | "component_crx_cache"
                | "extensions_crx_cache"
        )
    })
}

fn category(path: &Path, base: &Path, archived_events: &BTreeSet<PathBuf>) -> Category {
    let rel = path.strip_prefix(base).unwrap_or(path);
    let text = rel.to_string_lossy().replace('\\', "/");
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    if archived_events.contains(path) {
        Category::Archived
    } else if text.starts_with("events/") {
        Category::Events
    } else if text.starts_with("attachments/") {
        Category::Attachments
    } else if text.starts_with("terminals/")
        || matches!(
            name.as_ref(),
            "project-terminals.json" | "terminal-prefs.json"
        )
    {
        Category::Terminals
    } else if text.starts_with("debug/")
        || name.starts_with("audit.") && name.ends_with(".jsonl")
        || matches!(
            name.as_ref(),
            "audit.jsonl" | "send-err" | "sends.jsonl" | "send-results.json"
        )
    {
        Category::Logs
    } else if matches!(name.as_ref(), "list-cache.json" | "models-cache.json")
        || webview_cache_path(path, base)
        || text.starts_with("cache/")
    {
        Category::Caches
    } else {
        Category::Other
    }
}

fn placement_map(home: &Path) -> (BTreeMap<String, u64>, BTreeMap<String, u64>) {
    let Ok(store) = crate::threads::MetaStore::load(home) else {
        return (BTreeMap::new(), BTreeMap::new());
    };
    let mut archived = BTreeMap::new();
    let mut deleted = BTreeMap::new();
    for (key, meta) in store.threads {
        match meta.placement {
            crate::threads::Placement::Archived { at } => {
                archived.insert(key.0, at);
            }
            crate::threads::Placement::Deleted { at } => {
                deleted.insert(key.0, at);
            }
            _ => {}
        }
    }
    (archived, deleted)
}

fn event_key(path: &Path, root: &Path) -> Option<String> {
    let relative = path.strip_prefix(root.join("events")).ok()?;
    let mut id = relative.to_path_buf();
    id.set_extension("");
    Some(id.to_string_lossy().replace('\\', "/"))
}

fn archived_paths(home: &Path, archived: &BTreeMap<String, u64>) -> BTreeSet<PathBuf> {
    let mut files = Vec::new();
    walk_files(&root(home).join("events"), &mut files);
    files
        .into_iter()
        .filter(|path| {
            let Some(id) = event_key(path, &root(home)) else {
                return false;
            };
            archived
                .iter()
                .any(|(key, _)| key.ends_with(&format!("/{id}")) || key == &id)
        })
        .collect()
}

fn inventory_one(home: &Path) -> Inventory {
    let (archived, _) = placement_map(home);
    let archived = archived_paths(home, &archived);
    let mut files = Vec::new();
    walk_files(&root(home), &mut files);
    let mut inventory = Inventory::default();
    for file in files {
        let bytes = fs::symlink_metadata(&file)
            .map(|meta| meta.len())
            .unwrap_or(0);
        let row = inventory
            .categories
            .entry(category(&file, &root(home), &archived))
            .or_default();
        row.bytes = row.bytes.saturating_add(bytes);
        row.files += 1;
        inventory.total.bytes = inventory.total.bytes.saturating_add(bytes);
        inventory.total.files += 1;
    }
    inventory
}

pub fn inventory(home: &Path) -> Inventory {
    let mut total = Inventory::default();
    for (home, _) in data_roots(home) {
        let inventory = inventory_one(&home);
        for (category, usage) in inventory.categories {
            let row = total.categories.entry(category).or_default();
            row.bytes = row.bytes.saturating_add(usage.bytes);
            row.files += usage.files;
        }
        total.total.bytes = total.total.bytes.saturating_add(inventory.total.bytes);
        total.total.files += inventory.total.files;
    }
    total
}

fn modified_ms(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
}

fn contains_path(
    value: &serde_json::Value,
    attachment_root: &Path,
    refs: &mut BTreeSet<PathBuf>,
    unknown: &mut bool,
) {
    match value {
        serde_json::Value::String(text) => {
            let path = Path::new(text);
            if path.is_absolute() && path.starts_with(attachment_root) {
                refs.insert(path.to_path_buf());
            } else if text
                .to_ascii_lowercase()
                .contains(".hisyocode/attachments/")
                || text
                    .to_ascii_lowercase()
                    .contains(".hisyocode\\attachments\\")
            {
                *unknown = true;
            }
        }
        serde_json::Value::Array(values) => values
            .iter()
            .for_each(|v| contains_path(v, attachment_root, refs, unknown)),
        serde_json::Value::Object(values) => values
            .values()
            .for_each(|v| contains_path(v, attachment_root, refs, unknown)),
        _ => {}
    }
}

fn matches_thread_key(key: &str, id: &str) -> bool {
    key.ends_with(&format!("/{id}")) || key == id
}

fn attachment_refs(
    home: &Path,
    deleted: &BTreeMap<String, u64>,
    archived: &BTreeMap<String, u64>,
    old_cutoff: u64,
) -> (BTreeSet<PathBuf>, bool) {
    let mut refs = BTreeSet::new();
    let mut unknown = false;
    let mut files = Vec::new();
    let event_root = root(home).join("events");
    walk_files(&event_root, &mut files);
    let attachment_root = root(home).join("attachments");
    for path in files {
        let id = event_key(&path, &root(home)).unwrap_or_default();
        let removed = deleted
            .iter()
            .any(|(key, at)| *at <= old_cutoff && matches_thread_key(key, &id));
        let old_archive = archived
            .iter()
            .any(|(key, at)| *at <= old_cutoff && matches_thread_key(key, &id));
        if removed || old_archive {
            continue;
        }
        let Ok(body) = fs::read_to_string(path) else {
            continue;
        };
        for line in body.lines() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
                contains_path(&value, &attachment_root, &mut refs, &mut unknown);
            }
        }
    }
    (refs, unknown)
}

fn archived_attachment_refs(
    home: &Path,
    archived: &BTreeMap<String, u64>,
    archived_cutoff: u64,
) -> (BTreeSet<PathBuf>, bool) {
    let mut refs = BTreeSet::new();
    let mut unknown = false;
    let mut files = Vec::new();
    let base = root(home);
    walk_files(&base.join("events"), &mut files);
    let attachment_root = base.join("attachments");
    for event in files {
        let Some(id) = event_key(&event, &base) else {
            continue;
        };
        let is_old_archive = archived
            .iter()
            .any(|(key, at)| *at <= archived_cutoff && matches_thread_key(key, &id));
        if !is_old_archive {
            continue;
        }
        let Ok(body) = fs::read_to_string(event) else {
            continue;
        };
        for line in body.lines() {
            if let Ok(value) = serde_json::from_str::<serde_json::Value>(line) {
                contains_path(&value, &attachment_root, &mut refs, &mut unknown);
            }
        }
    }
    (refs, unknown)
}

fn candidate(plan: &mut CleanupPlan, base: &Path, path: PathBuf, label: &str) {
    let Ok(relative) = path.strip_prefix(base) else {
        return;
    };
    let Ok(meta) = fs::symlink_metadata(&path) else {
        return;
    };
    if !meta.is_file() || meta.file_type().is_symlink() {
        return;
    }
    let bytes = meta.len();
    plan.bytes = plan.bytes.saturating_add(bytes);
    let relative = relative.to_string_lossy();
    let label = if label.is_empty() {
        relative.into_owned()
    } else {
        format!("{label} · {relative}")
    };
    plan.items.push(CleanupItem {
        label,
        bytes,
        path,
        root: base.to_owned(),
    });
}

fn cleanup_plan_one(home: &Path, label: &str, now_ms: u64) -> CleanupPlan {
    let base = root(home);
    let mut plan = CleanupPlan::default();
    let cutoff = |days: u64| now_ms.saturating_sub(days * DAY_MS);
    for name in ["list-cache.json", "models-cache.json"] {
        candidate(&mut plan, &base, base.join(name), label);
    }

    let mut all = Vec::new();
    walk_files(&base, &mut all);
    let (archived, deleted) = placement_map(home);
    let archived_cutoff = cutoff(ARCHIVE_DAYS);
    let deleted_cutoff = cutoff(ARCHIVE_DAYS);
    for path in &all {
        let relative = path
            .strip_prefix(&base)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let modified = modified_ms(path).unwrap_or(now_ms);
        if webview_cache_path(path, &base) {
            candidate(&mut plan, &base, path.clone(), label);
        } else if (relative.starts_with("debug/")
            || name.starts_with("audit.") && name.ends_with(".jsonl")
            || matches!(
                name.as_ref(),
                "audit.jsonl" | "send-err" | "sends.jsonl" | "send-results.json"
            ))
            && modified < cutoff(LOG_DAYS)
        {
            candidate(&mut plan, &base, path.clone(), label);
        } else if relative.starts_with("events/")
            && modified < deleted_cutoff
            && event_key(path, &base).is_some_and(|id| {
                deleted
                    .iter()
                    .any(|(key, at)| *at <= deleted_cutoff && matches_thread_key(key, &id))
            })
        {
            candidate(&mut plan, &base, path.clone(), label);
        } else if name.ends_with(".tmp") && modified < cutoff(TEMP_DAYS) {
            candidate(&mut plan, &base, path.clone(), label);
        }
    }

    let (refs, unknown_refs) = attachment_refs(home, &deleted, &archived, deleted_cutoff);
    let (archived_refs, unknown_archived_refs) =
        archived_attachment_refs(home, &archived, archived_cutoff);
    let mut attachments = Vec::new();
    walk_files(&base.join("attachments"), &mut attachments);
    for path in attachments {
        let modified = modified_ms(&path).unwrap_or(now_ms);
        if !unknown_refs
            && !unknown_archived_refs
            && archived_refs.contains(&path)
            && !refs.contains(&path)
        {
            if modified < archived_cutoff
                && fs::metadata(&path).is_ok_and(|meta| meta.len() >= 1024 * 1024)
            {
                candidate(&mut plan, &base, path, label);
            }
        } else if !unknown_refs
            && !unknown_archived_refs
            && !refs.contains(&path)
            && modified < cutoff(ORPHAN_DAYS)
        {
            candidate(&mut plan, &base, path, label);
        }
    }
    plan.items.sort_by(|a, b| a.label.cmp(&b.label));
    plan
}

pub fn cleanup_plan(home: &Path, now_ms: u64) -> CleanupPlan {
    let mut plan = CleanupPlan::default();
    for (home, label) in data_roots(home) {
        let next = cleanup_plan_one(&home, &label, now_ms);
        plan.bytes = plan.bytes.saturating_add(next.bytes);
        plan.items.extend(next.items);
    }
    plan.items.sort_by(|a, b| a.label.cmp(&b.label));
    plan
}

pub fn execute_cleanup(home: &Path, plan: &CleanupPlan) -> CleanupResult {
    let mut result = CleanupResult::default();
    let allowed = data_roots(home)
        .into_iter()
        .map(|(home, _)| root(&home))
        .collect::<BTreeSet<_>>();
    for item in &plan.items {
        if !allowed.contains(&item.root) || !item.path.starts_with(&item.root) {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(&item.path) else {
            continue;
        };
        if !meta.is_file() || meta.file_type().is_symlink() {
            continue;
        }
        if fs::remove_file(&item.path).is_ok() {
            result.bytes = result.bytes.saturating_add(meta.len());
            result.files += 1;
        }
    }
    result
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO)
        .as_millis() as u64
}

pub fn cleanup_due(last_cleanup_ms: Option<u64>, now_ms: u64) -> bool {
    last_cleanup_ms.is_none_or(|last| now_ms.saturating_sub(last) >= DAY_MS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn write(home: &Path, name: &str, bytes: usize, days_old: u64, now: u64) -> PathBuf {
        let path = root(home).join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, vec![b'x'; bytes]).unwrap();
        let time = UNIX_EPOCH + Duration::from_millis(now.saturating_sub(days_old * DAY_MS));
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(time))
            .unwrap();
        path
    }

    #[test]
    fn inventory_categories_sum_to_total() {
        let home = tempdir().unwrap();
        write(home.path(), "events/codex/a.jsonl", 10, 0, DAY_MS * 200);
        write(home.path(), "attachments/a.png", 20, 0, DAY_MS * 200);
        write(home.path(), "debug/a.jsonl", 30, 0, DAY_MS * 200);
        write(home.path(), "terminals/a.json", 40, 0, DAY_MS * 200);
        let inventory = inventory(home.path());
        assert_eq!(inventory.total.bytes, 100);
        assert_eq!(
            inventory
                .categories
                .values()
                .map(|row| row.bytes)
                .sum::<u64>(),
            inventory.total.bytes
        );
        assert_eq!(inventory.categories[&Category::Events].bytes, 10);
        assert_eq!(inventory.categories[&Category::Attachments].bytes, 20);
        assert_eq!(inventory.categories[&Category::Logs].bytes, 30);
        assert_eq!(inventory.categories[&Category::Terminals].bytes, 40);
    }

    #[test]
    fn webview_cache_files_are_pruned_without_touching_profile_data() {
        let home = tempdir().unwrap();
        let now = DAY_MS * 200;
        write(
            home.path(),
            "webview/EBWebView/Default/Cache/data_0",
            10,
            100,
            now,
        );
        write(
            home.path(),
            "webview/EBWebView/Default/IndexedDB/state",
            20,
            100,
            now,
        );
        let inventory = inventory(home.path());
        assert_eq!(inventory.categories[&Category::Caches].bytes, 10);
        assert_eq!(inventory.categories[&Category::Other].bytes, 20);
        let plan = cleanup_plan(home.path(), now);
        assert!(plan.items.iter().any(|item| item
            .label
            .ends_with("webview/EBWebView/Default/Cache/data_0")));
        assert!(!plan.items.iter().any(|item| item
            .label
            .ends_with("webview/EBWebView/Default/IndexedDB/state")));
    }

    #[test]
    fn archived_thread_usage_is_separate_and_large_old_attachments_are_candidates() {
        let home = tempdir().unwrap();
        let now = DAY_MS * 200;
        let archived_at = now - 100 * DAY_MS;
        let event = write(home.path(), "events/archive.jsonl", 1, 100, now);
        let attachment = write(
            home.path(),
            "attachments/archive.bin",
            1024 * 1024 + 1,
            100,
            now,
        );
        fs::write(&event, format!(r#"{{"path":"{}"}}"#, attachment.display())).unwrap();
        let mut store = crate::threads::MetaStore::default();
        store.threads.insert(
            crate::threads::ThreadKey("codex/archive".into()),
            crate::threads::ThreadMeta {
                placement: crate::threads::Placement::Archived { at: archived_at },
                ..Default::default()
            },
        );
        store.save(home.path()).unwrap();
        let inventory = inventory(home.path());
        assert!(inventory.categories[&Category::Archived].bytes > 0);
        let plan = cleanup_plan(home.path(), now);
        assert!(plan
            .items
            .iter()
            .any(|item| item.label.ends_with("attachments/archive.bin")));
        assert!(!plan
            .items
            .iter()
            .any(|item| item.label.ends_with("events/archive.jsonl")));
    }

    #[test]
    fn plan_only_selects_recreatable_or_explicitly_stale_files() {
        let home = tempdir().unwrap();
        let now = DAY_MS * 200;
        write(home.path(), "list-cache.json", 1, 0, now);
        write(home.path(), "config.json", 2, 100, now);
        write(home.path(), "debug/old.jsonl", 3, 20, now);
        write(home.path(), "debug/new.jsonl", 4, 1, now);
        write(home.path(), "attachments/orphan.png", 5, 30, now);
        write(home.path(), "attachments/referenced.png", 6, 30, now);
        write(home.path(), "events/codex/live.jsonl", 7, 0, now);
        write(home.path(), "events/codex/gone.jsonl", 8, 100, now);
        let event = root(home.path()).join("events/codex/live.jsonl");
        fs::write(
            event,
            format!(
                r#"{{"seq":1,"path":"{}"}}"#,
                root(home.path())
                    .join("attachments/referenced.png")
                    .display()
            ),
        )
        .unwrap();
        let mut store = crate::threads::MetaStore::default();
        store.threads.insert(
            crate::threads::ThreadKey("codex/gone".into()),
            crate::threads::ThreadMeta {
                placement: crate::threads::Placement::Deleted {
                    at: now - 100 * DAY_MS,
                },
                ..Default::default()
            },
        );
        store.save(home.path()).unwrap();
        let plan = cleanup_plan(home.path(), now);
        let selected = plan
            .items
            .iter()
            .map(|item| item.label.as_str())
            .collect::<Vec<_>>();
        assert!(selected
            .iter()
            .any(|label| label.ends_with("list-cache.json")));
        assert!(selected
            .iter()
            .any(|label| label.ends_with("debug/old.jsonl")));
        assert!(selected
            .iter()
            .any(|label| label.ends_with("attachments/orphan.png")));
        assert!(selected
            .iter()
            .any(|label| label.ends_with("events/codex/gone.jsonl")));
        assert!(!selected.iter().any(|label| label.ends_with("config.json")));
        assert!(!selected
            .iter()
            .any(|label| label.ends_with("debug/new.jsonl")));
        assert!(!selected
            .iter()
            .any(|label| label.ends_with("attachments/referenced.png")));
        assert!(!selected
            .iter()
            .any(|label| label.ends_with("events/codex/live.jsonl")));
        assert_eq!(
            plan.bytes,
            plan.items.iter().map(|item| item.bytes).sum::<u64>()
        );
    }

    #[test]
    fn unknown_windows_attachment_paths_prevent_orphan_deletion() {
        let home = tempdir().unwrap();
        let now = DAY_MS * 200;
        write(home.path(), "attachments/used.png", 8, 100, now);
        write(home.path(), "events/codex/session.jsonl", 8, 0, now);
        fs::write(
            root(home.path()).join("events/codex/session.jsonl"),
            r#"{"path":"C:\\Users\\me\\.hisyocode\\attachments\\used.png"}"#,
        )
        .unwrap();
        let plan = cleanup_plan(home.path(), now);
        assert!(!plan
            .items
            .iter()
            .any(|item| item.label.ends_with("attachments/used.png")));
    }

    #[test]
    fn automatic_cleanup_waits_a_full_day() {
        assert!(cleanup_due(None, DAY_MS));
        assert!(!cleanup_due(Some(100), 100 + DAY_MS - 1));
        assert!(cleanup_due(Some(100), 100 + DAY_MS));
        assert!(!cleanup_due(Some(200), 100));
    }
}
