//! ~/.hisyocode の使用量と、安全に再生成・削除できるデータの整理。

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const DAY_MS: u64 = 86_400_000;
const LOG_DAYS: u64 = 14;
const TEMP_DAYS: u64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Category {
    Events,
    Attachments,
    Images,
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
            Self::Images => "会話の画像",
            Self::Caches => "キャッシュ",
            Self::Logs => "ログ",
            Self::Terminals => "端末の履歴",
            Self::Archived => "アーカイブしたスレッド",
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
    relative: PathBuf,
    reason: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageLocation {
    home: PathBuf,
    label: String,
}

impl StorageLocation {
    fn local(home: &Path) -> Self {
        Self {
            home: home.to_owned(),
            label: "この PC".into(),
        }
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn inventory(&self) -> Inventory {
        inventory_one(&self.home)
    }

    pub fn cleanup_plan(&self, now_ms: u64) -> CleanupPlan {
        cleanup_plan_one(self, now_ms)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanupPlan {
    location: StorageLocation,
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

pub fn locations(home: &Path) -> Vec<StorageLocation> {
    #[allow(unused_mut)]
    let mut roots = vec![StorageLocation::local(home)];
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
            roots.push(StorageLocation {
                home: path,
                label: "Windows 側".into(),
            });
        }
    }
    #[cfg(windows)]
    for (distro, path) in wsl_homes() {
        roots.push(StorageLocation {
            home: path,
            label: format!("WSL（{distro}）側"),
        });
    }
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
    windows_home_at(Path::new("/mnt"), &String::from_utf8_lossy(&output.stdout))
}

#[cfg(any(target_os = "linux", test))]
fn windows_home_at(mount: &Path, profile: &str) -> Option<PathBuf> {
    let profile = profile.trim().replace('\\', "/");
    let (drive, rest) = profile.split_once(":/")?;
    if drive.len() != 1 || !drive.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    let path = mount.join(drive.to_ascii_lowercase()).join(rest);
    directory_exists(&root(&path)).then_some(path)
}

#[cfg(any(windows, test))]
fn wsl_home_at(distro_share: &Path, user_home: &str) -> Option<PathBuf> {
    let user_home = user_home.trim().strip_prefix('/')?;
    let relative = Path::new(user_home);
    if !relative
        .components()
        .all(|part| matches!(part, std::path::Component::Normal(_)))
    {
        return None;
    }
    let path = distro_share.join(relative);
    directory_exists(&root(&path)).then_some(path)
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
    use crate::agent::location::{decode_wsl_text, is_user_distro, parse_quiet_distros};
    parse_quiet_distros(&output.stdout)
        .into_iter()
        .filter(|name| is_user_distro(name))
        .filter_map(|name| {
            let output = crate::sys::cmd("wsl.exe")
                .args(["-d", &name, "--exec", "sh", "-lc", "printf %s \"$HOME\""])
                .output()
                .ok()?;
            if !output.status.success() {
                return None;
            }
            let user_home = decode_wsl_text(&output.stdout);
            let share = PathBuf::from(format!(r"\\wsl.localhost\{name}"));
            let path = wsl_home_at(&share, &user_home)?;
            Some((name, path))
        })
        .collect()
}

pub(crate) fn is_redirect(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    meta.file_type().is_symlink()
}

fn directory_exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_dir() && !is_redirect(&meta))
}

fn walk_files(path: &Path, out: &mut Vec<PathBuf>) {
    if !directory_exists(path) {
        return;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if is_redirect(&meta) {
            continue;
        }
        if meta.is_dir() {
            walk_files(&path, out);
        } else if meta.is_file() {
            out.push(path);
        }
    }
}

fn webview_cache_path(relative: &Path) -> bool {
    let Ok(relative) = relative.strip_prefix("webview") else {
        return false;
    };
    let relative = relative.strip_prefix("EBWebView").unwrap_or(relative);
    let mut components = relative.components().peekable();
    if components.peek().is_some_and(|part| {
        let name = part.as_os_str().to_string_lossy();
        name == "Default"
            || name
                .strip_prefix("Profile ")
                .is_some_and(|n| n.parse::<u32>().is_ok())
    }) {
        components.next();
    }
    let Some(cache) = components.next() else {
        return false;
    };
    components.next().is_some()
        && matches!(
            cache
                .as_os_str()
                .to_string_lossy()
                .to_ascii_lowercase()
                .as_str(),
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
    } else if text.starts_with("event-images/") {
        Category::Images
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
        || webview_cache_path(rel)
        || text.starts_with("cache/")
    {
        Category::Caches
    } else {
        Category::Other
    }
}

fn archived_keys(home: &Path) -> BTreeSet<String> {
    let Ok(store) = crate::threads::MetaStore::load(home) else {
        return BTreeSet::new();
    };
    store
        .threads
        .into_iter()
        .filter_map(|(key, meta)| {
            matches!(meta.placement, crate::threads::Placement::Archived { .. }).then_some(key.0)
        })
        .collect()
}

fn event_key(path: &Path, root: &Path) -> Option<String> {
    let relative = path.strip_prefix(root.join("events")).ok()?;
    let mut id = relative.to_path_buf();
    id.set_extension("");
    Some(id.to_string_lossy().replace('\\', "/"))
}

fn archived_paths(home: &Path, archived: &BTreeSet<String>) -> BTreeSet<PathBuf> {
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
                .any(|key| key.ends_with(&format!("/{id}")) || key == &id)
        })
        .collect()
}

fn inventory_one(home: &Path) -> Inventory {
    if !directory_exists(&root(home)) {
        return Inventory::default();
    }
    let archived = archived_paths(home, &archived_keys(home));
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

fn cleanup_plan_one(location: &StorageLocation, now_ms: u64) -> CleanupPlan {
    let base = root(&location.home);
    let mut plan = CleanupPlan {
        location: location.clone(),
        items: Vec::new(),
        bytes: 0,
    };
    let mut files = Vec::new();
    for name in [
        "list-cache.json",
        "models-cache.json",
        "usage-model-rates.json.tmp",
    ] {
        files.push(base.join(name));
    }
    if !directory_exists(&base) {
        return plan;
    }
    if let Ok(entries) = fs::read_dir(&base) {
        files.extend(entries.flatten().filter_map(|entry| {
            is_model_cache_tmp(&entry.file_name().to_string_lossy()).then(|| entry.path())
        }));
    }
    walk_files(&base.join("webview"), &mut files);
    walk_files(&base.join("debug"), &mut files);

    for path in files {
        let relative = path.strip_prefix(&base).expect("file under storage root");
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if !meta.is_file() || is_redirect(&meta) {
            continue;
        }
        let Some(reason) = cleanup_reason(relative, &meta, now_ms) else {
            continue;
        };
        plan.bytes = plan.bytes.saturating_add(meta.len());
        plan.items.push(CleanupItem {
            label: relative.to_string_lossy().into_owned(),
            bytes: meta.len(),
            relative: relative.to_owned(),
            reason,
        });
    }
    plan.items.sort_by(|a, b| a.label.cmp(&b.label));
    plan
}

fn is_model_cache_tmp(name: &str) -> bool {
    name.strip_prefix("model-catalog.json.")
        .and_then(|suffix| suffix.strip_suffix(".tmp"))
        .and_then(|stamp| stamp.split_once('-'))
        .is_some_and(|(pid, millis)| pid.parse::<u32>().is_ok() && millis.parse::<u64>().is_ok())
}

fn cleanup_reason(relative: &Path, meta: &fs::Metadata, now_ms: u64) -> Option<&'static str> {
    let older_than = |days| {
        meta.modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .is_some_and(|age| age.as_millis() < u128::from(now_ms.saturating_sub(days * DAY_MS)))
    };
    if relative.parent() == Some(Path::new("")) {
        let name = relative.to_str()?;
        if matches!(name, "list-cache.json" | "models-cache.json") {
            return Some("regenerable_cache");
        }
        if (name == "usage-model-rates.json.tmp" || is_model_cache_tmp(name))
            && older_than(TEMP_DAYS)
        {
            return Some("stale_cache_temp");
        }
    } else if webview_cache_path(relative) {
        return Some("webview_cache");
    } else if relative.parent() == Some(Path::new("debug")) && older_than(LOG_DAYS) {
        let name = relative.file_name()?.to_str()?;
        if crate::dlog::is_old_log_name(name)
            || name.starts_with("crash-") && name.ends_with(".txt")
        {
            return Some("old_debug_log");
        }
    }
    None
}

impl CleanupPlan {
    pub fn location_label(&self) -> &str {
        self.location.label()
    }

    pub fn execute(&self, log_home: &Path) -> Result<CleanupResult, String> {
        let base = root(&self.location.home);
        let mut result = CleanupResult::default();
        let now = now_ms();
        for item in &self.items {
            let path = base.join(&item.relative);
            if path
                .ancestors()
                .skip(1)
                .take_while(|dir| *dir != self.location.home)
                .any(|dir| !directory_exists(dir))
            {
                continue;
            }
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !meta.is_file()
                || is_redirect(&meta)
                || cleanup_reason(&item.relative, &meta, now) != Some(item.reason)
            {
                continue;
            }
            if crate::dlog::remove_storage_file(
                log_home,
                &path,
                &item.relative,
                meta.len(),
                self.location.label(),
                item.reason,
            )
            .map_err(|err| format!("整理の記録を書けません: {err}"))?
            {
                result.bytes = result.bytes.saturating_add(meta.len());
                result.files += 1;
            }
        }
        Ok(result)
    }
}

pub fn cleanup_plan(home: &Path, now_ms: u64) -> CleanupPlan {
    StorageLocation::local(home).cleanup_plan(now_ms)
}

pub fn cleanup_local(home: &Path, now_ms: u64) -> Result<CleanupResult, String> {
    cleanup_plan(home, now_ms).execute(home)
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
        write(home.path(), "event-images/a.png", 50, 0, DAY_MS * 200);
        let inventory = StorageLocation::local(home.path()).inventory();
        assert_eq!(inventory.total.bytes, 150);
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
        assert_eq!(inventory.categories[&Category::Images].bytes, 50);
    }

    #[test]
    fn webview_cache_files_are_pruned_without_touching_profile_data() {
        let home = tempdir().unwrap();
        let now = now_ms();
        let cache = write(
            home.path(),
            "webview/EBWebView/Default/Cache/data_0",
            10,
            100,
            now,
        );
        let state = write(
            home.path(),
            "webview/EBWebView/Default/IndexedDB/Cache/state",
            20,
            100,
            now,
        );
        let inventory = StorageLocation::local(home.path()).inventory();
        assert_eq!(inventory.categories[&Category::Caches].bytes, 10);
        assert_eq!(inventory.categories[&Category::Other].bytes, 20);
        assert_eq!(
            cleanup_local(home.path(), now).unwrap(),
            CleanupResult {
                bytes: 10,
                files: 1
            }
        );
        assert!(!cache.exists());
        assert_eq!(fs::read(state).unwrap(), vec![b'x'; 20]);
    }

    #[test]
    fn cleanup_only_removes_regenerable_caches_and_old_debug_logs() {
        let home = tempdir().unwrap();
        let now = now_ms();
        let remove = [
            ("list-cache.json", 0, "regenerable_cache"),
            ("models-cache.json", 0, "regenerable_cache"),
            ("debug/2020-01-01.jsonl", 20, "old_debug_log"),
            ("debug/crash-123-456.txt", 20, "old_debug_log"),
            ("model-catalog.json.123-456.tmp", 2, "stale_cache_temp"),
            ("usage-model-rates.json.tmp", 2, "stale_cache_temp"),
        ];
        for (name, age, _) in remove {
            write(home.path(), name, 3, age, now);
        }
        let keep = [
            "audit.jsonl",
            "audit.previous.jsonl",
            "sends.jsonl",
            "send-results.json",
            "send-err/job.log",
            "queue.json",
            ".queue.json.1.2.tmp",
            "config.json",
            "events/codex/live.jsonl",
            "events/codex/deleted.jsonl",
            "events/codex/archive.jsonl",
            "events/codex/malformed.jsonl",
            "events/codex/sole-copy.tmp",
            "attachments/referenced.png",
            "attachments/unknown.tmp",
            "attachments/archive.png",
            "terminals/snapshot.tmp",
            "home/sessions/conversation.tmp",
            "debug/audit.jsonl",
        ];
        for name in keep {
            write(home.path(), name, 7, 100, now);
        }
        for (id, attachment) in [("live", "referenced.png"), ("archive", "archive.png")] {
            let base = root(home.path());
            fs::write(
                base.join(format!("events/codex/{id}.jsonl")),
                serde_json::json!({"path": base.join("attachments").join(attachment)}).to_string(),
            )
            .unwrap();
        }
        let mut store = crate::threads::MetaStore::default();
        let at = now - 100 * DAY_MS;
        for (id, placement) in [
            ("archive", crate::threads::Placement::Archived { at }),
            ("deleted", crate::threads::Placement::Deleted { at }),
        ] {
            store.threads.insert(
                crate::threads::ThreadKey(format!("codex/{id}")),
                crate::threads::ThreadMeta {
                    placement,
                    ..Default::default()
                },
            );
        }
        store.save(home.path()).unwrap();
        let new_log = write(home.path(), "debug/2020-01-02.jsonl", 4, 1, now);
        let new_temp = write(home.path(), "model-catalog.json.123-789.tmp", 4, 0, now);
        let before: Vec<_> = keep
            .iter()
            .map(|name| {
                let path = root(home.path()).join(name);
                let contents = fs::read(&path).unwrap();
                (path, contents)
            })
            .collect();

        let inventory = StorageLocation::local(home.path()).inventory();
        assert!(inventory.categories[&Category::Archived].bytes > 0);
        assert_eq!(
            cleanup_local(home.path(), now).unwrap(),
            CleanupResult {
                bytes: 18,
                files: 6
            }
        );
        for (path, contents) in before {
            assert_eq!(fs::read(&path).unwrap(), contents, "{path:?}");
        }
        assert!(new_log.exists());
        assert!(new_temp.exists());

        let records = removal_records(home.path());
        assert_eq!(records.len(), remove.len());
        for (name, _, reason) in remove {
            let path = root(home.path()).join(name);
            assert!(!path.exists());
            assert!(
                records.iter().any(|entry| {
                    entry["path"] == name
                        && entry["bytes"] == 3
                        && entry["reason"] == reason
                        && entry["location"] == "この PC"
                }),
                "missing deletion log for {name}"
            );
        }
    }

    fn removal_records(home: &Path) -> Vec<serde_json::Value> {
        fs::read_dir(root(home).join("debug"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "jsonl"))
            .flat_map(|path| {
                fs::read_to_string(path)
                    .unwrap()
                    .lines()
                    .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                    .filter(|entry| entry["kind"] == "storage.removed")
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn automatic_cleanup_preserves_detected_windows_and_wsl_homes() {
        let sandbox = tempdir().unwrap();
        let now = now_ms();
        let local = sandbox.path().join("local");
        let mount = sandbox.path().join("mnt");
        let windows = mount.join("c/Users/fixture");
        let distro_share = sandbox.path().join("wsl.localhost/Fixture");
        let wsl = distro_share.join("home/fixture");
        let local_cache = write(&local, "list-cache.json", 3, 0, now);
        let windows_cache = write(&windows, "list-cache.json", 7, 0, now);
        let wsl_cache = write(&wsl, "models-cache.json", 8, 0, now);
        let windows = windows_home_at(&mount, r"C:\Users\fixture").unwrap();
        let wsl = wsl_home_at(&distro_share, "/home/fixture").unwrap();
        let remote = StorageLocation {
            home: windows,
            label: "Windows 側".into(),
        };
        assert_eq!(remote.inventory().total.bytes, 7);
        assert_eq!(
            StorageLocation {
                home: wsl,
                label: "WSL（Fixture）側".into()
            }
            .inventory()
            .total
            .bytes,
            8
        );

        assert_eq!(
            cleanup_local(&local, now).unwrap(),
            CleanupResult { bytes: 3, files: 1 }
        );
        assert!(!local_cache.exists());
        assert_eq!(fs::read(&windows_cache).unwrap(), vec![b'x'; 7]);
        assert_eq!(fs::read(&wsl_cache).unwrap(), vec![b'x'; 8]);

        let plan = remote.cleanup_plan(now);
        assert_eq!(plan.location_label(), "Windows 側");
        assert_eq!(plan.items.len(), 1);
        assert!(windows_cache.exists());
        assert_eq!(
            plan.execute(&local).unwrap(),
            CleanupResult { bytes: 7, files: 1 }
        );
        assert!(!windows_cache.exists());
        assert!(wsl_cache.exists());
        assert!(removal_records(&local)
            .iter()
            .any(|entry| entry["location"] == "Windows 側"));
    }

    #[test]
    fn cleanup_leaves_files_if_the_removal_cannot_be_logged() {
        let home = tempdir().unwrap();
        let now = now_ms();
        let cache = write(home.path(), "list-cache.json", 3, 0, now);
        fs::write(root(home.path()).join("debug"), "blocked").unwrap();
        assert!(cleanup_local(home.path(), now).is_err());
        assert_eq!(fs::read(cache).unwrap(), vec![b'x'; 3]);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_does_not_follow_redirected_storage_or_cache_directories() {
        use std::os::unix::fs::symlink;

        let local = tempdir().unwrap();
        let remote = tempdir().unwrap();
        let now = now_ms();
        let cache = write(remote.path(), "list-cache.json", 3, 0, now);
        symlink(root(remote.path()), root(local.path())).unwrap();
        assert_eq!(cleanup_local(local.path(), now).unwrap().files, 0);
        assert!(cache.exists());

        fs::remove_file(root(local.path())).unwrap();
        let cache = write(
            remote.path(),
            "webview/EBWebView/Default/Cache/data",
            3,
            0,
            now,
        );
        let relative = cache.strip_prefix(root(remote.path())).unwrap().to_owned();
        let local_cache = write(local.path(), relative.to_str().unwrap(), 1, 0, now);
        let plan = cleanup_plan(local.path(), now);
        assert_eq!(plan.items.len(), 1);
        fs::remove_file(&local_cache).unwrap();
        fs::remove_dir(local_cache.parent().unwrap()).unwrap();
        symlink(cache.parent().unwrap(), local_cache.parent().unwrap()).unwrap();
        assert_eq!(plan.execute(local.path()).unwrap().files, 0);
        assert_eq!(fs::read(cache).unwrap(), vec![b'x'; 3]);
    }

    #[test]
    fn automatic_cleanup_waits_a_full_day() {
        assert!(cleanup_due(None, DAY_MS));
        assert!(!cleanup_due(Some(100), 100 + DAY_MS - 1));
        assert!(cleanup_due(Some(100), 100 + DAY_MS));
        assert!(!cleanup_due(Some(200), 100));
    }
}
