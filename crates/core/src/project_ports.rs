//! Read local listening sockets and attribute them to the selected project.

use std::collections::BTreeSet;
#[cfg(any(target_os = "macos", windows))]
use std::path::Path;

use crate::terminal::ProjectDirectory;

pub fn listening(project: &ProjectDirectory, action_pids: &[u32]) -> Result<BTreeSet<u16>, String> {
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
        Ok(proc_ports(&tcp, &inodes)
            .chain(proc_ports(&tcp6, &inodes))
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
        if action_pids.is_empty() {
            return Ok(BTreeSet::new());
        }
        let out = crate::sys::cmd("netstat.exe")
            .args(["-ano"])
            .output()
            .map_err(|err| err.to_string())?;
        if !out.status.success() {
            return Err(String::from_utf8_lossy(&out.stderr).trim().into());
        }
        Ok(netstat_ports(
            &String::from_utf8_lossy(&out.stdout),
            action_pids,
        ))
    }
}

#[cfg(any(target_os = "linux", test))]
fn proc_ports<'a>(
    text: &'a str,
    project_inodes: &'a BTreeSet<String>,
) -> impl Iterator<Item = u16> + 'a {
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
        u16::from_str_radix(port, 16).ok().filter(|port| *port != 0)
    })
}

#[cfg(any(windows, test))]
fn netstat_ports(text: &str, pids: &[u32]) -> BTreeSet<u16> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let protocol = fields.next()?;
            let local = fields.next()?;
            let peer = fields.next()?;
            let _state = fields.next()?;
            let pid = fields.next()?.parse::<u32>().ok()?;
            if protocol != "TCP" || !matches!(peer, "0.0.0.0:0" | "[::]:0") || !pids.contains(&pid)
            {
                return None;
            }
            local_port(local)
        })
        .collect()
}

#[cfg(any(target_os = "macos", windows, test))]
fn local_port(address: &str) -> Option<u16> {
    let (host, port) = address.rsplit_once(':')?;
    if !matches!(host, "*" | "0.0.0.0" | "127.0.0.1" | "[::]" | "[::1]") {
        return None;
    }
    port.parse().ok().filter(|port| *port != 0)
}

#[cfg(any(target_os = "macos", windows))]
fn lsof_ports(
    root: &Path,
    run: impl Fn(&[&str]) -> Result<Vec<u8>, String>,
) -> Result<BTreeSet<u16>, String> {
    use std::collections::BTreeMap;
    let output = run(&["-nP", "-iTCP", "-sTCP:LISTEN", "-Fpn"])?;
    let mut listeners: BTreeMap<&str, BTreeSet<u16>> = BTreeMap::new();
    let mut current = "";
    let text = String::from_utf8_lossy(&output);
    for line in text.lines() {
        if let Some(pid) = line.strip_prefix('p') {
            current = pid;
        } else if let Some(port) = line.strip_prefix('n').and_then(local_port) {
            listeners.entry(current).or_default().insert(port);
        }
    }
    if listeners.is_empty() {
        return Ok(BTreeSet::new());
    }
    let pids = listeners.keys().copied().collect::<Vec<_>>().join(",");
    let output = run(&["-a", "-p", &pids, "-d", "cwd", "-Fpn"])?;
    let mut current = "";
    let mut ports = BTreeSet::new();
    for line in String::from_utf8_lossy(&output).as_ref().lines() {
        if let Some(pid) = line.strip_prefix('p') {
            current = pid;
        } else if let Some(cwd) = line.strip_prefix('n') {
            if Path::new(cwd).starts_with(root) {
                ports.extend(listeners.get(current).into_iter().flatten());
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
        assert_eq!(proc_ports(table, &inodes).collect::<Vec<_>>(), [5173]);
    }

    #[test]
    fn windows_listening_ports_require_a_project_pid_and_wildcard_peer() {
        let table = "TCP 127.0.0.1:4173 0.0.0.0:0 LISTENING 7\n\
                     TCP 0.0.0.0:8080 0.0.0.0:0 LISTENING 8\n\
                     TCP 127.0.0.1:9999 127.0.0.1:1234 ESTABLISHED 7\n\
                     TCP [::]:3000 [::]:0 LISTENING 7";
        assert_eq!(
            netstat_ports(table, &[7]),
            [3000, 4173].into_iter().collect()
        );
    }
}
