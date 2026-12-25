//! Process resolution on Linux: map a local `(ip, port)` endpoint to the
//! owning PID and executable name.
//!
//! # How attribution works
//!
//! The kernel exposes per-socket information over `NETLINK_SOCK_DIAG` — the
//! same mechanism `ss` uses. A query filtered to one local endpoint returns
//! the socket's *inode*. The inode is then mapped to a PID by walking every
//! `/proc/<pid>/fd` symlink looking for `socket:[<inode>]` — again, exactly
//! what `ss -p` does.
//!
//! Both steps are expensive relative to a Windows table dump, so results are
//! cached: the endpoint→PID answer for ~250 ms (a flow is attributed once, at
//! open, and repeated lookups hit the cache), and the inode→PID map is
//! rebuilt on any miss — a fresh scan cannot miss a socket that exists at
//! query time, so staleness never hides a live flow.
//!
//! If an exact sock_diag query misses, the proc socket table supplies the
//! inode as a compatibility fallback; the same fd walk resolves the PID.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::fd::AsRawFd;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use netlink_packet_core::{NLM_F_REQUEST, NetlinkHeader, NetlinkMessage, NetlinkPayload};
use netlink_packet_sock_diag::{
    SockDiagMessage,
    constants::{AF_INET, AF_INET6, IPPROTO_TCP, IPPROTO_UDP},
    inet::{InetRequest, InetResponse, SocketId, StateFlags},
};
use netlink_sys::Socket;
use netlink_sys::protocols::NETLINK_SOCK_DIAG;

/// How long endpoint→PID results are trusted before re-querying.
const CACHE_TTL: Duration = Duration::from_millis(250);

/// How long the `/proc` inode→PID snapshot is trusted before rescanning.
const INODE_CACHE_TTL: Duration = Duration::from_secs(2);

/// Maximum number of cached endpoint→PID entries.
const MAX_ENDPOINT_CACHE_ENTRIES: usize = 4096;

/// How long to wait for a sock_diag reply before giving up.
const NETLINK_TIMEOUT: Duration = Duration::from_millis(250);

/// Netlink messages cannot exceed a page-based limit; 64 KiB is the largest
/// size any response we handle can produce.
const RECEIVE_BUFFER: usize = 64 * 1024;

/// An empty receive buffer with the full netlink message size reserved.
///
/// `netlink_sys::Socket::recv` appends into a `bytes::BufMut`, so the buffer
/// must start empty (length 0) but pre-sized, or the datagram is truncated to
/// the spare capacity and lands past the slice we would read.
fn receive_buffer() -> Vec<u8> {
    Vec::with_capacity(RECEIVE_BUFFER)
}

/// Whether the current process holds the capability required to create the TUN,
/// install policy-routing rules, set `SO_MARK`, and manage the nftables guard.
///
/// A non-root process can hold `CAP_NET_ADMIN` via file capabilities, so query
/// the capability set rather than the uid; if the query itself fails (old
/// kernel, seccomp filter), fall back to "root".
pub(crate) fn is_privileged() -> bool {
    const CAP_NET_ADMIN: u32 = 12;

    /// `struct __user_cap_header_struct` from `linux/capability.h`; the `libc`
    /// crate does not expose the capget family.
    #[repr(C)]
    struct CapHeader {
        version: u32,
        pid: i32,
    }
    /// `struct __user_cap_data_struct` from `linux/capability.h`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct CapData {
        effective: u32,
        permitted: u32,
        inheritable: u32,
    }

    const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;

    fn has_capability(data: &[CapData; 2], cap: u32) -> bool {
        let word = (cap / 32) as usize;
        let bit = 1u32 << (cap % 32);
        data[word].effective & bit != 0
    }

    // SAFETY: both structs are plain integers matching the kernel ABI; capget
    // writes at most two `CapData` entries for VERSION_3.
    unsafe {
        let mut header = CapHeader {
            version: LINUX_CAPABILITY_VERSION_3,
            pid: 0,
        };
        let mut data = [CapData {
            effective: 0,
            permitted: 0,
            inheritable: 0,
        }; 2];
        let rc = libc::syscall(
            libc::SYS_capget,
            &mut header as *mut CapHeader,
            data.as_mut_ptr(),
        );
        if rc == 0 {
            has_capability(&data, CAP_NET_ADMIN)
        } else {
            libc::geteuid() == 0
        }
    }
}

/// Resolve the PID that owns the flow's local endpoint, or `None` if not
/// found. `remote` is the flow's destination — the owning socket's peer.
pub(crate) fn resolve_pid(local: SocketAddr, remote: SocketAddr, is_udp: bool) -> Option<u32> {
    let now = Instant::now();
    let key = EndpointKey {
        local,
        remote,
        is_udp,
    };

    {
        let endpoints = ENDPOINTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((pid, cached_at)) = endpoints.get(&key)
            && now.duration_since(*cached_at) < CACHE_TTL
        {
            return Some(*pid);
        }
    }

    let inode = query_socket_inode(local, remote, is_udp)
        .or_else(|| query_proc_socket_inode(local, remote, is_udp))?;
    let pid = inode_to_pid(inode);

    if let Some(pid) = pid {
        let mut endpoints = ENDPOINTS
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !endpoints.contains_key(&key) && endpoints.len() >= MAX_ENDPOINT_CACHE_ENTRIES {
            endpoints.retain(|_, (_, cached_at)| now.duration_since(*cached_at) < CACHE_TTL);
            if endpoints.len() >= MAX_ENDPOINT_CACHE_ENTRIES {
                let evict_count = MAX_ENDPOINT_CACHE_ENTRIES / 10;
                let stale_keys: Vec<EndpointKey> =
                    endpoints.keys().take(evict_count).copied().collect();
                for stale_key in stale_keys {
                    endpoints.remove(&stale_key);
                }
            }
        }
        endpoints.insert(key, (pid, now));
        Some(pid)
    } else {
        None
    }
}

/// Prefer the complete executable basename: Linux task `comm` is capped at
/// 15 bytes, which truncates protected browsers such as google-chrome-stable.
fn choose_process_name(comm: &str, executable: Option<&str>) -> Option<String> {
    let executable = executable
        // The kernel adds this suffix to /proc/PID/exe when a running
        // executable is replaced by a browser update. It is not part of the
        // process identity and must not cause our browser rules to miss it.
        .map(|name| name.strip_suffix(" (deleted)").unwrap_or(name));
    executable
        .filter(|name| !name.is_empty())
        .or_else(|| (!comm.is_empty()).then_some(comm))
        .map(str::to_string)
}

/// Resolve the executable *file name* for a PID, e.g. `chrome`.
pub(crate) fn process_name(pid: u32) -> Option<String> {
    let executable = std::fs::read_link(format!("/proc/{pid}/exe"))
        .ok()
        .and_then(|path| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
        });
    if let Some(name) = choose_process_name("", executable.as_deref()) {
        return Some(name);
    }
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    choose_process_name(comm.trim(), None)
}

/// Ask the kernel for the socket inode behind the flow's endpoints.
///
/// The socket-id fields have a per-protocol orientation, and the kernel
/// hashes sockets differently depending on their state, so each protocol
/// tries a small sequence of queries:
///
/// * **TCP** — the *send* orientation names the local endpoint in
///   `sport`/`src`. Established sockets are hashed by the full four-tuple, so
///   the first query carries the flow's remote endpoint too; listeners are
///   hashed by (local address, port), so the fallbacks drop the remote part
///   and then the address.
/// * **UDP** — the kernel's `udp_dump_one` calls `__udp4_lib_lookup` with the
///   request's fields in the *receive* orientation: it hashes on
///   `dport`/`dst` and scores `sk_dport == sport` plus `sk_rcv_saddr == src`
///   ("src and dst are swapped for historical reasons", `udp_diag.c`).
///   Connected sockets are hashed by (remote address, local port); unconnected
///   ones by (local address, local port).
fn query_socket_inode(local: SocketAddr, remote: SocketAddr, is_udp: bool) -> Option<u64> {
    let family = if local.is_ipv4() { AF_INET } else { AF_INET6 };
    let protocol = if is_udp { IPPROTO_UDP } else { IPPROTO_TCP };
    let local_address = local.ip();
    let local_port = local.port();
    let remote_address = remote.ip();
    let remote_port = remote.port();

    if is_udp {
        // Connected socket: hashed by (remote address, local port).
        query_one(
            family,
            protocol,
            SocketId {
                source_port: remote_port,
                destination_port: local_port,
                source_address: local_address,
                destination_address: remote_address,
                interface_id: 0,
                cookie: [0xff; 8],
            },
        )
        .or_else(|| {
            // Unconnected socket: hashed by (local address, local port).
            query_one(
                family,
                protocol,
                SocketId {
                    source_port: 0,
                    destination_port: local_port,
                    source_address: local_address,
                    destination_address: local_address,
                    interface_id: 0,
                    cookie: [0xff; 8],
                },
            )
        })
        .or_else(|| {
            // Wildcard-bound socket: hashed under the unspecified address.
            query_one(
                family,
                protocol,
                SocketId {
                    source_port: 0,
                    destination_port: local_port,
                    source_address: wildcard(local_address),
                    destination_address: wildcard(local_address),
                    interface_id: 0,
                    cookie: [0xff; 8],
                },
            )
        })
    } else {
        // Established client socket: hashed by the full four-tuple.
        query_one(
            family,
            protocol,
            SocketId {
                source_port: local_port,
                destination_port: remote_port,
                source_address: local_address,
                destination_address: remote_address,
                interface_id: 0,
                cookie: [0xff; 8],
            },
        )
        .or_else(|| {
            // Listening socket: hashed by (local address, local port).
            query_one(
                family,
                protocol,
                SocketId {
                    source_port: local_port,
                    destination_port: 0,
                    source_address: local_address,
                    destination_address: wildcard(local_address),
                    interface_id: 0,
                    cookie: [0xff; 8],
                },
            )
        })
        .or_else(|| {
            // Wildcard-bound listener: hashed under the unspecified address.
            query_one(
                family,
                protocol,
                SocketId {
                    source_port: local_port,
                    destination_port: 0,
                    source_address: wildcard(local_address),
                    destination_address: wildcard(local_address),
                    interface_id: 0,
                    cookie: [0xff; 8],
                },
            )
        })
    }
}

/// Some kernels return ENOENT for exact sock_diag lookups of live sockets.
/// Fall back to the namespace's proc socket table, which includes the socket
/// inode (not a PID). Never guess between equally specific distinct sockets.
fn query_proc_socket_inode(local: SocketAddr, remote: SocketAddr, is_udp: bool) -> Option<u64> {
    let table = match (local.is_ipv4(), is_udp) {
        (true, false) => "/proc/net/tcp",
        (false, false) => "/proc/net/tcp6",
        (true, true) => "/proc/net/udp",
        (false, true) => "/proc/net/udp6",
    };
    let file = std::fs::File::open(table).ok()?;
    match_proc_socket(std::io::BufReader::new(file), local, remote, is_udp)
}

fn parse_proc_endpoint(value: &str) -> Option<SocketAddr> {
    let (address, port) = value.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let ip = match address.len() {
        8 => IpAddr::V4(Ipv4Addr::from(
            u32::from_str_radix(address, 16).ok()?.to_ne_bytes(),
        )),
        32 => {
            let mut bytes = [0; 16];
            for (i, word) in address.as_bytes().chunks_exact(8).enumerate() {
                let word = std::str::from_utf8(word).ok()?;
                bytes[i * 4..i * 4 + 4]
                    .copy_from_slice(&u32::from_str_radix(word, 16).ok()?.to_ne_bytes());
            }
            IpAddr::V6(Ipv6Addr::from(bytes))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

fn match_proc_socket(
    table: impl std::io::BufRead,
    local: SocketAddr,
    remote: SocketAddr,
    is_udp: bool,
) -> Option<u64> {
    let mut best: Option<(u8, u64)> = None;
    let mut ambiguous = false;
    for line in table.lines().skip(1) {
        let line = line.ok()?;
        let mut fields = line.split_whitespace();
        let _slot = fields.next();
        let (Some(local_field), Some(peer_field), Some(state_field)) =
            (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Some(inode_field) = fields.nth(5) else {
            continue;
        };
        let (Some(bound), Some(peer), Ok(inode)) = (
            parse_proc_endpoint(local_field),
            parse_proc_endpoint(peer_field),
            inode_field.parse::<u64>(),
        ) else {
            continue;
        };
        if inode == 0 || bound.port() != local.port() {
            continue;
        }
        let local_rank = if bound.ip() == local.ip() {
            2
        } else if bound.ip().is_unspecified() && bound.is_ipv4() == local.is_ipv4() {
            1
        } else {
            continue;
        };
        let unconnected = peer.ip().is_unspecified() && peer.port() == 0;
        let peer_rank = if !unconnected && peer == remote {
            4
        } else if unconnected && (is_udp || state_field == "0A") {
            0
        } else {
            continue;
        };
        let rank = local_rank + peer_rank;
        match best {
            None => {
                best = Some((rank, inode));
                ambiguous = false;
            }
            Some((previous, _)) if rank > previous => {
                best = Some((rank, inode));
                ambiguous = false;
            }
            Some((previous, previous_inode)) if rank == previous && inode != previous_inode => {
                ambiguous = true;
            }
            _ => {}
        }
    }
    if ambiguous {
        None
    } else {
        best.map(|(_, inode)| inode)
    }
}

/// One sock_diag round trip for a specific socket id.
fn query_one(family: u8, protocol: u8, socket_id: SocketId) -> Option<u64> {
    let mut socket = Socket::new(NETLINK_SOCK_DIAG).ok()?;
    socket.bind_auto().ok()?;
    set_receive_timeout(&socket, NETLINK_TIMEOUT).ok()?;

    let request = InetRequest {
        family,
        protocol,
        // No extended info; the fixed response header is all we need.
        extensions: netlink_packet_sock_diag::inet::ExtensionFlags::empty(),
        states: StateFlags::all(),
        socket_id,
    };

    let mut message = NetlinkMessage::new(
        NetlinkHeader::default(),
        NetlinkPayload::InnerMessage(SockDiagMessage::InetRequest(request)),
    );
    message.header.sequence_number = 1;
    message.header.flags = NLM_F_REQUEST;
    message.finalize();

    let mut buffer = vec![0u8; message.buffer_len()];
    message.serialize(&mut buffer);
    socket.send(&buffer, 0).ok()?;

    let mut receive = receive_buffer();
    loop {
        receive.clear();
        let received = socket.recv(&mut receive, 0).ok()?;
        let parsed = NetlinkMessage::<SockDiagMessage>::deserialize(&receive[..received]).ok()?;
        if parsed.header.sequence_number != message.header.sequence_number {
            continue;
        }
        match parsed.payload {
            // The kernel answers either with the socket record or with
            // ENOENT; both terminate the loop.
            NetlinkPayload::InnerMessage(SockDiagMessage::InetResponse(response)) => {
                return inode_of(response);
            }
            NetlinkPayload::Error(_) => return None,
            _ => {}
        }
    }
}

/// Pull the inode out of a sock_diag response, skipping zero inodes.
fn inode_of(response: Box<InetResponse>) -> Option<u64> {
    let inode = u64::from(response.header.inode);
    if inode == 0 { None } else { Some(inode) }
}

/// Map a socket inode to a PID by scanning `/proc/<pid>/fd` symlinks.
///
/// The cached map is reused for hits; any miss triggers a fresh scan. A socket
/// that exists at query time cannot be absent from a scan taken at that same
/// moment, so a miss-and-rescan always terminates correctly — the cache only
/// ever makes the common case cheaper, never less accurate.
fn inode_to_pid(inode: u64) -> Option<u32> {
    let now = Instant::now();
    let mut cache = INODES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(inode_cache) = cache.as_ref()
        && now.duration_since(inode_cache.scanned_at) < INODE_CACHE_TTL
        && let Some(&pid) = inode_cache.map.get(&inode)
    {
        return Some(pid);
    }
    let map = scan_socket_inodes();
    let pid = map.get(&inode).copied();
    *cache = Some(InodeCache {
        map,
        scanned_at: Instant::now(),
    });
    pid
}

/// Build a socket-inode → PID map by walking every process's fd table.
///
/// This is the same walk `ss -p` performs. Unreadable entries (permission
/// denied on another user's fd, races with process exit) are skipped.
fn scan_socket_inodes() -> HashMap<u64, u32> {
    let mut map = HashMap::new();
    let Ok(entries) = std::fs::read_dir("/proc") else {
        return map;
    };
    for entry in entries.flatten() {
        let Some(pid) = entry
            .file_name()
            .to_str()
            .and_then(|name| name.parse::<u32>().ok())
        else {
            continue;
        };
        let Ok(fds) = std::fs::read_dir(entry.path().join("fd")) else {
            continue;
        };
        for fd in fds.flatten() {
            let Ok(target) = std::fs::read_link(fd.path()) else {
                continue;
            };
            let Some(inode) = socket_inode_of(&target.to_string_lossy()) else {
                continue;
            };
            map.entry(inode).or_insert(pid);
        }
    }
    map
}

/// Parse `socket:[<inode>]` out of an fd symlink target.
fn socket_inode_of(link_target: &str) -> Option<u64> {
    let rest = link_target.strip_prefix("socket:[")?;
    rest.strip_suffix(']')?.parse().ok()
}

/// The wildcard address of the same family as `ip`.
fn wildcard(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
        IpAddr::V6(_) => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
    }
}

/// Bound the socket's receive wait so a silent kernel surfaces as an error
/// instead of a hang.
fn set_receive_timeout(socket: &Socket, duration: Duration) -> io::Result<()> {
    let timeout = libc::timeval {
        tv_sec: duration.as_secs() as libc::time_t,
        tv_usec: duration.subsec_micros() as libc::suseconds_t,
    };
    // SAFETY: `timeout` is a live, correctly-typed local; SO_RCVTIMEO copies
    // it into kernel memory.
    let rc = unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVTIMEO,
            &timeout as *const libc::timeval as *const libc::c_void,
            std::mem::size_of::<libc::timeval>() as libc::socklen_t,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Cache key: the full endpoint tuple of a flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct EndpointKey {
    local: SocketAddr,
    remote: SocketAddr,
    is_udp: bool,
}

/// TTL'd socket inode → PID snapshot from the last `/proc` walk.
struct InodeCache {
    map: HashMap<u64, u32>,
    scanned_at: Instant,
}

/// Separate locks so slow `/proc` inode walks never block endpoint cache hits.
static ENDPOINTS: LazyLock<Mutex<HashMap<EndpointKey, (u32, Instant)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static INODES: LazyLock<Mutex<Option<InodeCache>>> = LazyLock::new(|| Mutex::new(None));

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_executable_name_wins_over_truncated_proc_comm() {
        // Linux task comm is capped at TASK_COMM_LEN (15 usable bytes).
        // A binary named google-chrome-stable must still match the protected
        // browser list even though /proc/PID/comm says google-chrome-st.
        assert_eq!(
            choose_process_name("google-chrome-st", Some("google-chrome-stable")),
            Some("google-chrome-stable".to_string()),
        );
        assert_eq!(
            choose_process_name("brave", Some("brave")),
            Some("brave".to_string()),
        );
    }

    #[test]
    fn browser_executable_deleted_by_upgrade_keeps_its_protected_identity() {
        assert_eq!(
            choose_process_name("google-chrome-st", Some("google-chrome-stable (deleted)")),
            Some("google-chrome-stable".to_string()),
        );
        assert_eq!(
            choose_process_name("brave", Some("brave (deleted)")),
            Some("brave".to_string()),
        );
    }

    #[test]
    fn process_name_falls_back_to_comm_when_exe_is_unavailable() {
        assert_eq!(
            choose_process_name("firefox", None),
            Some("firefox".to_string()),
        );
        assert_eq!(choose_process_name("", None), None);
    }

    #[test]
    fn parses_socket_symlink_targets() {
        assert_eq!(socket_inode_of("socket:[123456]"), Some(123456));
        assert_eq!(socket_inode_of("socket:[0]"), Some(0));
        assert_eq!(socket_inode_of("/usr/bin/foo"), None);
        assert_eq!(socket_inode_of("socket:[abc]"), None);
        assert_eq!(socket_inode_of(""), None);
    }

    #[test]
    fn wildcard_address_matches_family() {
        assert_eq!(
            wildcard(IpAddr::V4(Ipv4Addr::new(10, 63, 7, 1))),
            IpAddr::V4(Ipv4Addr::UNSPECIFIED)
        );
        assert_eq!(
            wildcard(IpAddr::V6(Ipv6Addr::LOCALHOST)),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED)
        );
    }

    #[test]
    fn proc_fallback_prefers_exact_peer_and_rejects_ambiguous_matches() {
        let local: SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let remote: SocketAddr = "127.0.0.2:443".parse().unwrap();
        let ip = |ip: [u8; 4]| format!("{:08X}", u32::from_ne_bytes(ip));
        let bound = ip([127, 0, 0, 1]);
        let peer = ip([127, 0, 0, 2]);
        let row = |source: &str, target: &str, state: &str, inode| {
            format!("0: {source}:1F90 {target} {state} 0:0 0:0 0 0 0 {inode}\n")
        };
        let mut table = String::from("header\n");
        table += &row("00000000", "00000000:0000", "0A", 11);
        table += &row(&bound, "00000000:0000", "0A", 12);
        table += &row(&bound, &format!("{peer}:01BB"), "01", 13);
        assert_eq!(
            match_proc_socket(table.as_bytes(), local, remote, false),
            Some(13)
        );
        table += &row(&bound, &format!("{peer}:01BB"), "01", 14);
        assert_eq!(
            match_proc_socket(table.as_bytes(), local, remote, false),
            None
        );
    }

    #[test]
    fn proc_fallback_parses_ipv6_native_endian_words() {
        let address = Ipv6Addr::LOCALHOST.octets();
        let encoded: String = address
            .chunks_exact(4)
            .map(|word| format!("{:08X}", u32::from_ne_bytes(word.try_into().unwrap())))
            .collect();
        assert_eq!(
            parse_proc_endpoint(&format!("{encoded}:01BB")),
            Some("[::1]:443".parse().unwrap()),
        );
    }

    /// The current process's own sockets must resolve to our own PID, and its
    /// name must come back non-empty. Listener, established TCP, and UDP
    /// sockets are all exercised because their kernel hash-table placement
    /// (and therefore the sock_diag query shape) differs.
    #[test]
    fn resolves_own_process_for_live_sockets() {
        let own_pid = std::process::id();
        let remote: SocketAddr = "0.0.0.0:0".parse().expect("static addr");

        // Listening TCP socket: hashed by (local address, local port).
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind TcpListener");
        let local = listener.local_addr().expect("local_addr");
        let pid = resolve_pid(local, remote, false);
        assert_eq!(pid, Some(own_pid), "TCP listener should resolve to our PID");

        // Established TCP socket: hashed by the full four-tuple. The accept
        // side must be live or the connect fails.
        let accepted = std::thread::spawn(move || listener.accept().expect("accept"));
        let client = std::net::TcpStream::connect(local).expect("connect");
        let client_local = client.local_addr().expect("local_addr");
        let client_remote = client.peer_addr().expect("peer_addr");
        let pid = resolve_pid(client_local, client_remote, false);
        assert_eq!(
            pid,
            Some(own_pid),
            "established TCP socket should resolve to our PID"
        );
        drop(client);
        drop(accepted.join());

        // Unconnected UDP socket: hashed by (local address, local port).
        let socket = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind UdpSocket");
        let local = socket.local_addr().expect("local_addr");
        let pid = resolve_pid(local, remote, true);
        assert_eq!(pid, Some(own_pid), "UDP socket should resolve to our PID");

        // Connected UDP socket: hashed by (remote address, local port).
        let sink = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind sink");
        let sink_addr = sink.local_addr().expect("local_addr");
        socket.connect(sink_addr).expect("udp connect");
        let pid = resolve_pid(local, sink_addr, true);
        assert_eq!(
            pid,
            Some(own_pid),
            "connected UDP socket should resolve to our PID"
        );
        drop(socket);
        drop(sink);

        let name = process_name(own_pid);
        assert!(name.is_some(), "should resolve current process name");
    }
}
