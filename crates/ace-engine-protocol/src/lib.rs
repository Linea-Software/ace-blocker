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

/// Application author segment used in the Windows shared data directory path.
pub const APP_AUTHOR: &str = "LineaSoftware";
/// Application name segment used in shared data directory paths.
pub const APP_NAME: &str = "AceBlocker";

/// Returns the shared per-machine ACE data directory without creating it.
///
/// Matches the paths previously produced by `app_dirs2::AppDataType::SharedData`
/// (`AppInfo { name: "AceBlocker", author: "LineaSoftware" }`) on Windows/macOS,
/// and uses [`LINUX_SHARED_DATA_DIR`] on Linux so a root service and a desktop
/// session never disagree on `XDG_DATA_DIRS`.
pub fn shared_data_dir() -> std::io::Result<std::path::PathBuf> {
    #[cfg(target_os = "linux")]
    {
        Ok(std::path::PathBuf::from(LINUX_SHARED_DATA_DIR))
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("PROGRAMDATA").ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "PROGRAMDATA environment variable is not set",
            )
        })?;
        Ok(std::path::PathBuf::from(base)
            .join(APP_AUTHOR)
            .join(APP_NAME))
    }
    #[cfg(target_os = "macos")]
    {
        Ok(std::path::PathBuf::from("/Library/Application Support").join(APP_NAME))
    }
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "shared data directory is unsupported on this platform",
        ))
    }
}

/// XXH3-64 hash of a host name, matching `ace-engine`'s `site_pack_db::hash_host`.
pub fn hash_host(host: &str) -> u64 {
    xxhash_rust::xxh3::xxh3_64(host.as_bytes())
}
