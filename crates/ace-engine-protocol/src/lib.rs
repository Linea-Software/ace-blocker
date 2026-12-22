//! Shared Remoc RPC contract, DTOs, constants, and client bridge between
//! `ace-engine` and desktop clients such as `ace-app`.
//!
//! Keeping this crate free of database, proxy, TUN, TLS, and HTTP server
//! dependencies lets `ace-app` typecheck and build without compiling
//! `ace-engine`.

pub mod bridge;
pub mod rpc;
pub mod schemas;
pub mod transport;
pub mod types;

/// Shared system data directory on Linux used for the capability token.
pub const LINUX_SHARED_DATA_DIR: &str = "/usr/local/share/AceBlocker";

/// XXH3-64 hash of a host name, matching `ace-engine`'s `site_pack_db::hash_host`.
pub fn hash_host(host: &str) -> u64 {
    xxhash_rust::xxh3::xxh3_64(host.as_bytes())
}
