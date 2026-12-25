//! Process resolution: map a local `(ip, port)` endpoint to the owning PID and
//! executable name.
//!
//! Ported from ProxyBridge's `get_process_id_from_connection` /
//! `get_process_id_from_udp_connection` (via `GetExtendedTcpTable` /
//! `GetExtendedUdpTable`) and `get_process_name_from_pid` (via `OpenProcess` +
//! `QueryFullProcessImageNameW`).

// The table-class enums (`TCP_TABLE_CLASS` / `UDP_TABLE_CLASS`) are passed
// through a shared `i32` closure param and transmuted back at each call site;
// the two differ so a single annotated target type cannot be given.
#![allow(clippy::missing_transmute_annotations)]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use windows::Win32::Foundation::{
    CloseHandle, ERROR_INSUFFICIENT_BUFFER, FILETIME, GetLastError, HANDLE, NO_ERROR,
};
use windows::Win32::NetworkManagement::IpHelper::{
    GetExtendedTcpTable, GetExtendedUdpTable, MIB_TCP6TABLE_OWNER_PID, MIB_TCPTABLE_OWNER_PID,
    MIB_UDP6TABLE_OWNER_PID, MIB_UDPTABLE_OWNER_PID, TCP_TABLE_OWNER_PID_ALL, UDP_TABLE_OWNER_PID,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
    QueryFullProcessImageNameW,
};
use windows::core::PWSTR;

const FETCH_TABLE_MAX_RETRIES: usize = 4;
const MAX_PROCESS_CACHE_ENTRIES: usize = 1024;

#[derive(Clone)]
struct CachedProcess {
    creation_time: u64,
    path: String,
}

static PROCESS_CACHE: LazyLock<Mutex<HashMap<u32, CachedProcess>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Convert an IP-Helper table `dwLocalPort` field (network byte order stored in
/// the low 16 bits) to a host-order port. Equivalent to `ntohs((UINT16)field)`.
#[inline]
fn table_port_to_host(dw_local_port: u32) -> u16 {
    ((dw_local_port & 0xFFFF) as u16).swap_bytes()
}

/// Key an IPv4 address the same way the IP-Helper table stores `dwLocalAddr`
/// (the four address octets in memory order).
#[inline]
fn ipv4_table_key(ip: Ipv4Addr) -> u32 {
    u32::from_le_bytes(ip.octets())
}

/// Resolve the PID that owns the given flow endpoints, or `None` if not found.
pub fn resolve_pid(local: SocketAddr, remote: SocketAddr, is_udp: bool) -> Option<u32> {
    match local.ip() {
        IpAddr::V4(local_v4) => {
            if is_udp {
                resolve_pid_udp_v4(local_v4, local.port())
            } else {
                let remote_v4 = match remote.ip() {
                    IpAddr::V4(addr) => Some((addr, remote.port())),
                    IpAddr::V6(_) => None,
                };
                resolve_pid_tcp_v4(local_v4, local.port(), remote_v4)
            }
        }
        IpAddr::V6(local_v6) => {
            if is_udp {
                resolve_pid_udp_v6(local_v6, local.port())
            } else {
                let remote_v6 = match remote.ip() {
                    IpAddr::V6(addr) => Some((addr, remote.port())),
                    IpAddr::V4(_) => None,
                };
                resolve_pid_tcp_v6(local_v6, local.port(), remote_v6)
            }
        }
    }
}

/// Fetch a variable-length IP-Helper owner-PID table into an aligned buffer,
/// retrying with headroom when the table grows between sizing and fill.
fn fetch_table<F>(family: u16, table_class: i32, mut fetch: F) -> Option<Vec<u64>>
where
    F: FnMut(Option<*mut c_void>, *mut u32, u32, i32) -> u32,
{
    let mut size: u32 = 0;
    let initial_rc = fetch(None, &mut size, family as u32, table_class);
    if initial_rc != ERROR_INSUFFICIENT_BUFFER.0 {
        return None;
    }

    for _attempt in 0..FETCH_TABLE_MAX_RETRIES {
        let padded_bytes = (size as usize)
            .saturating_add(size as usize / 8)
            .saturating_add(1024);
        // IP-Helper rows contain 32/64-bit fields. A Vec<u8> has alignment 1
        // and casting its pointer to a MIB table pointer would be unsound.
        let mut buf = vec![0u64; padded_bytes.div_ceil(std::mem::size_of::<u64>())];
        let mut capacity = (buf.len() * std::mem::size_of::<u64>()) as u32;
        let rc = fetch(
            Some(buf.as_mut_ptr() as *mut c_void),
            &mut capacity,
            family as u32,
            table_class,
        );
        if rc == NO_ERROR.0 {
            return Some(buf);
        }
        if rc != ERROR_INSUFFICIENT_BUFFER.0 {
            return None;
        }
        size = capacity;
    }
    None
}

fn resolve_pid_tcp_v4(
    ip: Ipv4Addr,
    port: u16,
    remote: Option<(Ipv4Addr, u16)>,
) -> Option<u32> {
    let buf = fetch_table(
        AF_INET.0,
        TCP_TABLE_OWNER_PID_ALL.0,
        |ptr, size, af, class| unsafe {
            GetExtendedTcpTable(
                ptr,
                size,
                false,
                af,
                std::mem::transmute::<i32, _>(class),
                0,
            )
        },
    )?;
    let local_key = ipv4_table_key(ip);
    let remote_key = remote.map(|(addr, remote_port)| (ipv4_table_key(addr), remote_port));
    // SAFETY: buffer was filled by GetExtendedTcpTable with this exact layout.
    unsafe {
        let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
        let rows = std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize);
        if let Some((expected_remote_addr, expected_remote_port)) = remote_key {
            for row in rows {
                if row.dwLocalAddr == local_key
                    && table_port_to_host(row.dwLocalPort) == port
                    && row.dwRemoteAddr == expected_remote_addr
                    && table_port_to_host(row.dwRemotePort) == expected_remote_port
                {
                    return Some(row.dwOwningPid);
                }
            }
        }
        for row in rows {
            if row.dwLocalAddr == local_key
                && table_port_to_host(row.dwLocalPort) == port
                && row.dwRemoteAddr == 0
                && row.dwRemotePort == 0
            {
                return Some(row.dwOwningPid);
            }
        }
    }
    None
}

fn resolve_pid_udp_v4(ip: Ipv4Addr, port: u16) -> Option<u32> {
    let buf = fetch_table(
        AF_INET.0,
        UDP_TABLE_OWNER_PID.0,
        |ptr, size, af, class| unsafe {
            GetExtendedUdpTable(
                ptr,
                size,
                false,
                af,
                std::mem::transmute::<i32, _>(class),
                0,
            )
        },
    )?;
    let key = ipv4_table_key(ip);
    // SAFETY: buffer was filled by GetExtendedUdpTable with this exact layout.
    unsafe {
        let table = &*(buf.as_ptr() as *const MIB_UDPTABLE_OWNER_PID);
        let rows = std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize);
        // Exact match first, then INADDR_ANY (0.0.0.0) bound sockets.
        for row in rows {
            if row.dwLocalAddr == key && table_port_to_host(row.dwLocalPort) == port {
                return Some(row.dwOwningPid);
            }
        }
        for row in rows {
            if row.dwLocalAddr == 0 && table_port_to_host(row.dwLocalPort) == port {
                return Some(row.dwOwningPid);
            }
        }
    }
    None
}

fn resolve_pid_tcp_v6(
    ip: Ipv6Addr,
    port: u16,
    remote: Option<(Ipv6Addr, u16)>,
) -> Option<u32> {
    let buf = fetch_table(
        AF_INET6.0,
        TCP_TABLE_OWNER_PID_ALL.0,
        |ptr, size, af, class| unsafe {
            GetExtendedTcpTable(
                ptr,
                size,
                false,
                af,
                std::mem::transmute::<i32, _>(class),
                0,
            )
        },
    )?;
    let local_octets = ip.octets();
    let any = [0u8; 16];
    let remote_key = remote.map(|(addr, remote_port)| (addr.octets(), remote_port));
    // SAFETY: buffer was filled by GetExtendedTcpTable with this exact layout.
    unsafe {
        let table = &*(buf.as_ptr() as *const MIB_TCP6TABLE_OWNER_PID);
        let rows = std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize);
        if let Some((expected_remote_addr, expected_remote_port)) = remote_key {
            for row in rows {
                if row.ucLocalAddr == local_octets
                    && table_port_to_host(row.dwLocalPort) == port
                    && row.ucRemoteAddr == expected_remote_addr
                    && table_port_to_host(row.dwRemotePort) == expected_remote_port
                {
                    return Some(row.dwOwningPid);
                }
            }
        }
        for row in rows {
            if row.ucLocalAddr == local_octets
                && table_port_to_host(row.dwLocalPort) == port
                && row.ucRemoteAddr == any
                && row.dwRemotePort == 0
            {
                return Some(row.dwOwningPid);
            }
        }
    }
    None
}

fn resolve_pid_udp_v6(ip: Ipv6Addr, port: u16) -> Option<u32> {
    let buf = fetch_table(
        AF_INET6.0,
        UDP_TABLE_OWNER_PID.0,
        |ptr, size, af, class| unsafe {
            GetExtendedUdpTable(
                ptr,
                size,
                false,
                af,
                std::mem::transmute::<i32, _>(class),
                0,
            )
        },
    )?;
    let octets = ip.octets();
    let any = [0u8; 16];
    // SAFETY: buffer was filled by GetExtendedUdpTable with this exact layout.
    unsafe {
        let table = &*(buf.as_ptr() as *const MIB_UDP6TABLE_OWNER_PID);
        let rows = std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize);
        // Exact match first, then unspecified (::) bound sockets.
        for row in rows {
            if row.ucLocalAddr == octets && table_port_to_host(row.dwLocalPort) == port {
                return Some(row.dwOwningPid);
            }
        }
        for row in rows {
            if row.ucLocalAddr == any && table_port_to_host(row.dwLocalPort) == port {
                return Some(row.dwOwningPid);
            }
        }
    }
    None
}

fn process_creation_time(handle: HANDLE) -> Option<u64> {
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: `handle` is a valid process handle opened with
    // `PROCESS_QUERY_LIMITED_INFORMATION` and all FILETIME pointers are live.
    unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).ok()? };
    Some((u64::from(creation.dwHighDateTime) << 32) | u64::from(creation.dwLowDateTime))
}

/// Resolve the full executable path for a PID and return it, using a bounded
/// cache keyed by `(pid, creation_time)` so PID reuse cannot return a stale path.
pub fn process_path(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    // SAFETY: handle is checked and always closed before returning.
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let creation_time = process_creation_time(handle);
        if let Some(created_at) = creation_time {
            let cache = PROCESS_CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = cache.get(&pid)
                && entry.creation_time == created_at
            {
                let cached_path = entry.path.clone();
                drop(cache);
                let _ = CloseHandle(handle);
                return Some(cached_path);
            }
        }

        // The usual path fits in 512 UTF-16 units; don't allocate 64 KiB for
        // every new flow. Retry when Windows reports a longer executable path.
        let mut path = None;
        for capacity in [512, 1024, 2048, 4096, 8192, 16384, 32768] {
            let mut buf = vec![0u16; capacity];
            let mut len = buf.len() as u32;
            match QueryFullProcessImageNameW(
                handle,
                PROCESS_NAME_WIN32,
                PWSTR(buf.as_mut_ptr()),
                &mut len,
            ) {
                Ok(()) if len > 0 => {
                    path = Some(String::from_utf16_lossy(&buf[..len as usize]));
                    break;
                }
                Err(_) if GetLastError() == ERROR_INSUFFICIENT_BUFFER => continue,
                _ => break,
            }
        }
        let _ = CloseHandle(handle);

        if let (Some(created_at), Some(resolved)) = (creation_time, path.as_ref()) {
            let mut cache = PROCESS_CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !cache.contains_key(&pid) && cache.len() >= MAX_PROCESS_CACHE_ENTRIES {
                let evict_count = MAX_PROCESS_CACHE_ENTRIES / 10;
                let stale_pids: Vec<u32> = cache.keys().take(evict_count).copied().collect();
                for stale_pid in stale_pids {
                    cache.remove(&stale_pid);
                }
            }
            cache.insert(
                pid,
                CachedProcess {
                    creation_time: created_at,
                    path: resolved.clone(),
                },
            );
        }
        path
    }
}

/// Resolve full executable paths for currently running protected process names.
///
/// WFP application identity is path-based rather than basename-based, so the
/// guard periodically refreshes from the process table. Processes that cannot
/// be opened are skipped; the ordinary TUN route remains the first line of
/// defense until a path can be resolved.
pub(crate) fn running_process_paths(protected_names: &HashSet<String>) -> Vec<PathBuf> {
    let snapshot = match unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) } {
        Ok(snapshot) => snapshot,
        Err(_) => return Vec::new(),
    };

    let mut paths = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };

    let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry) }.is_ok();
    while has_entry {
        let exe_len = entry
            .szExeFile
            .iter()
            .position(|ch| *ch == 0)
            .unwrap_or(entry.szExeFile.len());
        let exe_name = String::from_utf16_lossy(&entry.szExeFile[..exe_len]).to_ascii_lowercase();
        if protected_names.contains(&exe_name)
            && let Some(path) = process_path(entry.th32ProcessID)
        {
            paths.push(PathBuf::from(path));
        }
        has_entry = unsafe { Process32NextW(snapshot, &mut entry) }.is_ok();
    }

    let _ = unsafe { CloseHandle(snapshot) };
    paths.sort();
    paths.dedup();
    paths
}

/// Force pre-existing public IPv4 TCP browser connections to reconnect through
/// ACE's newly installed WinTun routes. WFP ALE connect filters protect new
/// connections but do not retroactively route an established socket.
pub(crate) fn reset_preexisting_browser_tcp(protected_processes: &[String]) {
    use std::collections::HashMap;
    use windows::Win32::NetworkManagement::IpHelper::{
        MIB_TCP_STATE_DELETE_TCB, MIB_TCPROW_LH, MIB_TCPROW_LH_0, SetTcpEntry,
        TCP_TABLE_OWNER_PID_CONNECTIONS,
    };

    let protected_names: HashSet<String> = protected_processes
        .iter()
        .map(|name| name.to_ascii_lowercase())
        .collect();
    let Some(buf) = fetch_table(
        AF_INET.0,
        TCP_TABLE_OWNER_PID_CONNECTIONS.0,
        |ptr, size, af, class| unsafe {
            GetExtendedTcpTable(
                ptr,
                size,
                false,
                af,
                std::mem::transmute::<i32, _>(class),
                0,
            )
        },
    ) else {
        tracing::warn!("cannot enumerate established IPv4 connections at ACE startup");
        return;
    };

    let mut owners = HashMap::<u32, bool>::new();
    let mut closed = 0usize;
    let mut failed = 0usize;
    // SAFETY: fetch_table returned an aligned, successfully populated MIB table.
    unsafe {
        let table = &*(buf.as_ptr() as *const MIB_TCPTABLE_OWNER_PID);
        let rows = std::slice::from_raw_parts(table.table.as_ptr(), table.dwNumEntries as usize);
        for row in rows {
            let destination = Ipv4Addr::from(row.dwRemoteAddr.to_le_bytes());
            if !is_public_tcp_connection(row.dwState, destination) {
                continue;
            }
            let protected = *owners.entry(row.dwOwningPid).or_insert_with(|| {
                process_name(row.dwOwningPid)
                    .is_some_and(|name| protected_names.contains(&name.to_ascii_lowercase()))
            });
            if !protected {
                continue;
            }
            let connection = MIB_TCPROW_LH {
                Anonymous: MIB_TCPROW_LH_0 {
                    dwState: MIB_TCP_STATE_DELETE_TCB.0 as u32,
                },
                dwLocalAddr: row.dwLocalAddr,
                dwLocalPort: row.dwLocalPort,
                dwRemoteAddr: row.dwRemoteAddr,
                dwRemotePort: row.dwRemotePort,
            };
            if SetTcpEntry(&connection) == NO_ERROR.0 {
                closed += 1;
            } else {
                failed += 1;
            }
        }
    }
    tracing::info!(
        closed,
        failed,
        "reset pre-existing browser IPv4 TCP connections"
    );
    if failed > 0 {
        tracing::warn!(
            failed,
            "some existing browser TCP connections could not be reset"
        );
    }
}

fn is_public_tcp_connection(state: u32, destination: Ipv4Addr) -> bool {
    use windows::Win32::NetworkManagement::IpHelper::MIB_TCP_STATE_ESTAB;
    state == MIB_TCP_STATE_ESTAB.0 as u32
        && !destination.is_private()
        && !destination.is_loopback()
        && !destination.is_link_local()
        && !destination.is_multicast()
        && !destination.is_broadcast()
        && !destination.is_unspecified()
}

/// Resolve the executable *file name* (basename) for a PID, e.g. `chrome.exe`.
pub fn process_name(pid: u32) -> Option<String> {
    process_path(pid).map(|p| file_name(&p).to_string())
}

/// Extract the file name from a Windows or Unix path.
pub fn file_name(path: &str) -> &str {
    let last = path.rfind(['\\', '/']).map(|i| i + 1).unwrap_or(0);
    &path[last..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_only_targets_established_public_ipv4_tcp() {
        use windows::Win32::NetworkManagement::IpHelper::MIB_TCP_STATE_ESTAB;
        let established = MIB_TCP_STATE_ESTAB.0 as u32;
        assert!(is_public_tcp_connection(
            established,
            Ipv4Addr::new(8, 8, 8, 8)
        ));
        assert!(!is_public_tcp_connection(established, Ipv4Addr::LOCALHOST));
        assert!(!is_public_tcp_connection(
            established,
            Ipv4Addr::new(192, 168, 1, 2)
        ));
        assert!(!is_public_tcp_connection(
            established,
            Ipv4Addr::new(169, 254, 1, 1)
        ));
        assert!(!is_public_tcp_connection(0, Ipv4Addr::new(8, 8, 8, 8)));
    }

    #[test]
    fn extracts_file_name() {
        assert_eq!(
            file_name(r"C:\Program Files\Google\Chrome\Application\chrome.exe"),
            "chrome.exe"
        );
        assert_eq!(file_name("/usr/bin/firefox"), "firefox");
        assert_eq!(file_name("notepad.exe"), "notepad.exe");
        assert_eq!(file_name(""), "");
    }

    #[test]
    fn port_conversion_is_ntohs() {
        // Port 443 in network order is 0x01BB; stored in low bytes as bytes
        // [0x01, 0xBB]; read as LE u16 that is 0xBB01; swap -> 0x01BB = 443.
        let net_le = u16::from_le_bytes([0x01, 0xBB]) as u32;
        assert_eq!(table_port_to_host(net_le), 443);
        let net_le = u16::from_le_bytes([0x00, 0x50]) as u32; // 80
        assert_eq!(table_port_to_host(net_le), 80);
    }

    #[test]
    fn ipv4_key_matches_memory_order() {
        // 192.168.1.10 octets in memory -> LE u32.
        let ip = Ipv4Addr::new(192, 168, 1, 10);
        assert_eq!(ipv4_table_key(ip), u32::from_le_bytes([192, 168, 1, 10]));
    }

    #[test]
    fn resolve_own_process_smoke() {
        // The current process is guaranteed to be resolvable by PID.
        let pid = std::process::id();
        let name = process_name(pid);
        assert!(name.is_some(), "should resolve current process name");
    }

    #[test]
    fn resolve_pid_for_live_sockets() {
        let own_pid = std::process::id();

        // TCP — bind a listener on loopback:0, resolve, then drop.
        let tcp_listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind TcpListener");
        let tcp_local = tcp_listener
            .local_addr()
            .expect("local_addr for TcpListener");
        let tcp_port = tcp_local.port();

        let unspecified: SocketAddr = "0.0.0.0:0".parse().expect("static addr");
        let tcp_pid = resolve_pid(tcp_local, unspecified, false);
        assert_eq!(
            tcp_pid,
            Some(own_pid),
            "TCP listener on 127.0.0.1:{tcp_port} should resolve to PID {own_pid}",
        );
        drop(tcp_listener);

        // UDP — bind a socket on loopback:0, resolve, then drop.
        let udp_socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind UdpSocket");
        let udp_local = udp_socket.local_addr().expect("local_addr for UdpSocket");
        let udp_port = udp_local.port();

        let udp_pid = resolve_pid(udp_local, unspecified, true);
        assert_eq!(
            udp_pid,
            Some(own_pid),
            "UDP socket on 127.0.0.1:{udp_port} should resolve to PID {own_pid}",
        );
        drop(udp_socket);
    }
}
