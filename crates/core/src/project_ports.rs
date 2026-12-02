//! Read local listening sockets and attribute them to the selected project.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
#[cfg(any(target_os = "macos", windows, test))]
use std::path::Path;
#[cfg(any(windows, test))]
use std::path::PathBuf;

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

pub fn listening(project: &ProjectDirectory, action_pids: &[u32]) -> Result<BTreeSet<u16>, String> {
    Ok(listeners(project, action_pids)?.into_keys().collect())
}

pub fn listeners(project: &ProjectDirectory, action_pids: &[u32]) -> Result<BTreeMap<u16, IpAddr>, String> {
    #[cfg(target_os = "linux")]
    {
        let _ = action_pids;
        let root = crate::project_files::filesystem_root(project)?;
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
        let root = crate::project_files::filesystem_root(project)?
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
                use crate::agent::location::{capture_wsl, validate_distro};
                validate_distro(distro).map_err(|err| err.to_string())?;
                let argv = ["-d", distro, "--exec", "lsof"]
                    .into_iter()
                    .chain(args.iter().copied())
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                // lsof reports no matches with exit 1, also used for an empty listener list.
                match capture_wsl(&argv) {
                    Ok(output) => Ok(output),
                    Err(crate::agent::location::LocationError::Spawn(ref detail))
                        if matches!(
                            detail.as_str(),
                            "exit exit status: 1" | "exit exit code: 1"
                        ) =>
                    {
                        Ok(Vec::new())
                    }
                    Err(err) => Err(err.to_string()),
                }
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

#[cfg(any(target_os = "macos", windows))]
fn lsof_ports(
    root: &Path,
    run: impl Fn(&[&str]) -> Result<Vec<u8>, String>,
) -> Result<BTreeMap<u16, IpAddr>, String> {
    let output = run(&["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpftn"])?;
    let mut listeners: BTreeMap<&str, Vec<(u16, IpAddr)>> = BTreeMap::new();
    let mut current = "";
    let mut socket_type = None;
    let text = String::from_utf8_lossy(&output);
    for line in text.lines() {
        if let Some(pid) = line.strip_prefix('p') {
            current = pid;
        } else if line.starts_with('f') {
            socket_type = None;
        } else if let Some(kind) = line.strip_prefix('t') {
            socket_type = Some(kind);
        } else if let Some(port) = line.strip_prefix('n').and_then(|addr| local_port(addr, socket_type)) {
            listeners.entry(current).or_default().push(port);
        }
    }
    if listeners.is_empty() {
        return Ok(BTreeMap::new());
    }
    let pids = listeners.keys().copied().collect::<Vec<_>>().join(",");
    let output = run(&["-a", "-p", &pids, "-d", "cwd", "-Fpn"])?;
    let mut current = "";
    let mut ports = BTreeMap::new();
    for line in String::from_utf8_lossy(&output).as_ref().lines() {
        if let Some(pid) = line.strip_prefix('p') {
            current = pid;
        } else if let Some(cwd) = line.strip_prefix('n') {
            if Path::new(cwd).starts_with(root) {
                ports.extend(listeners.get(current).into_iter().flatten().copied());
            }
        }
    }
    Ok(ports)
}

#[cfg(test)]
mod tests {
    use super::*;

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
