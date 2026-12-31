//! Read local listening sockets and attribute them to the selected project.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::{Path, PathBuf};

use crate::terminal::ProjectDirectory;

#[cfg(windows)]
mod actions {
    use std::collections::HashMap;
    use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};
    use std::path::{Path, PathBuf};
    use std::process::Child;
    use std::sync::{LazyLock, Mutex};
    use windows_sys::Win32::{Foundation::WAIT_TIMEOUT, System::Threading::WaitForSingleObject};

    type Processes = HashMap<u32, (PathBuf, OwnedHandle)>;
    static PROCESSES: LazyLock<Mutex<Processes>> = LazyLock::new(Mutex::default);

    pub fn remember(project: &Path, child: &Child) {
        match child.as_handle().try_clone_to_owned() {
            Ok(handle) => {
                PROCESSES.lock().unwrap().insert(child.id(), (project.to_path_buf(), handle));
            }
            Err(error) => crate::dlog::err("project_ports.action_handle", &error.to_string()),
        }
    }

    pub fn pids(project: &Path) -> Vec<u32> {
        let mut processes = PROCESSES.lock().unwrap();
        // A process handle stays tied to the original action if its PID is reused.
        processes.retain(|_, (_, handle)| unsafe {
            WaitForSingleObject(handle.as_raw_handle(), 0) == WAIT_TIMEOUT
        });
        processes.iter().filter_map(|(&pid, (cwd, _))| (cwd == project).then_some(pid)).collect()
    }
}

#[cfg(windows)]
pub use actions::{pids as action_pids, remember as remember_action};

const PORT_FIRST: u16 = 4100;
const PORT_LAST: u16 = 4999;

/// 追加の worktree だけが持つ名前。ブランチ名を DNS のラベルに直したもの。
/// 本体のチェックアウトと git の外では `None`。
pub fn worktree_name(project: &ProjectDirectory) -> Option<String> {
    worktree(project).map(|(name, _)| name)
}

/// 追加の worktree の名前と、その根のパス。
fn worktree(project: &ProjectDirectory) -> Option<(String, String)> {
    use crate::git::project_git::git;

    let dirs = git(project, &["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir", "--show-toplevel"]).ok()?;
    let dirs = String::from_utf8_lossy(&dirs);
    let mut lines = dirs.lines();
    let (dir, common, top) = (lines.next()?, lines.next()?, lines.next()?);
    if Path::new(dir) == Path::new(common) {
        return None;
    }
    let branch = git(project, &["branch", "--show-current"]).ok()
        .map(|branch| String::from_utf8_lossy(&branch).trim().to_owned())
        .filter(|branch| !branch.is_empty());
    let name = branch.as_deref().or_else(|| Path::new(top).file_name()?.to_str())?;
    Some((dns_label(name)?, top.to_owned()))
}

fn dns_label(name: &str) -> Option<String> {
    let mut label = String::new();
    for ch in name.chars().flat_map(char::to_lowercase) {
        if ch.is_ascii_alphanumeric() {
            label.push(ch);
        } else if !label.is_empty() && !label.ends_with('-') {
            label.push('-');
        }
    }
    label.truncate(63);
    let label = label.trim_end_matches('-');
    (!label.is_empty()).then(|| label.to_owned())
}

/// 名前でつなげる開発サーバーのアドレス。`*.localhost` は OS とブラウザが自分の機械へ向ける。
pub fn named_url(name: &str, port: u16) -> String {
    format!("http://{name}.localhost:{port}")
}

fn ports_path(home: &Path) -> PathBuf {
    home.join(".hisyocode/worktree-ports.json")
}

/// worktree ごとの開発サーバーのポート。初めて聞かれたときに空きを割り当て、以後は同じ番号を返す。
pub fn assigned_port(home: &Path, project: &ProjectDirectory) -> Result<u16, String> {
    let key = match worktree(project) {
        Some((_, top)) => ProjectDirectory { cwd: PathBuf::from(top), ..project.clone() }.key(),
        None => project.key(),
    };
    assigned_port_with(home, &key, |port| {
        std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok()
    })
}

fn assigned_port_with(home: &Path, key: &str, free: impl Fn(u16) -> bool) -> Result<u16, String> {
    let path = ports_path(home);
    let mut ports: BTreeMap<String, u16> = match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|err| err.to_string())?,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(err) => return Err(err.to_string()),
    };
    if let Some(port) = ports.get(key) {
        return Ok(*port);
    }
    let taken: BTreeSet<u16> = ports.values().copied().collect();
    let port = (PORT_FIRST..=PORT_LAST)
        .find(|port| !taken.contains(port) && free(*port))
        .ok_or("割り当てられるポートがありません")?;
    ports.insert(key.to_owned(), port);
    let dir = path.parent().ok_or("保存先がありません")?;
    std::fs::create_dir_all(dir).map_err(|err| err.to_string())?;
    let bytes = serde_json::to_vec(&ports).map_err(|err| err.to_string())?;
    crate::events::save_atomic(dir, &path, &bytes).map_err(str::to_owned)?;
    Ok(port)
}

/// worktree のターミナルとアクションへ渡す環境変数。本体のチェックアウトには渡さない。
pub fn project_env(home: &Path, project: &ProjectDirectory) -> Vec<(String, String)> {
    let Some(name) = worktree_name(project) else {
        return Vec::new();
    };
    let port = match assigned_port(home, project) {
        Ok(port) => port.to_string(),
        Err(error) => {
            crate::dlog::err("project_ports.assign", &error);
            return Vec::new();
        }
    };
    let mut env = vec![
        ("PORT".to_owned(), port.clone()),
        ("HISYOCODE_PORT".to_owned(), port),
        ("HISYOCODE_HOST".to_owned(), format!("{name}.localhost")),
    ];
    if matches!(project.location, crate::agent::location::Location::Wsl { .. }) {
        let shared = "PORT:HISYOCODE_PORT:HISYOCODE_HOST";
        let wslenv = match std::env::var("WSLENV") {
            Ok(existing) if !existing.is_empty() => format!("{existing}:{shared}"),
            _ => shared.to_owned(),
        };
        env.push(("WSLENV".to_owned(), wslenv));
    }
    env
}

pub fn listening(project: &ProjectDirectory, action_pids: &[u32]) -> Result<BTreeSet<u16>, String> {
    Ok(listeners(project, action_pids)?.into_keys().collect())
}

pub fn listeners(project: &ProjectDirectory, action_pids: &[u32]) -> Result<BTreeMap<u16, IpAddr>, String> {
    #[cfg(target_os = "linux")]
    {
        let _ = action_pids;
        let root = crate::project::project_files::filesystem_root(project)?;
        let root = root.canonicalize().map_err(|err| err.to_string())?;
        let mut inodes = BTreeSet::new();
        for process in std::fs::read_dir("/proc")
            .map_err(|err| err.to_string())?
            .flatten()
        {
            let process = process.path();
            if !std::fs::read_link(process.join("cwd")).is_ok_and(|cwd| cwd.starts_with(&root)) {
                continue;
            }
            if let Ok(fds) = std::fs::read_dir(process.join("fd")) {
                for fd in fds.flatten() {
                    if let Ok(target) = std::fs::read_link(fd.path()) {
                        if let Some(inode) = target
                            .to_str()
                            .and_then(|target| target.strip_prefix("socket:["))
                            .and_then(|target| target.strip_suffix(']'))
                        {
                            inodes.insert(inode.to_owned());
                        }
                    }
                }
            }
        }
        let tcp = std::fs::read_to_string("/proc/net/tcp").map_err(|err| err.to_string())?;
        let tcp6 = std::fs::read_to_string("/proc/net/tcp6").unwrap_or_default();
        Ok(proc_ports(&tcp6, &inodes)
            .chain(proc_ports(&tcp, &inodes))
            .collect())
    }
    #[cfg(target_os = "macos")]
    {
        let _ = action_pids;
        let root = crate::project::project_files::filesystem_root(project)?
            .canonicalize()
            .map_err(|err| err.to_string())?;
        lsof_ports(&root, |args| {
            let out = crate::sys::cmd("lsof")
                .args(args)
                .output()
                .map_err(|err| err.to_string())?;
            if !out.status.success() && !out.stderr.is_empty() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().into());
            }
            Ok(out.stdout)
        })
    }
    #[cfg(windows)]
    {
        if let crate::agent::location::Location::Wsl { distro } = &project.location {
            return lsof_ports(&project.cwd, |args| {
                use crate::agent::location::{capture_wsl_output, validate_distro};
                validate_distro(distro).map_err(|err| err.to_string())?;
                let argv = ["-d", distro, "--exec", "lsof"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                let output = capture_wsl_output(&argv).map_err(|err| err.to_string())?;
                accept_lsof_wsl_output(output)
            });
        }
        let _span = crate::dlog::slow("project_ports.windows");
        let root = project.cwd.canonicalize().map_err(|err| err.to_string())?;
        let out = crate::sys::cmd("netstat.exe")
            .args(["-ano"])
            .output()
            .map_err(|err| err.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().into());
        }
        let listeners = netstat_listeners(&String::from_utf8_lossy(&out.stdout));
        let cwds = listeners
            .keys()
            .filter_map(|&pid| {
                let cwd = windows_cwd::read(pid)?.canonicalize().ok()?;
                Some((pid, cwd))
            })
            .collect();
        Ok(ports_in_project(listeners, &root, action_pids, &cwds))
    }
}

#[cfg(any(target_os = "linux", test))]
fn proc_ports<'a>(
    text: &'a str,
    project_inodes: &'a BTreeSet<String>,
) -> impl Iterator<Item = (u16, IpAddr)> + 'a {
    text.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let local = fields.nth(1)?;
        let state = fields.nth(1)?;
        let inode = fields.nth(5)?;
        let (address, port) = local.split_once(':')?;
        let loopback =
            address.ends_with("0100007F") || address == "00000000000000000000000001000000";
        if state != "0A"
            || !project_inodes.contains(inode)
            || !(loopback || address.bytes().all(|byte| byte == b'0'))
        {
            return None;
        }
        let ip = if address.len() == 8 || address.ends_with("0100007F") {
            Ipv4Addr::LOCALHOST.into()
        } else {
            Ipv6Addr::LOCALHOST.into()
        };
        u16::from_str_radix(port, 16).ok().filter(|port| *port != 0).map(|port| (port, ip))
    })
}

#[cfg(any(windows, test))]
fn netstat_listeners(text: &str) -> BTreeMap<u32, Vec<(u16, IpAddr)>> {
    let sockets = text.lines().filter_map(|line| {
        let mut fields = line.split_whitespace();
        let protocol = fields.next()?;
        let local = fields.next()?;
        let peer = fields.next()?;
        let _state = fields.next()?;
        let pid = fields.next()?.parse::<u32>().ok()?;
        if protocol != "TCP" || !matches!(peer, "0.0.0.0:0" | "[::]:0") || pid == 0 {
            return None;
        }
        Some((pid, local_port(local, None)?))
    });
    let mut listeners = BTreeMap::<_, Vec<_>>::new();
    for (pid, port) in sockets {
        listeners.entry(pid).or_default().push(port);
    }
    listeners
}

#[cfg(any(windows, test))]
fn ports_in_project(
    listeners: BTreeMap<u32, Vec<(u16, IpAddr)>>,
    root: &Path,
    action_pids: &[u32],
    canonical_cwds: &BTreeMap<u32, PathBuf>,
) -> BTreeMap<u16, IpAddr> {
    listeners
        .into_iter()
        .filter(|(pid, _)| {
            match canonical_cwds.get(pid) {
                Some(cwd) => cwd.starts_with(root),
                None => action_pids.contains(pid),
            }
        })
        .flat_map(|(_, ports)| ports)
        .collect()
}

#[cfg(windows)]
mod windows_cwd {
    use std::ffi::{c_void, OsString};
    use std::os::windows::{
        ffi::OsStringExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    };
    use std::path::PathBuf;
    #[cfg(target_pointer_width = "64")]
    use windows_sys::Wdk::System::Threading::ProcessWow64Information;
    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    use windows_sys::Win32::{
        Foundation::HANDLE,
        System::{
            Diagnostics::Debug::ReadProcessMemory,
            Threading::{
                OpenProcess, PROCESS_BASIC_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION,
                PROCESS_VM_READ,
            },
        },
    };

    pub(super) fn read(pid: u32) -> Option<PathBuf> {
        let raw =
            unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid) };
        if raw.is_null() {
            return None;
        }
        // OpenProcess returned an owned handle; keep it alive for every read.
        let process = unsafe { OwnedHandle::from_raw_handle(raw) };
        let raw = process.as_raw_handle();
        #[cfg(target_pointer_width = "64")]
        {
            let mut peb32 = 0usize;
            // ProcessWow64Information writes one pointer-sized value.
            let status = unsafe {
                NtQueryInformationProcess(
                    raw,
                    ProcessWow64Information,
                    std::ptr::from_mut(&mut peb32).cast(),
                    size_of_val(&peb32) as u32,
                    std::ptr::null_mut(),
                )
            };
            if status < 0 {
                return None;
            }
            if peb32 != 0 {
                return read_directory(raw, peb32, size_of::<u32>());
            }
        }
        let mut basic = PROCESS_BASIC_INFORMATION::default();
        let status = unsafe {
            NtQueryInformationProcess(
                raw,
                ProcessBasicInformation,
                std::ptr::from_mut(&mut basic).cast(),
                size_of_val(&basic) as u32,
                std::ptr::null_mut(),
            )
        };
        if status < 0 {
            return None;
        }
        read_directory(raw, basic.PebBaseAddress as usize, size_of::<usize>())
    }

    fn read_directory(process: HANDLE, peb: usize, pointer_size: usize) -> Option<PathBuf> {
        // PEB.ProcessParameters follows the initial flags and three pointers.
        // RTL_USER_PROCESS_PARAMETERS.CurrentDirectory.DosPath starts after the header
        // and console/standard handles (phnt ntpebteb.h, ntrtl.h, ntwow64.h).
        let mut parameters = [0; size_of::<usize>()];
        let parameters = &mut parameters[..pointer_size];
        if peb == 0 || !read_memory(process, peb.checked_add(4 * pointer_size)?, parameters) {
            return None;
        }
        let parameters = read_pointer(parameters);
        let mut directory = [0; 2 * size_of::<usize>()];
        let directory = &mut directory[..2 * pointer_size];
        if parameters == 0
            || !read_memory(
                process,
                parameters.checked_add(0x10 + 5 * pointer_size)?,
                directory,
            )
        {
            return None;
        }
        // UNICODE_STRING contains byte lengths followed by an aligned pointer.
        let length = u16::from_le_bytes([directory[0], directory[1]]) as usize;
        let capacity = u16::from_le_bytes([directory[2], directory[3]]) as usize;
        let address = read_pointer(&directory[pointer_size..]);
        if address == 0 || length == 0 || length > capacity || length % 2 != 0 {
            return None;
        }
        let mut bytes = vec![0; length];
        if !read_memory(process, address, &mut bytes) {
            return None;
        }
        let wide: Vec<_> = bytes
            .chunks_exact(2)
            .map(|s| u16::from_le_bytes([s[0], s[1]]))
            .collect();
        let cwd = PathBuf::from(OsString::from_wide(&wide));
        cwd.is_absolute().then_some(cwd)
    }

    fn read_pointer(bytes: &[u8]) -> usize {
        let mut address = [0; size_of::<usize>()];
        address[..bytes.len()].copy_from_slice(bytes);
        usize::from_le_bytes(address)
    }

    fn read_memory(process: HANDLE, address: usize, bytes: &mut [u8]) -> bool {
        let mut read = 0;
        // Only the local output is dereferenced here. Windows checks the remote address.
        let ok = unsafe {
            ReadProcessMemory(
                process,
                address as *const c_void,
                bytes.as_mut_ptr().cast(),
                bytes.len(),
                &mut read,
            )
        };
        ok != 0 && read == bytes.len()
    }
}

#[cfg(any(target_os = "macos", windows, test))]
fn local_port(address: &str, socket_type: Option<&str>) -> Option<(u16, IpAddr)> {
    let (host, port) = address.rsplit_once(':')?;
    let ip = match host {
        "*" if socket_type == Some("IPv6") => Ipv6Addr::LOCALHOST.into(),
        "*" | "0.0.0.0" | "127.0.0.1" => Ipv4Addr::LOCALHOST.into(),
        "[::]" | "[::1]" => Ipv6Addr::LOCALHOST.into(),
        _ => return None,
    };
    port.parse().ok().filter(|port| *port != 0).map(|port| (port, ip))
}

#[cfg(any(windows, test))]
fn is_only_lsof_warnings(text: &str) -> bool {
    let mut in_warning = false;
    for raw in text.lines() {
        let line = raw.trim_end();
        if line.is_empty() {
            continue;
        }
        if line.starts_with("lsof: WARNING:") {
            in_warning = true;
        } else if line.trim() == "Output information may be incomplete." {
            in_warning = false;
        } else if in_warning && raw.starts_with([' ', '\t']) {
            // Continuation of the preceding lsof warning.
        } else {
            return false;
        }
    }
    true
}

#[cfg(any(windows, test))]
fn accept_lsof_wsl_output(output: crate::agent::location::WslOutput) -> Result<Vec<u8>, String> {
    if output.code == Some(0) {
        return Ok(output.stdout);
    }
    // lsof exits 1 both for no matches and when non-fatal mount warnings occurred.
    if output.code == Some(1) {
        let stderr = crate::agent::location::decode_wsl_text(&output.stderr);
        let check = if stderr.trim().is_empty() {
            crate::agent::location::decode_wsl_text(&output.stdout)
        } else {
            stderr
        };
        if is_only_lsof_warnings(&check) {
            return Ok(output.stdout);
        }
    }
    Err(crate::agent::location::wsl_error_message(&output))
}

#[cfg(any(target_os = "macos", windows, test))]
fn lsof_ports(
    root: &Path,
    run: impl Fn(&[&str]) -> Result<Vec<u8>, String>,
) -> Result<BTreeMap<u16, IpAddr>, String> {
    // 条件は「待ち受け中の TCP」または「作業フォルダ」。WSL への接続を1回で済ませる。
    let output = run(&["-nP", "-iTCP", "-sTCP:LISTEN", "-d", "cwd", "-Fpftn"])?;
    let mut ports = BTreeMap::new();
    let mut listening = Vec::new();
    let mut in_project = false;
    let mut is_cwd = false;
    let mut socket_type = None;
    for line in String::from_utf8_lossy(&output).lines() {
        let Some((field, value)) = line.split_at_checked(1) else { continue };
        match field {
            "p" => {
                if in_project {
                    ports.extend(listening.drain(..));
                }
                listening.clear();
                in_project = false;
            }
            "f" => {
                is_cwd = value == "cwd";
                socket_type = None;
            }
            "t" => socket_type = Some(value),
            "n" if is_cwd => in_project = Path::new(value).starts_with(root),
            "n" => listening.extend(local_port(value, socket_type)),
            _ => {}
        }
    }
    if in_project {
        ports.extend(listening);
    }
    Ok(ports)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_names_are_dns_labels() {
        assert_eq!(dns_label("feature/Login_Form").as_deref(), Some("feature-login-form"));
        assert_eq!(dns_label("--x--").as_deref(), Some("x"));
        assert_eq!(dns_label("日本語"), None);
        assert_eq!(dns_label(&"a".repeat(80)).unwrap().len(), 63);
        assert_eq!(named_url("fix-a", 4100), "http://fix-a.localhost:4100");
    }

    #[test]
    fn each_worktree_keeps_its_own_port() {
        let home = tempfile::tempdir().unwrap();
        let first = assigned_port_with(home.path(), "native:/a", |_| true).unwrap();
        let second = assigned_port_with(home.path(), "native:/b", |_| true).unwrap();
        assert_eq!((first, second), (PORT_FIRST, PORT_FIRST + 1));
        assert_eq!(assigned_port_with(home.path(), "native:/a", |_| false).unwrap(), first);
        let busy = assigned_port_with(home.path(), "native:/c", |port| port != PORT_FIRST + 2).unwrap();
        assert_eq!(busy, PORT_FIRST + 3);
    }

    #[test]
    fn linked_worktrees_get_port_env_and_the_main_checkout_does_not() {
        use crate::agent::location::Location;
        let run = |dir: &Path, args: &[&str]| {
            let out = std::process::Command::new("git").args(args).current_dir(dir).output().unwrap();
            assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        };
        let root = tempfile::tempdir().unwrap();
        let repo = root.path().join("repo");
        std::fs::create_dir(&repo).unwrap();
        run(&repo, &["init", "-q", "-b", "main"]);
        run(&repo, &["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-q", "--allow-empty", "-m", "i"]);
        let linked = root.path().join("linked");
        run(&repo, &["worktree", "add", "-q", "-b", "feature/Dev", linked.to_str().unwrap()]);
        let home = tempfile::tempdir().unwrap();
        let main = ProjectDirectory::new(&repo, Location::Native).unwrap();
        let other = ProjectDirectory::new(&linked, Location::Native).unwrap();
        assert!(project_env(home.path(), &main).is_empty());
        std::fs::create_dir(repo.join("pkg")).unwrap();
        let sub = ProjectDirectory::new(&repo.join("pkg"), Location::Native).unwrap();
        assert!(project_env(home.path(), &sub).is_empty());
        assert_eq!(worktree_name(&other).as_deref(), Some("feature-dev"));
        let env = project_env(home.path(), &other);
        assert!(env.contains(&("PORT".into(), assigned_port(home.path(), &other).unwrap().to_string())));
        assert!(env.contains(&("HISYOCODE_HOST".into(), "feature-dev.localhost".into())));
        std::fs::create_dir(linked.join("pkg")).unwrap();
        let linked_sub = ProjectDirectory::new(&linked.join("pkg"), Location::Native).unwrap();
        assert_eq!(assigned_port(home.path(), &linked_sub).unwrap(), assigned_port(home.path(), &other).unwrap());
    }

    #[test]
    fn linux_listening_ports_require_an_owned_inode_and_local_binding() {
        let table = "  0: 0100007F:1435 00000000:0000 0A 00 00 0 1000 0 101\n\
                       1: 00000000:0BB8 00000000:0000 01 00 00 0 1000 0 102\n\
                       2: 00000000:1F90 00000000:0000 0A 00 00 0 1000 0 103\n\
                       3: 0200000A:0050 00000000:0000 0A 00 00 0 1000 0 101";
        let inodes = ["101".into(), "102".into()].into_iter().collect();
        assert_eq!(proc_ports(table, &inodes).collect::<Vec<_>>(), [(5173, Ipv4Addr::LOCALHOST.into())]);
    }

    #[test]
    fn windows_listening_ports_include_manual_servers_only_in_project() {
        let table = "TCP 127.0.0.1:4173 0.0.0.0:0 LISTENING 7\n\
                     TCP 0.0.0.0:8080 0.0.0.0:0 LISTENING 8\n\
                     TCP 127.0.0.1:9999 127.0.0.1:1234 ESTABLISHED 7\n\
                     TCP [::]:3000 [::]:0 LISTENING 7\n\
                     TCP [::1]:3001 [::]:0 LISTENING 9\n\
                     TCP 127.0.0.1:3002 0.0.0.0:0 LISTENING 10\n\
                     TCP 127.0.0.1:3003 0.0.0.0:0 LISTENING 11";
        let root = Path::new("workspace").join("project");
        let cwds = BTreeMap::from([
            (7, root.join("web")),
            (8, root.with_file_name("project-other")),
            (9, root.clone()),
        ]);
        assert_eq!(
            ports_in_project(netstat_listeners(table), &root, &[], &cwds),
            BTreeMap::from([
                (3000, Ipv6Addr::LOCALHOST.into()),
                (3001, Ipv6Addr::LOCALHOST.into()),
                (4173, Ipv4Addr::LOCALHOST.into()),
            ]),
        );
        assert_eq!(
            ports_in_project(netstat_listeners(table), &root, &[8, 11], &cwds),
            BTreeMap::from([
                (3000, Ipv6Addr::LOCALHOST.into()),
                (3001, Ipv6Addr::LOCALHOST.into()),
                (3003, Ipv4Addr::LOCALHOST.into()),
                (4173, Ipv4Addr::LOCALHOST.into()),
            ]),
        );
    }

    #[test]
    fn lsof_ports_match_listeners_to_the_project_in_one_call() {
        let calls = std::cell::Cell::new(0);
        let ports = lsof_ports(Path::new("/work/app"), |_| {
            calls.set(calls.get() + 1);
            Ok(concat!(
                "p10\nfcwd\ntDIR\nn/work/app/web\nf20\ntIPv4\nn127.0.0.1:5173\nf21\ntIPv6\nn[::1]:5174\n",
                "p11\nfcwd\ntDIR\nn/work/other\nf5\ntIPv4\nn*:8080\n",
                "p12\nfcwd\ntunknown\nn/proc/12/cwd (readlink: Permission denied)\n",
                "p13\nfcwd\ntDIR\nn/work/app\n",
                "p14\nf5\ntIPv4\nn*:9090\n",
                "p15\nfcwd\ntDIR\nn/work/app\nf7\ntIPv4\nn*:3000\n",
            ).as_bytes().to_vec())
        }).unwrap();
        assert_eq!(calls.get(), 1);
        assert_eq!(ports.into_keys().collect::<Vec<_>>(), [3000, 5173, 5174]);
    }

    #[test]
    fn accept_lsof_wsl_output_allows_only_empty_or_warning_exit_one() {
        use crate::agent::location::WslOutput;
        let utf16 = |s: &str| {
            let mut out = vec![0xFF, 0xFE];
            for unit in s.encode_utf16() {
                out.extend_from_slice(&unit.to_le_bytes());
            }
            out
        };

        assert_eq!(
            accept_lsof_wsl_output(WslOutput {
                code: Some(0),
                stdout: b"p1\nn*:5173\n".to_vec(),
                stderr: Vec::new(),
            }),
            Ok(b"p1\nn*:5173\n".to_vec()),
        );
        assert_eq!(
            accept_lsof_wsl_output(WslOutput {
                code: Some(1),
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
            Ok(Vec::new()),
        );
        let warnings = concat!(
            "lsof: WARNING: can't stat() overlay file system /var/lib/docker/overlay2/a\n",
            "\tOutput information may be incomplete.\n",
            "lsof: WARNING: can't stat() nsfs file system /run/docker/netns/default\n",
            "  detail line\n",
            "  Output information may be incomplete.\n",
        )
        .as_bytes();
        assert_eq!(
            accept_lsof_wsl_output(WslOutput {
                code: Some(1),
                stdout: b"p12\nn127.0.0.1:3000\n".to_vec(),
                stderr: warnings.to_vec(),
            }),
            Ok(b"p12\nn127.0.0.1:3000\n".to_vec()),
        );
        let wsl_err = accept_lsof_wsl_output(WslOutput {
            code: Some(1),
            stdout: utf16("Wsl/Service/CreateInstance/MountVhd/HCS/0x80070002\r\n"),
            stderr: Vec::new(),
        })
        .unwrap_err();
        assert!(wsl_err.contains("Wsl/Service/CreateInstance"), "{wsl_err}");
        assert!(accept_lsof_wsl_output(WslOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: b"bash: lsof: command not found\n".to_vec(),
        })
        .is_err());
        assert!(accept_lsof_wsl_output(WslOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: b"  stray indented error\n".to_vec(),
        })
        .is_err());
        assert!(accept_lsof_wsl_output(WslOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: b"lsof: WARNING: x\nOutput information may be incomplete.\n  unexpected error\n".to_vec(),
        })
        .is_err());
        assert_eq!(
            accept_lsof_wsl_output(WslOutput {
                code: Some(2),
                stdout: Vec::new(),
                stderr: Vec::new(),
            }),
            Err("exit 2".to_owned()),
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_process_cwd_matches_current_directory() {
        let process_cwd = windows_cwd::read(std::process::id())
            .unwrap()
            .canonicalize()
            .unwrap();
        assert_eq!(
            process_cwd,
            std::env::current_dir().unwrap().canonicalize().unwrap()
        );
    }
}
