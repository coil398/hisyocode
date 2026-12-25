use super::*;

/// Windows can share a listening TCP port. Check the owner of this exact
/// loopback connection before writing to it.
#[cfg(windows)]
pub fn tcp_peer_owned_by(stream: &std::net::TcpStream, pid: u32) -> std::io::Result<bool> {
    use std::{io, mem, net::SocketAddr};
    use windows_sys::Win32::Foundation::ERROR_INSUFFICIENT_BUFFER;
    use windows_sys::Win32::NetworkManagement::IpHelper::{
        GetExtendedTcpTable, MIB_TCPROW_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
        MIB_TCP_STATE_ESTAB, TCP_TABLE_OWNER_PID_CONNECTIONS,
    };
    use windows_sys::Win32::Networking::WinSock::AF_INET;

    let (SocketAddr::V4(client), SocketAddr::V4(server)) = (stream.local_addr()?, stream.peer_addr()?) else {
        return Ok(false);
    };
    const ROWS_OFFSET: usize = mem::offset_of!(MIB_TCPTABLE_OWNER_PID, table);
    let mut words = vec![0u32; 1024];
    let rows = loop {
        let mut bytes = (words.len() * mem::size_of::<u32>()) as u32;
        // The array is DWORD-aligned and its size is passed in bytes.
        let status = unsafe {
            GetExtendedTcpTable(words.as_mut_ptr().cast(), &mut bytes, 0, AF_INET.into(), TCP_TABLE_OWNER_PID_CONNECTIONS, 0)
        };
        match status {
            0 => {
                let buffer_size = (bytes as usize).min(words.len() * mem::size_of::<u32>());
                let capacity = buffer_size.saturating_sub(ROWS_OFFSET) / mem::size_of::<MIB_TCPROW_OWNER_PID>();
                let count = (words[0] as usize).min(capacity);
                // The API returned count complete MIB_TCPROW_OWNER_PID rows.
                break unsafe {
                    let first = words.as_ptr().cast::<u8>().add(ROWS_OFFSET).cast::<MIB_TCPROW_OWNER_PID>();
                    std::slice::from_raw_parts(first, count)
                };
            }
            ERROR_INSUFFICIENT_BUFFER => words.resize((bytes as usize).div_ceil(mem::size_of::<u32>()), 0),
            error => return Err(io::Error::from_raw_os_error(error as i32)),
        }
    };
    Ok(rows.iter().any(|row| {
        row.dwOwningPid == pid && row.dwState == MIB_TCP_STATE_ESTAB as u32
            && row.dwLocalAddr == u32::from_ne_bytes(server.ip().octets())
            && row.dwLocalPort as u16 == server.port().to_be()
            && row.dwRemoteAddr == u32::from_ne_bytes(client.ip().octets())
            && row.dwRemotePort as u16 == client.port().to_be()
    }))
}

#[cfg(target_os = "macos")]
pub fn listen_ips() -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let raw = cmd("ifconfig").output().map_err(|error| error.to_string())?;
    for line in String::from_utf8_lossy(&raw.stdout).lines() {
        let t = line.trim();
        if !t.starts_with("inet ") {
            continue;
        }
        let ip = t.split_whitespace().nth(1).unwrap_or("");
        if ip.is_empty() || ip.starts_with("127.") || ip.contains(':') {
            continue;
        }
        if !out.iter().any(|x: &String| x == ip) {
            out.push(ip.into());
        }
    }
    Ok(out)
}

#[cfg(target_os = "linux")]
pub fn listen_ips() -> Result<Vec<String>, String> {
    let mut out: Vec<String> = Vec::new();
    let push = |out: &mut Vec<String>, ip: &str| {
        if !ip.is_empty()
            && !ip.starts_with("127.")
            && !ip.contains(':')
            && !out.iter().any(|x| x == ip)
        {
            out.push(ip.to_string());
        }
    };
    let hostname = cmd("hostname").arg("-I").output();
    if let Ok(o) = &hostname {
        for ip in String::from_utf8_lossy(&o.stdout).split_whitespace() {
            push(&mut out, ip);
        }
    }
    if out.is_empty() {
        let o = match cmd("ip").args(["-o", "-4", "addr", "show", "scope", "global"]).output() {
            Ok(o) => o,
            Err(_) if hostname.is_ok() => return Ok(out),
            Err(error) => return Err(error.to_string()),
        };
        for line in String::from_utf8_lossy(&o.stdout).lines() {
            let mut it = line.split_whitespace();
            while let Some(tok) = it.next() {
                if tok == "inet" {
                    if let Some(addr) = it.next() {
                        push(&mut out, addr.split('/').next().unwrap_or(""));
                    }
                    break;
                }
            }
        }
    }
    Ok(out)
}

#[cfg(windows)]
pub fn listen_ips() -> Result<Vec<String>, String> {
    use windows_sys::Win32::{
        Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_NO_DATA},
        NetworkManagement::{
            IpHelper::{GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH, GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST},
            Ndis::IfOperStatusUp,
        },
        Networking::WinSock::{AF_INET, SOCKADDR_IN},
    };

    let mut bytes = 15 * 1024u32;
    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    for _ in 0..2 {
        let mut buffer = vec![0u64; (bytes as usize).div_ceil(size_of::<u64>())];
        let head = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // The API writes the adapter and address chains into this aligned buffer.
        let status = unsafe { GetAdaptersAddresses(AF_INET.into(), flags, std::ptr::null(), head, &mut bytes) };
        if status == ERROR_BUFFER_OVERFLOW { continue; }
        if status == ERROR_NO_DATA { return Ok(Vec::new()); }
        if status != 0 { return Err(std::io::Error::from_raw_os_error(status as i32).to_string()); }
        let mut ips = Vec::new();
        let mut next = head;
        // These pointers stay valid until buffer is dropped.
        while let Some(adapter) = unsafe { next.as_ref() } {
            next = adapter.Next;
            if adapter.OperStatus != IfOperStatusUp { continue; }
            let mut address = adapter.FirstUnicastAddress;
            while let Some(row) = unsafe { address.as_ref() } {
                address = row.Next;
                if row.Address.iSockaddrLength < size_of::<SOCKADDR_IN>() as i32 { continue; }
                let Some(ipv4) = (unsafe { row.Address.lpSockaddr.cast::<SOCKADDR_IN>().as_ref() }) else { continue; };
                if ipv4.sin_family != AF_INET { continue; }
                let ip = std::net::Ipv4Addr::from(unsafe { ipv4.sin_addr.S_un.S_addr }.to_ne_bytes());
                if !ip.is_loopback() && !ip.is_unspecified() && !ips.contains(&ip) { ips.push(ip); }
            }
        }
        return Ok(ips.into_iter().map(|ip| ip.to_string()).collect());
    }
    Err("ネットワークの一覧を読めませんでした".into())
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
pub fn listen_ips() -> Result<Vec<String>, String> { Ok(Vec::new()) }

pub fn tailscale_bin() -> Option<std::path::PathBuf> {
    for p in [
        "tailscale",
        "/Applications/Tailscale.app/Contents/MacOS/Tailscale",
        "/usr/local/bin/tailscale",
        "/opt/homebrew/bin/tailscale",
    ] {
        let path = std::path::PathBuf::from(p);
        if p.contains('/') {
            if path.is_file() {
                return Some(path);
            }
        } else {
            let ok = cmd(p)
                .arg("version")
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ok {
                return Some(path);
            }
        }
    }
    #[cfg(windows)]
    if let Some(path) = std::env::var_os("ProgramFiles")
        .map(|dir| std::path::PathBuf::from(dir).join("Tailscale/tailscale.exe"))
        .filter(|path| path.is_file())
    {
        return Some(path);
    }
    None
}
