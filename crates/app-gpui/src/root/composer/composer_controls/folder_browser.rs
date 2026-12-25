//! フォルダ選択の一覧と移動。ファイルシステムの読み込みは描画の外で行う。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui::{FutureExt, ScrollHandle, Task};
use hisyocode_core::agent::location::{location_cwd, windows_view, wsl_home, HostOs};
use hisyocode_core::{dlog, sys};
use hisyocode_server::rpc::agent_rpc::FolderRow;

use crate::remote;

use super::*;

struct Directory {
    path: String,
    rows: Vec<FolderRow>,
    breadcrumbs: Vec<(String, String)>,
}

#[derive(Clone)]
enum FolderRequest {
    Start(String),
    Navigate(String),
    Typed(String),
}

#[derive(Default)]
pub(super) struct FolderBrowser {
    directory: Option<Directory>,
    request: Option<FolderRequest>,
    load: Option<Task<()>>,
    click: Option<(String, Task<()>)>,
    checked_query: bool,
    matched_query: bool,
    select_when_loaded: bool,
    pub(super) error: Option<String>,
    pub(super) highlight: Option<usize>,
    pub(super) scroll: UniformListScrollHandle,
    pub(super) breadcrumb_scroll: ScrollHandle,
}

fn absolute_folder(path: &str, location: &Location) -> bool {
    match location {
        Location::Native => Path::new(path).is_absolute(),
        Location::Wsl { .. } => path.starts_with('/'),
    }
}

fn absolute_remote_folder(path: &str) -> bool {
    path.starts_with('/') || path.starts_with(r"\\")
        || matches!(path.as_bytes(), [drive, b':', b'/' | b'\\', ..] if drive.is_ascii_alphabetic())
}

fn folder_host_path(path: &str, location: &Location) -> Result<PathBuf, String> {
    match location {
        Location::Native => Ok(PathBuf::from(path)),
        Location::Wsl { distro } => windows_view(path, distro)
            .map(PathBuf::from)
            .map_err(|err| err.to_string()),
    }
}

fn folder_parent(path: &str, location: &Location) -> Option<String> {
    match location {
        Location::Native => Path::new(path).parent()?.to_str().map(str::to_owned),
        Location::Wsl { .. } => {
            let (parent, _) = path.trim_end_matches('/').rsplit_once('/')?;
            Some(if parent.is_empty() { "/" } else { parent }.into())
        }
    }
}

fn folder_child(path: &str, name: &str, location: &Location) -> String {
    match location {
        Location::Native => Path::new(path).join(name).to_string_lossy().into_owned(),
        Location::Wsl { .. } => format!("{}/{name}", path.trim_end_matches('/')),
    }
}

fn folder_breadcrumb(path: &str, location: &Location) -> Vec<(String, String)> {
    let mut crumbs = Vec::new();
    let mut path = path.to_owned();
    loop {
        let name = match location {
            Location::Native => Path::new(&path).file_name().and_then(|name| name.to_str()),
            Location::Wsl { .. } => path.trim_end_matches('/').rsplit('/').next(),
        };
        crumbs.push((
            name.filter(|name| !name.is_empty()).unwrap_or(&path).into(),
            path.clone(),
        ));
        let Some(parent) = folder_parent(&path, location) else {
            break;
        };
        path = parent;
    }
    crumbs.reverse();
    crumbs
}

fn start_folder(current: String, location: &Location) -> Result<String, String> {
    if !current.is_empty() {
        return match location {
            Location::Native => Ok(current),
            Location::Wsl { .. } => {
                location_cwd(&current, location, HostOs::Windows).map_err(|err| err.to_string())
            }
        };
    }
    match location {
        Location::Native => {
            let home = sys::home_dir();
            home.to_str()
                .filter(|_| home.is_absolute())
                .map(str::to_owned)
                .ok_or_else(|| "ホームフォルダが見つかりません".into())
        }
        Location::Wsl { distro } => wsl_home(distro).map_err(|err| err.to_string()),
    }
}

impl Directory {
    fn read(path: String, host: &Path, location: &Location) -> std::io::Result<Self> {
        let mut children = Vec::new();
        for entry in fs::read_dir(host)? {
            let entry = entry?;
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let kind = entry.file_type()?;
            let entry_path = entry.path();
            if kind.is_dir() || (kind.is_symlink() && entry_path.is_dir()) {
                let git = entry_path.join(".git").exists();
                children.push(FolderRow {
                    path: folder_child(&path, &name, location),
                    name,
                    git,
                });
            }
        }
        children.sort_by_cached_key(|row| (row.name.to_lowercase(), row.name.clone()));
        let rows = folder_parent(&path, location)
            .map(|path| FolderRow {
                name: "..".into(),
                path,
                git: false,
            })
            .into_iter()
            .chain(children)
            .collect();
        let breadcrumbs = folder_breadcrumb(&path, location);
        Ok(Self { path, rows, breadcrumbs })
    }
}

impl FolderRequest {
    fn read_remote(self, location: &Location, agent: &remote::RemoteAgent) -> Result<Option<Directory>, String> {
        let typed = matches!(self, Self::Typed(_));
        let path = match &self {
            Self::Start(path) if path.is_empty() => None,
            Self::Start(path) | Self::Navigate(path) | Self::Typed(path) => Some(path.as_str()),
        };
        match agent.folders(location, path)? {
            Some(listing) => Ok(Some(Directory {
                path: listing.path, rows: listing.rows, breadcrumbs: listing.breadcrumbs,
            })),
            None if typed => Ok(None),
            None => Err("フォルダが見つかりません".into()),
        }
    }

    fn read(self, location: &Location) -> Result<Option<Directory>, String> {
        let typed = matches!(self, Self::Typed(_));
        let path = match self {
            Self::Start(current) => start_folder(current, location)?,
            Self::Navigate(path) => path,
            Self::Typed(path) if matches!(location, Location::Wsl { .. }) => {
                location_cwd(&path, location, HostOs::Windows).map_err(|err| err.to_string())?
            }
            Self::Typed(path) => path,
        };
        let host = folder_host_path(&path, location)?;
        if typed {
            match fs::metadata(&host) {
                Ok(meta) if meta.is_dir() => {}
                Ok(_) => return Ok(None),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    return Ok(None);
                }
                Err(err) => return Err(err.to_string()),
            }
        }
        Directory::read(path, &host, location)
            .map(Some)
            .map_err(|err| err.to_string())
    }
}

impl FolderBrowser {
    pub(super) fn start(&mut self, current: String) {
        self.request = Some(FolderRequest::Start(current));
    }

    pub(super) fn edit_query(&mut self) {
        if matches!(self.request, Some(FolderRequest::Typed(_))) {
            self.request = None;
            self.load = None;
        }
        self.checked_query = false;
        self.matched_query = false;
        self.select_when_loaded = false;
        self.error = None;
        self.click = None;
        self.highlight = None;
        self.scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    pub(super) fn directory(&self) -> Option<&str> {
        self.directory.as_ref().map(|dir| dir.path.as_str())
    }

    pub(super) fn breadcrumbs(&self) -> &[(String, String)] {
        self.directory.as_ref().map_or(&[], |dir| &dir.breadcrumbs)
    }

    pub(super) fn loading(&self) -> bool {
        self.request.is_some()
    }

    pub(super) fn rows(&self, query: &str) -> Vec<&FolderRow> {
        let query = if self.matched_query { "" } else { query };
        let show_hidden = query.starts_with('.');
        let query = query.to_lowercase();
        self.directory
            .iter()
            .flat_map(|dir| &dir.rows)
            .filter(|row| {
                row.name == ".."
                    || ((show_hidden || !row.name.starts_with('.'))
                        && row.name.to_lowercase().contains(&query))
            })
            .collect()
    }

    fn highlighted(&self, query: &str) -> Option<FolderRow> {
        self.rows(query)
            .get(self.highlight?)
            .map(|row| (*row).clone())
    }

    fn move_highlight(&mut self, query: &str, down: bool) {
        let count = self.rows(query).len();
        self.highlight = match (count, self.highlight, down) {
            (0, _, _) => None,
            (_, None, true) => Some(0),
            (_, None, false) => Some(count - 1),
            (_, Some(index), true) => Some((index + 1).min(count - 1)),
            (_, Some(index), false) => Some(index.saturating_sub(1)),
        };
        if let Some(index) = self.highlight {
            self.scroll.scroll_to_item(index, ScrollStrategy::Top);
        }
    }
}

impl RootView {
    pub(super) fn folder_browser_location(&self) -> Location {
        if let Some(editor) = &self.project_editor {
            return editor.location.clone();
        }
        self.workspace_editor.as_ref().map_or_else(|| self.composer_location(), |editor| editor.draft.location.clone())
    }

    pub(super) fn folder_browser_remote(&self) -> Option<&str> {
        if self.project_editor.is_some() { return None; }
        self.workspace_editor.as_ref().map_or_else(
            || self.new_thread.remote.as_deref(),
            |editor| editor.draft.remote.as_deref(),
        )
    }

    pub(in crate::root) fn sync_folder_browser(&mut self, cx: &mut Context<Self>) {
        if self.composer_menu != Some(ComposerMenu::Folder) {
            return;
        }
        let location = self.folder_browser_location();
        let remote = self.folder_browser_remote().map(|id| {
            self.remotes.iter().find(|remote| remote.remote.id == id)
                .map(|remote| remote.agent()).ok_or("つないだ PC が見つかりません")
        });
        let query = &self.picker.query;
        let absolute = if remote.is_some() { absolute_remote_folder(query) } else { absolute_folder(query, &location) };
        let folder = &mut self.picker.folder;
        if folder.request.is_none() && !folder.checked_query && absolute {
            folder.request = Some(FolderRequest::Typed(query.clone()));
            folder.checked_query = true;
            folder.error = None;
        }
        let Some(request) = folder
            .request
            .as_ref()
            .filter(|_| folder.load.is_none())
            .cloned()
        else {
            return;
        };
        let operation = match request {
            FolderRequest::Start(_) => "start",
            FolderRequest::Navigate(_) => "navigate",
            FolderRequest::Typed(_) => "typed",
        };
        let typed = operation == "typed";
        let timeout = if remote.is_some() { remote::IO_TIMEOUT } else { Duration::from_secs(2) };
        folder.load = Some(cx.spawn(async move |this, cx| {
            let executor = cx.background_executor();
            if typed {
                executor.timer(Duration::from_millis(120)).await;
            }
            let result = executor
                .spawn(async move {
                    let started = Instant::now();
                    let result = match remote {
                        Some(Ok(agent)) => request.read_remote(&location, &agent),
                        Some(Err(error)) => Err(error.into()),
                        None => request.read(&location),
                    };
                    let (outcome, rows) = match &result {
                        Ok(Some(dir)) => ("listed", dir.rows.len()),
                        Ok(None) => ("filter", 0),
                        Err(_) => ("error", 0),
                    };
                    dlog::kv(
                        "folder_browser.read",
                        &[
                            ("operation", operation),
                            ("result", outcome),
                            ("rows", &rows.to_string()),
                            ("ms", &started.elapsed().as_millis().to_string()),
                            ("error", result.as_ref().err().map_or("", String::as_str)),
                        ],
                    );
                    result
                })
                .with_timeout(timeout, executor)
                .await
                .unwrap_or_else(|_| Err("フォルダの読み込みがタイムアウト".into()));
            let _ = this.update(cx, |root, cx| {
                if root.composer_menu != Some(ComposerMenu::Folder) {
                    return;
                }
                let folder = &mut root.picker.folder;
                folder.load = None;
                folder.request = None;
                let select = typed && std::mem::take(&mut folder.select_when_loaded);
                match result {
                    Ok(Some(directory)) => {
                        if select {
                            root.select_browser_folder(directory.path);
                        } else {
                            folder.directory = Some(directory);
                            folder.matched_query = typed;
                            folder.highlight = None;
                            folder.scroll.scroll_to_item(0, ScrollStrategy::Top);
                            folder.breadcrumb_scroll.scroll_to_bottom();
                        }
                    }
                    Ok(None) => {}
                    Err(error) => folder.error = Some(error),
                }
                cx.notify();
            });
        }));
    }

    pub(super) fn navigate_folder_browser(&mut self, path: String) {
        self.set_picker_query(String::new());
        let folder = &mut self.picker.folder;
        folder.load = None;
        folder.request = Some(FolderRequest::Navigate(path));
    }

    pub(in crate::root) fn select_browser_folder(&mut self, path: String) {
        let location = self.folder_browser_location();
        let path = match location {
            Location::Native => Ok(path),
            Location::Wsl { .. } => {
                location_cwd(&path, &location, HostOs::Windows).map_err(|err| err.to_string())
            }
        };
        match path {
            Ok(path) => {
                let remote = self.folder_browser_remote().map(str::to_owned);
                self.record_recent_folder(&location, remote.as_deref(), &path);
                if self.project_editor.is_some() {
                    self.apply_project_folder(location, path);
                } else if self.workspace_editor.is_some() {
                    self.apply_workspace_folder(path);
                } else {
                    self.set_fresh_folder(path);
                    self.focus_composer();
                }
            }
            Err(error) => self.picker.folder.error = Some(error),
        }
    }

    pub(super) fn click_folder_row(
        &mut self,
        index: usize,
        row: &FolderRow,
        clicks: usize,
        cx: &mut Context<Self>,
    ) {
        let folder = &mut self.picker.folder;
        if clicks >= 2
            && folder
                .click
                .as_ref()
                .is_some_and(|(path, _)| path == &row.path)
        {
            self.select_browser_folder(row.path.clone());
            return;
        }

        // 一覧を切り替える前に、同じ行へのダブルクリックを待つ。
        folder.highlight = Some(index);
        let path = row.path.clone();
        let target = path.clone();
        folder.click = Some((
            path,
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(500))
                    .await;
                let _ = this.update(cx, |root, cx| {
                    if root.composer_menu == Some(ComposerMenu::Folder) {
                        root.navigate_folder_browser(target);
                        cx.notify();
                    }
                });
            }),
        ));
    }

    pub(super) fn folder_browser_key(&mut self, key: &str) -> bool {
        if matches!(key, "ctrl-a" | "cmd-a") {
            self.picker.selected_all = true;
            return true;
        }
        if key == "backspace" && !self.picker.query.is_empty() {
            let mut query = std::mem::take(&mut self.picker.query);
            if self.picker.selected_all {
                query.clear();
            } else {
                query.pop();
            }
            self.set_picker_query(query);
            return true;
        }
        let location = self.folder_browser_location();
        let query = &self.picker.query;
        let absolute = if self.folder_browser_remote().is_some() {
            absolute_remote_folder(query)
        } else {
            absolute_folder(query, &location)
        };
        let folder = &mut self.picker.folder;
        folder.click = None;
        match key {
            "up" | "down" => {
                if !folder.loading() {
                    folder.move_highlight(query, key == "down");
                }
            }
            "left" | "backspace" if query.is_empty() => {
                if let Some((_, path)) = folder.breadcrumbs().iter().rev().nth(1).cloned() {
                    self.navigate_folder_browser(path);
                }
            }
            "right" | "enter" | "tab" => {
                if folder.loading() || (!folder.checked_query && absolute) {
                    folder.select_when_loaded |= key == "enter" && absolute;
                } else if let Some(row) = folder.highlighted(query) {
                    match key {
                        "right" => self.navigate_folder_browser(row.path),
                        "enter" => self.select_browser_folder(row.path),
                        "tab" if row.name != ".." => {
                            self.set_picker_query(row.name);
                            let folder = &mut self.picker.folder;
                            folder.highlight = folder
                                .rows(&self.picker.query)
                                .iter()
                                .position(|candidate| candidate.path == row.path);
                            if let Some(index) = folder.highlight {
                                folder.scroll.scroll_to_item(index, ScrollStrategy::Top);
                            }
                        }
                        _ => {}
                    }
                } else if key == "enter" && (query.is_empty() || folder.matched_query) {
                    if let Some(path) = folder.directory().map(str::to_owned) {
                        self.select_browser_folder(path);
                    }
                }
            }
            _ => return false,
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let path = std::env::temp_dir().join(format!(
                "hisyocode-folder-browser-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed),
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> String {
            self.0.to_str().unwrap().to_owned()
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn names<'a>(folder: &'a FolderBrowser, query: &str) -> Vec<&'a str> {
        folder
            .rows(query)
            .into_iter()
            .map(|row| row.name.as_str())
            .collect()
    }

    #[test]
    fn directory_listing_sorts_folders_and_filters_dot_names() {
        let temp = TestDirectory::new();
        for name in ["beta", "Alpha", ".hidden", "Zeppelin"] {
            fs::create_dir(temp.0.join(name)).unwrap();
        }
        fs::write(temp.0.join("document.txt"), "").unwrap();
        fs::create_dir(temp.0.join("Alpha/.git")).unwrap();
        fs::write(temp.0.join("beta/.git"), "gitdir: another/path").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink("Zeppelin", temp.0.join("shortcut")).unwrap();
        let folder = FolderBrowser {
            directory: Some(Directory::read(temp.path(), &temp.0, &Location::Native).unwrap()),
            ..Default::default()
        };
        let expected = if cfg!(unix) {
            vec!["..", "Alpha", "beta", "shortcut", "Zeppelin"]
        } else {
            vec!["..", "Alpha", "beta", "Zeppelin"]
        };
        assert_eq!(names(&folder, ""), expected);
        assert_eq!(names(&folder, "ALP"), ["..", "Alpha"]);
        assert_eq!(names(&folder, "hidden"), [".."]);
        assert_eq!(names(&folder, ".h"), ["..", ".hidden"]);
        let git: Vec<_> = folder
            .rows("")
            .into_iter()
            .filter(|row| row.git)
            .map(|row| row.name.as_str())
            .collect();
        assert_eq!(git, ["Alpha", "beta"]);
    }

    #[test]
    fn wsl_home_is_read_as_unc_and_keeps_linux_breadcrumbs() {
        let location = Location::Wsl {
            distro: "Ubuntu".into(),
        };
        let home = "/home/山田";
        assert_eq!(
            folder_host_path(home, &location).unwrap(),
            PathBuf::from(r"\\wsl.localhost\Ubuntu\home\山田"),
        );
        assert_eq!(folder_child(home, "work", &location), "/home/山田/work");
        assert_eq!(
            folder_breadcrumb(home, &location),
            [
                ("/".into(), "/".into()),
                ("home".into(), "/home".into()),
                ("山田".into(), home.into()),
            ]
        );
        assert_eq!(
            start_folder(r"\\wsl.localhost\Ubuntu\home\山田".into(), &location).unwrap(),
            home,
        );
        assert!(absolute_folder(home, &location));
        assert!(!absolute_folder(r"C:\Users\me", &location));
    }

    #[test]
    fn typed_absolute_directory_jumps_and_missing_or_relative_text_filters() {
        let temp = TestDirectory::new();
        let child = temp.0.join("project");
        fs::create_dir(&child).unwrap();
        let typed = child.to_str().unwrap();
        let location = Location::Native;
        assert!(absolute_folder(typed, &location));
        let listing = FolderRequest::Typed(typed.into())
            .read(&location)
            .unwrap()
            .unwrap();
        assert_eq!(listing.path, typed);
        let missing = child.join("absent");
        assert!(FolderRequest::Typed(missing.to_str().unwrap().into())
            .read(&location)
            .unwrap()
            .is_none());
        let file = temp.0.join("file");
        fs::write(&file, "").unwrap();
        assert!(FolderRequest::Typed(file.to_str().unwrap().into())
            .read(&location)
            .unwrap()
            .is_none());
        let folder = FolderBrowser {
            directory: Some(Directory::read(temp.path(), &temp.0, &location).unwrap()),
            ..Default::default()
        };
        assert_eq!(names(&folder, missing.to_str().unwrap()), [".."]);
        assert!(!absolute_folder("proj", &location));
        assert_eq!(names(&folder, "proj"), ["..", "project"]);
    }

    #[test]
    fn keyboard_highlights_completes_enters_and_selects() {
        let temp = TestDirectory::new();
        let child = temp.0.join("project");
        fs::create_dir(&child).unwrap();
        let mut root = RootView::with_sessions(Vec::new());
        root.new_thread.open = true;
        root.composer_menu = Some(ComposerMenu::Folder);
        root.picker.folder.directory =
            Some(Directory::read(temp.path(), &temp.0, &Location::Native).unwrap());

        for key in ["down", "down", "up", "down", "tab"] {
            assert!(root.composer_menu_key(key));
        }
        assert_eq!(root.picker.query, "project");
        assert_eq!(root.picker.folder.highlight, Some(1));
        assert!(root.composer_menu_key("right"));
        assert!(root.picker.query.is_empty());
        assert!(
            matches!(&root.picker.folder.request, Some(FolderRequest::Navigate(path))
            if Path::new(path) == child)
        );
        assert!(root.composer_menu_key("left"));
        assert!(
            matches!(&root.picker.folder.request, Some(FolderRequest::Navigate(path))
            if Some(Path::new(path)) == temp.0.parent())
        );
        assert!(root.composer_menu_key("backspace"));
        assert!(
            matches!(&root.picker.folder.request, Some(FolderRequest::Navigate(path))
            if Some(Path::new(path)) == temp.0.parent())
        );

        root.picker.folder.request = None;
        assert!(root.composer_menu_key("up"));
        assert!(root.composer_menu_key("enter"));
        assert_eq!(Path::new(&root.new_thread.cwd), child);
        assert_eq!(root.composer_menu, None);
        root.open_folder_picker();
        assert!(root.composer_menu_key("escape"));
        assert_eq!(root.composer_menu, None);
    }
}
