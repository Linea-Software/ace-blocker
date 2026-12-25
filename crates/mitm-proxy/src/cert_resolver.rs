//! Dynamic per-host certificate resolution for rustls.
//!
//! [`DynamicCertResolver`] implements [`rustls::server::ResolvesServerCert`].
//! During each TLS handshake rustls calls [`resolve`](DynamicCertResolver::resolve)
//! with the client's SNI; we mint (and cache) a leaf certificate for that host
//! signed by the proxy CA. The same resolver instance is shared by the TCP
//! (HTTP/1.x + h2) and QUIC (HTTP/3) listeners.

use std::collections::{HashMap, VecDeque};
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use rustls::crypto::aws_lc_rs::sign::any_supported_type;
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use time::{Duration, OffsetDateTime};
use tracing::{debug, warn};

use crate::ca::CertAuthority;
use crate::util::normalize_host_cow;

type InFlightEntry = Arc<(Mutex<Option<Option<Arc<CertifiedKey>>>>, Condvar)>;

/// Generates leaf certificates on demand and caches them by host.
#[derive(Debug)]
pub struct DynamicCertResolver {
    ca: Arc<CertAuthority>,
    cache: Mutex<CertificateCache>,
    in_flight: Mutex<HashMap<String, InFlightEntry>>,
    #[cfg(test)]
    issue_count: AtomicUsize,
}

const MAX_CACHED_LEAF_CERTIFICATES: usize = 512;
// Re-mint cached leaf certificates well before their 365-day expiry so
// long-running desktop services never serve expired certificates.
const MAX_CACHED_LEAF_AGE: Duration = Duration::days(300);

#[derive(Debug, Clone)]
struct CachedLeaf {
    key: Arc<CertifiedKey>,
    issued_at: OffsetDateTime,
}

impl CachedLeaf {
    fn is_fresh(&self, now: OffsetDateTime) -> bool {
        now - self.issued_at < MAX_CACHED_LEAF_AGE
    }
}

#[derive(Debug, Default)]
struct CertificateCache {
    entries: HashMap<String, CachedLeaf>,
    lru_order: VecDeque<String>,
}

impl CertificateCache {
    fn touch(&mut self, host: &str) {
        if self.lru_order.back().map(String::as_str) == Some(host) {
            return;
        }
        if let Some(pos) = self.lru_order.iter().position(|item| item == host) {
            self.lru_order.remove(pos);
        }
        self.lru_order.push_back(host.to_owned());
    }

    fn get_fresh(&mut self, host: &str, now: OffsetDateTime) -> Option<Arc<CertifiedKey>> {
        let key = self
            .entries
            .get(host)
            .filter(|leaf| leaf.is_fresh(now))
            .map(|leaf| leaf.key.clone())?;
        self.touch(host);
        Some(key)
    }

    fn insert(&mut self, host: String, key: Arc<CertifiedKey>, issued_at: OffsetDateTime) {
        let leaf = CachedLeaf { key, issued_at };
        if let Some(existing) = self.entries.get_mut(&host) {
            *existing = leaf;
            self.touch(&host);
            return;
        }
        if self.entries.len() >= MAX_CACHED_LEAF_CERTIFICATES
            && let Some(oldest) = self.lru_order.pop_front()
        {
            self.entries.remove(&oldest);
        }
        self.lru_order.push_back(host.clone());
        self.entries.insert(host, leaf);
    }
}

struct InFlightGuard<'a> {
    map: &'a Mutex<HashMap<String, InFlightEntry>>,
    host: String,
    entry: InFlightEntry,
    result: Option<Option<Arc<CertifiedKey>>>,
}

impl Drop for InFlightGuard<'_> {
    fn drop(&mut self) {
        let value = self.result.take().unwrap_or(None);
        {
            let mut slot = self
                .entry
                .0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *slot = Some(value);
            self.entry.1.notify_all();
        }
        let mut map = self
            .map
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        map.remove(&self.host);
    }
}

// `CertAuthority` holds an rcgen `Issuer`, which is not `Debug`; provide a
// minimal manual impl so the resolver can derive/participate in `Debug`.
impl std::fmt::Debug for CertAuthority {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CertAuthority").finish_non_exhaustive()
    }
}

impl DynamicCertResolver {
    pub fn new(ca: Arc<CertAuthority>) -> Self {
        Self {
            ca,
            cache: Mutex::new(CertificateCache::default()),
            in_flight: Mutex::new(HashMap::new()),
            #[cfg(test)]
            issue_count: AtomicUsize::new(0),
        }
    }

    /// Get a cached certified key for `host`, or mint and cache a new one with
    /// per-host singleflight deduplication.
    pub(crate) fn certified_key(&self, host: &str) -> Option<Arc<CertifiedKey>> {
        let normalized = normalize_host_cow(host);
        let now = OffsetDateTime::now_utc();
        if let Some(existing) = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_fresh(normalized.as_ref(), now)
        {
            return Some(existing);
        }

        let host_key = normalized.into_owned();
        let leader_entry = {
            let mut in_flight = self
                .in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing_flight) = in_flight.get(&host_key) {
                let waiter = existing_flight.clone();
                drop(in_flight);
                let mut slot = waiter
                    .0
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                while slot.is_none() {
                    slot = waiter
                        .1
                        .wait(slot)
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                }
                return slot.clone().flatten();
            }
            let entry: InFlightEntry = Arc::new((Mutex::new(None), Condvar::new()));
            in_flight.insert(host_key.clone(), entry.clone());
            entry
        };

        let mut guard = InFlightGuard {
            map: &self.in_flight,
            host: host_key.clone(),
            entry: leader_entry,
            result: None,
        };

        // Re-check cache in case another leader finished just before we registered.
        if let Some(existing) = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_fresh(&host_key, now)
        {
            guard.result = Some(Some(existing.clone()));
            return Some(existing);
        }

        #[cfg(test)]
        self.issue_count.fetch_add(1, Ordering::SeqCst);

        let (chain, key_der) = match self.ca.issue_leaf(&host_key) {
            Ok(pair) => pair,
            Err(error) => {
                warn!("failed to issue leaf for {host_key}: {error:#}");
                guard.result = Some(None);
                return None;
            }
        };

        let signing_key = match any_supported_type(&key_der) {
            Ok(k) => k,
            Err(error) => {
                warn!("unsupported leaf key type for {host_key}: {error}");
                guard.result = Some(None);
                return None;
            }
        };

        let certified = Arc::new(CertifiedKey::new(chain, signing_key));
        debug!("issued leaf certificate for {host_key}");
        let mut cache = self
            .cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        cache.insert(host_key, certified.clone(), now);
        drop(cache);
        guard.result = Some(Some(certified.clone()));
        Some(certified)
    }

    /// Expose the cache size for testing.
    #[cfg(test)]
    pub(crate) fn cache_len(&self) -> usize {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .len()
    }

    /// Whether a leaf certificate is cached for `host`. Test-only: used to
    /// assert that tunneled (non-intercepted) hosts never get a cert minted.
    #[cfg(test)]
    pub(crate) fn has_cached_key(&self, host: &str) -> bool {
        self.cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .entries
            .contains_key(normalize_host_cow(host).as_ref())
    }
}

impl ResolvesServerCert for DynamicCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let host = client_hello.server_name().unwrap_or("localhost");
        self.certified_key(host)
    }
}

/// QUIC-only gate: check SNI before consulting the shared certificate factory.
#[cfg(feature = "http3")]
pub(crate) struct Http3CertResolver {
    inner: Arc<DynamicCertResolver>,
    policy: Arc<dyn Fn(&str) -> bool + Send + Sync>,
}

#[cfg(feature = "http3")]
impl Http3CertResolver {
    pub(crate) fn new(
        inner: Arc<DynamicCertResolver>,
        policy: Arc<dyn Fn(&str) -> bool + Send + Sync>,
    ) -> Self {
        Self { inner, policy }
    }
}

#[cfg(feature = "http3")]
impl std::fmt::Debug for Http3CertResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Http3CertResolver").finish_non_exhaustive()
    }
}

#[cfg(feature = "http3")]
impl ResolvesServerCert for Http3CertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let host = client_hello.server_name()?;
        if !(self.policy)(host) {
            return None;
        }
        self.inner.certified_key(host)
    }
}

/// Per-CONNECT resolver that uses the tunnel authority when the ClientHello has
/// no SNI. IP-address TLS clients do not send SNI, but rustls can still verify an
/// IP-SAN certificate, so the CONNECT target is the correct fallback identity.
#[derive(Debug)]
pub(crate) struct TunnelCertResolver {
    inner: Arc<DynamicCertResolver>,
    fallback_host: String,
}

impl TunnelCertResolver {
    pub(crate) fn new(inner: Arc<DynamicCertResolver>, fallback_host: String) -> Self {
        Self {
            inner,
            fallback_host,
        }
    }
}

impl ResolvesServerCert for TunnelCertResolver {
    fn resolve(&self, client_hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        let host = client_hello.server_name().unwrap_or(&self.fallback_host);
        self.inner.certified_key(host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ca::CertAuthority;

    fn make_ca() -> Arc<CertAuthority> {
        let (cert_pem, key_pem) = CertAuthority::generate_root().unwrap();
        Arc::new(CertAuthority::from_pem(cert_pem, &key_pem).unwrap())
    }

    #[test]
    fn resolve_returns_cert_for_sni() {
        let ca = make_ca();
        let resolver = DynamicCertResolver::new(ca);

        // Use the internal method directly
        let cert = resolver.certified_key("example.com");
        assert!(cert.is_some(), "should return a cert for valid host");
    }

    #[test]
    fn resolve_caches_same_arc_on_repeat() {
        let ca = make_ca();
        let resolver = DynamicCertResolver::new(ca);

        let c1 = resolver.certified_key("example.com").unwrap();
        assert_eq!(resolver.cache_len(), 1);

        let c2 = resolver.certified_key("example.com").unwrap();
        assert_eq!(resolver.cache_len(), 1, "cache should not grow on repeat");

        // Same Arc (pointer identity)
        assert!(Arc::ptr_eq(&c1, &c2), "must return the same cached Arc");
    }

    #[test]
    fn resolve_ip_sni_works() {
        let ca = make_ca();
        let resolver = DynamicCertResolver::new(ca);
        let cert = resolver.certified_key("127.0.0.1");
        assert!(cert.is_some(), "should handle IP SNI");
    }

    #[test]
    fn resolve_different_hosts_separate_cache() {
        let ca = make_ca();
        let resolver = DynamicCertResolver::new(ca);

        let _a = resolver.certified_key("foo.example.com").unwrap();
        let _b = resolver.certified_key("bar.example.com").unwrap();
        assert_eq!(
            resolver.cache_len(),
            2,
            "different hosts = separate entries"
        );
    }
    #[test]
    fn leaf_certificate_cache_evicts_oldest_entries() {
        let resolver = DynamicCertResolver::new(make_ca());
        let key = resolver.certified_key("first.example").unwrap();
        let now = OffsetDateTime::now_utc();
        let mut cache = resolver.cache.lock().unwrap();
        for n in 0..MAX_CACHED_LEAF_CERTIFICATES {
            cache.insert(format!("host-{n}.example"), key.clone(), now);
        }
        assert_eq!(cache.entries.len(), MAX_CACHED_LEAF_CERTIFICATES);
        assert!(!cache.entries.contains_key("first.example"));
        assert!(cache.entries.contains_key("host-0.example"));
    }

    #[test]
    fn leaf_certificate_cache_refreshes_lru_on_hit_and_overwrite() {
        let resolver = DynamicCertResolver::new(make_ca());
        let key = resolver.certified_key("first.example").unwrap();
        let now = OffsetDateTime::now_utc();
        let mut cache = resolver.cache.lock().unwrap();
        for n in 0..(MAX_CACHED_LEAF_CERTIFICATES - 1) {
            cache.insert(format!("host-{n}.example"), key.clone(), now);
        }
        // Hit refreshes first.example to MRU so host-0.example is evicted instead.
        assert!(cache.get_fresh("first.example", now).is_some());
        cache.insert("new-1.example".to_string(), key.clone(), now);
        assert!(cache.entries.contains_key("first.example"));
        assert!(!cache.entries.contains_key("host-0.example"));

        // Overwrite refreshes host-1.example to MRU so host-2.example is evicted instead.
        cache.insert("host-1.example".to_string(), key.clone(), now);
        cache.insert("new-2.example".to_string(), key, now);
        assert!(cache.entries.contains_key("host-1.example"));
        assert!(!cache.entries.contains_key("host-2.example"));
    }

    #[test]
    fn concurrent_cold_lookups_deduplicate_via_singleflight() {
        let resolver = Arc::new(DynamicCertResolver::new(make_ca()));
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let resolver = resolver.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    resolver.certified_key("cold.example").unwrap()
                })
            })
            .collect();
        let results: Vec<_> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        for cert in &results[1..] {
            assert!(Arc::ptr_eq(&results[0], cert));
        }
        assert_eq!(resolver.issue_count.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn resolve_normalizes_case_trailing_dot_and_ipv6_brackets() {
        let resolver = DynamicCertResolver::new(make_ca());
        let first = resolver.certified_key("Example.COM.").unwrap();
        let second = resolver.certified_key("example.com").unwrap();
        assert!(Arc::ptr_eq(&first, &second));
        assert_eq!(resolver.cache_len(), 1);

        let v6_bracketed = resolver.certified_key("[::1]").unwrap();
        let v6_bare = resolver.certified_key("::1").unwrap();
        assert!(Arc::ptr_eq(&v6_bracketed, &v6_bare));
        assert_eq!(resolver.cache_len(), 2);
    }

    #[test]
    fn resolve_refreshes_expired_cached_leaf() {
        let resolver = DynamicCertResolver::new(make_ca());
        let stale = resolver.certified_key("aging.example").unwrap();
        {
            let mut cache = resolver.cache.lock().unwrap();
            cache.insert(
                "aging.example".to_string(),
                stale.clone(),
                OffsetDateTime::now_utc() - MAX_CACHED_LEAF_AGE - Duration::days(1),
            );
        }
        let refreshed = resolver.certified_key("aging.example").unwrap();
        assert!(!Arc::ptr_eq(&stale, &refreshed));
    }
}
