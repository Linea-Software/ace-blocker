//! Engine-side glue wiring `NetworkManager`'s `PolicySnapshotCell`, `Settings`,
//! and Windows ACL helpers into `ace-proxy-runtime`.

use std::sync::Arc;

use ace_core::{BlockingResult, SafeSearchEnforcement};
pub use ace_proxy_runtime::{
    BlockedAttemptRecorder, MAX_CONCURRENT_HTML_INJECTIONS, MAX_INJECTABLE_HTML_BYTES,
    MAX_PREFIX_INJECTABLE_HTML_BYTES, ProxyAdapter, ProxyInterceptDecider, ProxyPolicyProvider,
    ProxyPolicySnapshot, browser_https_proxy_relay_guard, browser_processes, certificates,
    constants::{self, *}, decompress_html_sync, enforced_query, hosts_equal_ignore_case,
    http3_host_policy_admits, is_supported_injection_encoding, safe_search_redirect,
    tun_retry_delay_secs, wait_for_http3_listener, wait_for_proxy_listener, wire_interception,
};
#[cfg(test)]
use async_trait::async_trait;
#[cfg(test)]
use bytes::Bytes;
#[cfg(test)]
use http::StatusCode;
#[cfg(test)]
use mitm_proxy::{
    BufferedRequest, BufferedResponse, ConnMeta, ConnectAction, InterceptDecider, MitmProxy,
    ProxyConfig, RequestAction, RequestInspector, ResponseAction, ResponseBodyMode,
    ResponseInspector,
};
#[cfg(test)]
use std::net::SocketAddr;
use eyre::Result;
use tokio::sync::RwLock;

use crate::manager::{NetworkManager, PolicySnapshot, PolicySnapshotCell};
use crate::settings::Settings;

impl ProxyPolicySnapshot for PolicySnapshot {
    fn connect_host_policy_if_cached(&self, host: &str) -> Option<(BlockingResult, bool)> {
        PolicySnapshot::connect_host_policy_if_cached(self, host)
    }

    fn connect_host_policy(&self, host: &str) -> (BlockingResult, bool) {
        PolicySnapshot::connect_host_policy(self, host)
    }

    fn evaluate_request_head_if_cached(
        &self,
        uri: &http::Uri,
        include_safe_search: bool,
    ) -> Option<(BlockingResult, Option<SafeSearchEnforcement>)> {
        PolicySnapshot::evaluate_request_head_if_cached(self, uri, include_safe_search)
    }

    fn evaluate_request_head(
        &self,
        uri: &http::Uri,
        include_safe_search: bool,
    ) -> (BlockingResult, Option<SafeSearchEnforcement>) {
        PolicySnapshot::evaluate_request_head(self, uri, include_safe_search)
    }

    fn connect_host_policy_with_block_if_cached(
        &self,
        host: &str,
    ) -> Option<(BlockingResult, bool, Option<uuid::Uuid>)> {
        PolicySnapshot::connect_host_policy_with_block_if_cached(self, host)
    }

    fn connect_host_policy_with_block(
        &self,
        host: &str,
    ) -> (BlockingResult, bool, Option<uuid::Uuid>) {
        PolicySnapshot::connect_host_policy_with_block(self, host)
    }

    fn evaluate_request_head_with_block_if_cached(
        &self,
        uri: &http::Uri,
        include_safe_search: bool,
    ) -> Option<(BlockingResult, Option<SafeSearchEnforcement>, Option<uuid::Uuid>)> {
        PolicySnapshot::evaluate_request_head_with_block_if_cached(self, uri, include_safe_search)
    }

    fn evaluate_request_head_with_block(
        &self,
        uri: &http::Uri,
        include_safe_search: bool,
    ) -> (BlockingResult, Option<SafeSearchEnforcement>, Option<uuid::Uuid>) {
        PolicySnapshot::evaluate_request_head_with_block(self, uri, include_safe_search)
    }

    fn has_scripts_of(&self, host: &str) -> bool {
        PolicySnapshot::has_scripts_of(self, host)
    }

    fn get_resistance_scripts_of(&self, host: &str) -> Vec<String> {
        PolicySnapshot::get_resistance_scripts_of(self, host)
    }
}

impl ProxyPolicyProvider for PolicySnapshotCell {
    fn load(&self) -> Arc<dyn ProxyPolicySnapshot> {
        PolicySnapshotCell::load(self)
    }

    fn subscribe_generation(&self) -> tokio::sync::watch::Receiver<u64> {
        PolicySnapshotCell::subscribe_generation(self)
    }
}

/// Ensure both Ace TLS certificates exist and are trusted before networking starts.
pub fn prepare_certificates() -> Result<()> {
    let cert_dir = Settings::get_cert_dir();
    ace_proxy_runtime::prepare_certificates(&cert_dir, secure_cert_dir)
}

/// Generate a root CA and install it into the system trust store.
pub fn install_certificate() -> Result<()> {
    let cert_dir = Settings::get_cert_dir();
    ace_proxy_runtime::install_certificate(&cert_dir, secure_cert_dir)
}

fn secure_cert_dir(_cert_dir: &std::path::Path) -> Result<()> {
    #[cfg(target_os = "windows")]
    crate::platform::secure_certificate_directory(_cert_dir)?;
    Ok(())
}

/// Engine-wired wrapper around [`ace_proxy_runtime::AceProxy`].
pub struct AceProxy(ace_proxy_runtime::AceProxy);

impl AceProxy {
    pub async fn new(
        network_manager: Arc<RwLock<NetworkManager>>,
        listen_port: u16,
    ) -> Result<Self> {
        let (policy, statistics_db) = {
            let manager = network_manager.read().await;
            (manager.policy_snapshot(), manager.get_db())
        };
        let cert_dir = Settings::get_cert_dir();
        let inner = ace_proxy_runtime::AceProxy::new(policy, statistics_db, cert_dir, listen_port)?;
        Ok(Self(inner))
    }

    pub async fn start(&self) -> Result<()> {
        self.0.start().await
    }
}

#[cfg(test)]
mod tests;
