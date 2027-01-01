//! mitm-proxy based proxy — plugs ace-engine's blocking, safe-search, and
//! resistance-script injection into mitm-proxy's inspect points.
//!
//! Traffic redirection is handled by the `ace-tun` crate: a WinTun virtual
//! adapter feeds a userland TCP/IP stack, which terminates each flow and hands
//! it to this proxy. It replaces an earlier WinDivert packet-interception layer
//! whose per-packet process attribution leaked HTTP/3 traffic and ignored IPv6.

pub mod blocked_attempts;
pub mod certificates;
pub mod constants;

pub use blocked_attempts::BlockedAttemptRecorder;
pub use certificates::{install_certificate, prepare_certificates};
pub use constants::*;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;

use ace_core::{BlockingResult, SafeSearchEnforcement};
use ace_db::EngineDB;
use async_trait::async_trait;
use bytes::Bytes;
use eyre::{Context, Result};
use http::StatusCode;
use mitm_proxy::{
    BufferedRequest, BufferedResponse, ConnMeta, ConnectAction, InterceptDecider, MitmProxy,
    ProxyConfig, RequestAction, RequestBodyMode, RequestInspector, ResponseAction,
    ResponseBodyMode, ResponseInspector,
};
use tokio::sync::Semaphore;
use tracing::{debug, error, info, warn};

use ace_html_injection::csp::{
    csp_headers_block_script_injection, generate_nonce, modify_csp_headers_with_nonce,
};
use ace_html_injection::injection::{
    PrefixInjectionOutcome, inject_scripts_prefix_with_nonce, inject_scripts_with_nonce,
};

use async_compression::tokio::bufread::{BrotliDecoder, DeflateDecoder, GzipDecoder, ZstdDecoder};

use ace_tun::{ConnectionInfo, Rule, RuleAction, RuleProtocol, TunRedirect};

// ---------------------------------------------------------------------------
// Policy traits decoupling proxy runtime from engine's NetworkManager
// ---------------------------------------------------------------------------

/// Read-only point-in-time policy snapshot evaluated on proxy hot paths.
pub trait ProxyPolicySnapshot: Send + Sync + std::fmt::Debug {
    fn connect_host_policy_if_cached(&self, host: &str) -> Option<(BlockingResult, bool)>;
    fn connect_host_policy(&self, host: &str) -> (BlockingResult, bool);
    fn evaluate_request_head_if_cached(
        &self,
        uri: &http::Uri,
        include_safe_search: bool,
    ) -> Option<(BlockingResult, Option<SafeSearchEnforcement>)>;
    fn evaluate_request_head(
        &self,
        uri: &http::Uri,
        include_safe_search: bool,
    ) -> (BlockingResult, Option<SafeSearchEnforcement>);
    fn connect_host_policy_with_block_if_cached(
        &self,
        host: &str,
    ) -> Option<(BlockingResult, bool, Option<uuid::Uuid>)> {
        self.connect_host_policy_if_cached(host)
            .map(|(result, inspect)| (result, inspect, None))
    }
    fn connect_host_policy_with_block(
        &self,
        host: &str,
    ) -> (BlockingResult, bool, Option<uuid::Uuid>) {
        let (result, inspect) = self.connect_host_policy(host);
        (result, inspect, None)
    }
    fn evaluate_request_head_with_block_if_cached(
        &self,
        uri: &http::Uri,
        include_safe_search: bool,
    ) -> Option<(BlockingResult, Option<SafeSearchEnforcement>, Option<uuid::Uuid>)> {
        self.evaluate_request_head_if_cached(uri, include_safe_search)
            .map(|(result, safe_search)| (result, safe_search, None))
    }
    fn evaluate_request_head_with_block(
        &self,
        uri: &http::Uri,
        include_safe_search: bool,
    ) -> (BlockingResult, Option<SafeSearchEnforcement>, Option<uuid::Uuid>) {
        let (result, safe_search) = self.evaluate_request_head(uri, include_safe_search);
        (result, safe_search, None)
    }
    fn has_scripts_of(&self, host: &str) -> bool;
    fn get_resistance_scripts_of(&self, host: &str) -> Vec<String>;
}

/// Wait-free handle that yields the latest [`ProxyPolicySnapshot`] and signals
/// policy generation changes to the MITM proxy.
pub trait ProxyPolicyProvider: Send + Sync + std::fmt::Debug {
    fn load(&self) -> Arc<dyn ProxyPolicySnapshot>;
    fn subscribe_generation(&self) -> tokio::sync::watch::Receiver<u64>;
}

// ---------------------------------------------------------------------------
// ProxyAdapter — the inspect-point glue
// ---------------------------------------------------------------------------

/// Holds all state the inspectors need. Shared across all connections.
///
/// Hot-path inspection reads immutable [`ProxyPolicySnapshot`]s from `policy`
/// without contending with `NetworkManager` write locks, SQLite I/O, or
/// outbound HTTP requests.
pub struct ProxyAdapter {
    pub policy: Arc<dyn ProxyPolicyProvider>,
    pub blocked_attempts: Arc<BlockedAttemptRecorder>,
    pub html_injection_semaphore: Arc<Semaphore>,
}

pub const MAX_INJECTABLE_HTML_BYTES: usize = 16 * 1024 * 1024;
// Above the DOM rewrite threshold, switch to DOM-free `<head>` prefix injection
// up to mitm-proxy's 32 MiB response buffer ceiling so large real pages keep
// Resistance Mode while peak memory and decompression bombs stay bounded.
pub const MAX_PREFIX_INJECTABLE_HTML_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_CONCURRENT_HTML_INJECTIONS: usize = 2;

impl ProxyAdapter {
    /// Keep loopback traffic outside the interception and blocking path.
    pub fn is_local_host(host: &str) -> bool {
        let trimmed = host.trim_matches(['[', ']']).trim_end_matches('.');
        trimmed.eq_ignore_ascii_case("localhost")
            || trimmed
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    }

    async fn connect_host_policy_offloaded(
        snapshot: &Arc<dyn ProxyPolicySnapshot>,
        host: &str,
    ) -> (BlockingResult, bool, Option<uuid::Uuid>) {
        if let Some(cached) = snapshot.connect_host_policy_with_block_if_cached(host) {
            return cached;
        }
        let snapshot_clone = Arc::clone(snapshot);
        let owned_host = host.to_owned();
        match tokio::task::spawn_blocking(move || {
            snapshot_clone.connect_host_policy_with_block(&owned_host)
        })
        .await
        {
            Ok(decision) => decision,
            Err(error) => {
                // AE-04 fail-open on unexpected blocking-task failure.
                warn!(%error, "connect host policy lookup task failed; failing open");
                (BlockingResult::NotBlocked, false, None)
            }
        }
    }

    async fn evaluate_request_head_offloaded(
        snapshot: &Arc<dyn ProxyPolicySnapshot>,
        uri: &http::Uri,
        include_safe_search: bool,
    ) -> (BlockingResult, Option<SafeSearchEnforcement>, Option<uuid::Uuid>) {
        if let Some(cached) =
            snapshot.evaluate_request_head_with_block_if_cached(uri, include_safe_search)
        {
            return cached;
        }
        let snapshot_clone = Arc::clone(snapshot);
        let owned_uri = uri.clone();
        match tokio::task::spawn_blocking(move || {
            snapshot_clone.evaluate_request_head_with_block(&owned_uri, include_safe_search)
        })
        .await
        {
            Ok(decision) => decision,
            Err(error) => {
                warn!(%error, "request head policy lookup task failed; failing open");
                (BlockingResult::NotBlocked, None, None)
            }
        }
    }

    async fn should_terminate_tunnel_with_snapshot(
        snapshot: &Arc<dyn ProxyPolicySnapshot>,
        authority: &http::uri::Authority,
        is_intercepted: bool,
    ) -> bool {
        let host = authority.host();
        if Self::is_local_host(host) {
            return false;
        }

        let (blocking_result, requires_interception, _matched_block) =
            Self::connect_host_policy_offloaded(snapshot, host).await;
        if blocking_result.is_blocked() {
            // Only hostname-level HTTPS blocks use an intercepted TLS response.
            // IP targets and other ports must terminate even if intercepted.
            return is_ip_literal_host(host)
                || authority.port_u16().unwrap_or(443) != 443
                || !is_intercepted;
        }
        requires_interception != is_intercepted
    }

    /// Build a 404 + Clear-Site-Data response matching the mitm-proxy handler.
    fn blocked_response() -> http::Response<Bytes> {
        http::Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header("Clear-Site-Data", "\"cache\", \"storage\"")
            .header(http::header::CACHE_CONTROL, "no-store")
            .body(Bytes::new())
            .expect("Failed to build block response")
    }
}

fn is_ip_literal_host(host: &str) -> bool {
    host.trim_matches(['[', ']'])
        .trim_end_matches('.')
        .parse::<std::net::IpAddr>()
        .is_ok()
}

fn strip_host_port(host_header: &str) -> &str {
    if let Some(rest) = host_header.strip_prefix('[') {
        return match rest.find(']') {
            Some(end_index) => &host_header[..end_index + 2],
            None => host_header,
        };
    }
    if host_header.parse::<std::net::Ipv6Addr>().is_ok() {
        return host_header;
    }
    match host_header.rfind(':') {
        Some(colon_index)
            if host_header[colon_index + 1..]
                .bytes()
                .all(|byte| byte.is_ascii_digit()) =>
        {
            &host_header[..colon_index]
        }
        _ => host_header,
    }
}

fn request_host(req_head: &http::request::Parts) -> Option<&str> {
    req_head.uri.host().or_else(|| {
        req_head
            .headers
            .get(http::header::HOST)
            .and_then(|value| value.to_str().ok())
            .map(strip_host_port)
    })
}

fn is_html_content_type(headers: &http::HeaderMap) -> bool {
    headers
        .get(http::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .is_some_and(|media_type| media_type.trim().eq_ignore_ascii_case("text/html"))
}

pub fn hosts_equal_ignore_case(left: &str, right: &str) -> bool {
    left.trim_matches(['[', ']'])
        .trim_end_matches('.')
        .eq_ignore_ascii_case(right.trim_matches(['[', ']']).trim_end_matches('.'))
}

pub fn is_supported_injection_encoding(headers: &http::HeaderMap) -> bool {
    let mut values = headers.get_all(http::header::CONTENT_ENCODING).iter();
    let Some(raw_encoding) = values.next() else {
        return true;
    };
    // Reject repeated Content-Encoding headers instead of decoding only the first.
    if values.next().is_some() {
        return false;
    }
    let Ok(encoding) = raw_encoding.to_str() else {
        return false;
    };
    let trimmed = encoding.trim();
    trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("identity")
        || trimmed.eq_ignore_ascii_case("gzip")
        || trimmed.eq_ignore_ascii_case("x-gzip")
        || trimmed.eq_ignore_ascii_case("deflate")
        || trimmed.eq_ignore_ascii_case("br")
        || trimmed.eq_ignore_ascii_case("zstd")
}

enum HtmlInjectionOutcome {
    Injected(String),
    SkippedHeadNotFound,
    SkippedOversized,
    SkippedNonUtf8(std::str::Utf8Error),
    UnsupportedEncoding,
    DecompressFailed(std::io::Error),
}

/// Polls an in-memory `async_compression` decoder synchronously so
/// decompression, UTF-8 validation, and HTML rewriting share one
/// `spawn_blocking` call without creating a nested Tokio runtime.
pub fn decompress_html_sync(
    content_encoding: &str,
    body_bytes: Bytes,
    max_bytes: usize,
) -> Result<Vec<u8>, std::io::Error> {
    let initial_capacity = body_bytes.len().saturating_mul(3).min(max_bytes + 1);
    let cursor = std::io::Cursor::new(body_bytes);
    let mut decoder: Box<dyn tokio::io::AsyncRead + Unpin> = match content_encoding {
        "gzip" | "x-gzip" => Box::new(GzipDecoder::new(cursor)),
        "deflate" => Box::new(DeflateDecoder::new(cursor)),
        "br" => Box::new(BrotliDecoder::new(cursor)),
        "zstd" => Box::new(ZstdDecoder::new(cursor)),
        other => {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                format!("unsupported content encoding: {other}"),
            ));
        }
    };

    let waker = std::task::Waker::noop();
    let mut context = std::task::Context::from_waker(waker);
    let mut decoded = Vec::with_capacity(initial_capacity);
    let mut chunk = [0_u8; 8192];

    loop {
        let remaining = (max_bytes + 1).saturating_sub(decoded.len());
        if remaining == 0 {
            break;
        }
        let slice_len = remaining.min(chunk.len());
        let mut read_buf = tokio::io::ReadBuf::new(&mut chunk[..slice_len]);
        match std::pin::Pin::new(decoder.as_mut()).poll_read(&mut context, &mut read_buf) {
            std::task::Poll::Ready(Ok(())) => {
                let filled = read_buf.filled();
                if filled.is_empty() {
                    break;
                }
                if decoded.len() + filled.len() > decoded.capacity() {
                    let hard_limit = max_bytes + 1;
                    let grown = decoded.capacity().saturating_mul(2).min(hard_limit);
                    let needed = (decoded.len() + filled.len()).max(grown);
                    decoded.reserve_exact(needed - decoded.len());
                }
                decoded.extend_from_slice(filled);
            }
            std::task::Poll::Ready(Err(error)) => return Err(error),
            std::task::Poll::Pending => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "in-memory decompression unexpectedly returned Pending",
                ));
            }
        }
    }

    Ok(decoded)
}

fn is_injectable_html_response(response: &BufferedResponse) -> bool {
    let status = response.status();
    if !status.is_success() || matches!(status, StatusCode::NO_CONTENT | StatusCode::RESET_CONTENT)
    {
        return false;
    }
    if !is_html_content_type(response.headers()) {
        return false;
    }
    if !is_supported_injection_encoding(response.headers()) {
        return false;
    }
    if let Some(content_length) = response
        .headers()
        .get(http::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<usize>().ok())
        && content_length > MAX_PREFIX_INJECTABLE_HTML_BYTES
    {
        return false;
    }
    true
}

/// Preserve unrelated query bytes while replacing every decoded occurrence
/// of the enforced key. Substrings and conflicting duplicates are not proof
/// that Safe Search is enabled.
pub fn enforced_query(query: &str, key: &str, value: &str) -> Option<String> {
    let mut matching_count = 0usize;
    let mut matches_expected_value = false;

    for (name, param_value) in url::form_urlencoded::parse(query.as_bytes()) {
        if name == key {
            matching_count += 1;
            matches_expected_value = param_value == value;
            if matching_count > 1 || !matches_expected_value {
                break;
            }
        }
    }

    if matching_count == 1 && matches_expected_value {
        return None;
    }

    let mut rewritten = String::with_capacity(query.len() + key.len() + value.len() + 2);
    for part in query.split('&') {
        if part.is_empty()
            || url::form_urlencoded::parse(part.as_bytes()).any(|(name, _)| name == key)
        {
            continue;
        }
        if !rewritten.is_empty() {
            rewritten.push('&');
        }
        rewritten.push_str(part);
    }
    let enforced = url::form_urlencoded::Serializer::new(rewritten)
        .append_pair(key, value)
        .finish();
    Some(enforced)
}

pub fn safe_search_redirect(location: &http::Uri) -> Option<BufferedResponse> {
    let header_value = http::HeaderValue::from_str(&location.to_string()).ok()?;
    http::Response::builder()
        .status(StatusCode::TEMPORARY_REDIRECT)
        .header(http::header::LOCATION, header_value)
        .body(Bytes::new())
        .ok()
}

fn is_top_level_document_request(req_head: &http::request::Parts) -> bool {
    req_head.method == http::Method::GET
        && req_head
            .headers
            .get("sec-fetch-dest")
            .and_then(|value| value.to_str().ok())
            .is_some_and(|destination| destination.eq_ignore_ascii_case("document"))
}

#[async_trait]
impl RequestInspector for ProxyAdapter {
    /// Enforce hostname-only rules before TLS decryption and retain the
    /// interception decision for features needing the full HTTP request.
    async fn inspect_connect(
        &self,
        _meta: &ConnMeta,
        authority: &http::uri::Authority,
    ) -> ConnectAction {
        let host = authority.host();

        if Self::is_local_host(host) {
            return ConnectAction::Continue;
        }

        let snapshot = self.policy.load();
        let (blocking_result, _requires_interception, matched_block) =
            Self::connect_host_policy_offloaded(&snapshot, host).await;

        if blocking_result.is_blocked() {
            self.blocked_attempts.record_block(matched_block);
            // CONNECT is outside the origin's TLS session. To make
            // Clear-Site-Data effective, deliver the block response inside
            // browser-side TLS, with no upstream connection permitted.
            if authority.port_u16().unwrap_or(443) == 443 && !is_ip_literal_host(host) {
                return ConnectAction::Intercept(Self::blocked_response());
            }
            // IP targets and non-HTTPS CONNECT retain an immediate deny.
            // Their inner HTTP origin may not match the CONNECT target.
            return ConnectAction::Respond(Self::blocked_response());
        }

        ConnectAction::Continue
    }

    /// Recheck established tunnels against the current policy. A newly blocked
    /// host or changed interception requirement invalidates the original flow.
    async fn should_terminate_tunnel(
        &self,
        authority: &http::uri::Authority,
        is_intercepted: bool,
    ) -> bool {
        let snapshot = self.policy.load();
        Self::should_terminate_tunnel_with_snapshot(&snapshot, authority, is_intercepted).await
    }

    async fn should_terminate_blocked_tunnel(&self, authority: &http::uri::Authority) -> bool {
        // A synthetic 404 is tied to the original blocked CONNECT. Once the
        // hostname becomes allowed, close it even if another rule still needs
        // TLS inspection, so a new CONNECT uses the current policy.
        let snapshot = self.policy.load();
        !Self::connect_host_policy_offloaded(&snapshot, authority.host())
            .await
            .0
            .is_blocked()
    }

    async fn should_terminate_upgraded(&self, meta: &ConnMeta, uri: &http::Uri) -> bool {
        let snapshot = self.policy.load();
        if let Ok(authority) = meta.authority.parse::<http::uri::Authority>() {
            if meta.is_tls
                && Self::should_terminate_tunnel_with_snapshot(&snapshot, &authority, true).await
            {
                return true;
            }
            // Transparent HTTP carries the actual original TCP destination
            // in ConnMeta; its HTTP URI can identify a separate virtual host.
            // A later IP policy change must terminate the stream too.
            if !meta.is_tls
                && Self::connect_host_policy_offloaded(&snapshot, authority.host())
                    .await
                    .0
                    .is_blocked()
            {
                return true;
            }
        }
        !matches!(
            Self::evaluate_request_head_offloaded(&snapshot, uri, false)
                .await
                .0,
            BlockingResult::NotBlocked
        )
    }

    async fn inspect_request_head(
        &self,
        meta: &ConnMeta,
        req: &mut BufferedRequest,
    ) -> RequestAction {
        let uri = req.uri();
        let method = req.method();
        let host = uri.host();

        debug!(
            proto = %meta.protocol,
            client = %meta.client_addr,
            tls = meta.is_tls,
            authority = %meta.authority,
            method = %method,
            version = ?req.version(),
            path = %uri.path(),
            host = ?host,
            "proxy request"
        );

        // ── Bypass check ───────────────────────────────────────────
        let Some(host) = host else {
            return RequestAction::Continue;
        };
        if Self::is_local_host(host) {
            return RequestAction::Continue;
        }

        // ── Block check & safe-search enforcement ──────────────────
        let snapshot = self.policy.load();
        let (blocking_result, safe_search_enforcement, matched_block) =
            Self::evaluate_request_head_offloaded(&snapshot, uri, method != http::Method::CONNECT)
                .await;

        // Explicit blocks take precedence over Safe Search redirects.
        if !matches!(blocking_result, BlockingResult::NotBlocked) {
            self.blocked_attempts.record_block(matched_block);
            return RequestAction::Respond(Self::blocked_response());
        }

        if let Some(enforcement) = safe_search_enforcement {
            match enforcement {
                SafeSearchEnforcement::DomainRedirection { target_host } => {
                    if !hosts_equal_ignore_case(host, &target_host) {
                        let mut new_uri_parts = uri.clone().into_parts();
                        match http::uri::Authority::from_str(&target_host).ok().and_then(
                            |authority| {
                                new_uri_parts.authority = Some(authority);
                                http::uri::Uri::from_parts(new_uri_parts).ok()
                            },
                        ) {
                            Some(new_uri) => {
                                info!("Redirecting safe-search host: {} -> {}", host, target_host);
                                if let Some(response) = safe_search_redirect(&new_uri) {
                                    return RequestAction::Respond(response);
                                }
                                warn!(
                                    host,
                                    target_host,
                                    "Failed to encode safe-search domain redirect Location header; failing closed"
                                );
                                return RequestAction::Respond(ProxyAdapter::blocked_response());
                            }
                            None => {
                                warn!(
                                    host,
                                    target_host,
                                    "Failed to construct safe-search domain redirect URI"
                                );
                            }
                        }
                    }
                }
                SafeSearchEnforcement::QueryParameter { key, value } => {
                    let query = uri.query().unwrap_or("");
                    if let Some(new_query) = enforced_query(query, &key, &value) {
                        let mut new_uri_parts = uri.clone().into_parts();
                        let path = uri.path();
                        match http::uri::PathAndQuery::from_str(&format!("{path}?{new_query}"))
                            .ok()
                            .and_then(|path_and_query| {
                                new_uri_parts.path_and_query = Some(path_and_query);
                                http::uri::Uri::from_parts(new_uri_parts).ok()
                            }) {
                            Some(new_uri) => {
                                info!("Applying safe-search query parameters for host={host}");
                                if let Some(response) = safe_search_redirect(&new_uri) {
                                    return RequestAction::Respond(response);
                                }
                                warn!(
                                    host,
                                    "Failed to encode safe-search query redirect Location header; failing closed"
                                );
                                return RequestAction::Respond(ProxyAdapter::blocked_response());
                            }
                            None => {
                                warn!(host, "Failed to construct safe-search query redirect URI");
                            }
                        }
                    }
                }
            }
        }

        RequestAction::Continue
    }

    fn request_body_mode(&self, _meta: &ConnMeta, _req: &BufferedRequest) -> RequestBodyMode {
        RequestBodyMode::Stream
    }

    async fn inspect_request(&self, meta: &ConnMeta, req: &mut BufferedRequest) -> RequestAction {
        self.inspect_request_head(meta, req).await
    }
}

/// Set on an upstream response head only when decrypted HTML needs scripts.
#[derive(Clone, Copy)]
struct NeedsScriptInjection;

#[async_trait]
impl ResponseInspector for ProxyAdapter {
    async fn inspect_response_head(
        &self,
        meta: &ConnMeta,
        req_head: &http::request::Parts,
        res: &mut BufferedResponse,
    ) -> ResponseAction {
        debug!(
            proto = %meta.protocol,
            client = %meta.client_addr,
            tls = meta.is_tls,
            authority = %meta.authority,
            method = %req_head.method,
            path = %req_head.uri.path(),
            status = %res.status(),
            content_type = ?res.headers().get(http::header::CONTENT_TYPE),
            "proxy response head"
        );

        // Most HTML documents do not need mutation. Decide *before* reading the
        // body so those responses can stream to the browser immediately.
        if is_top_level_document_request(req_head)
            && is_injectable_html_response(res)
            && !csp_headers_block_script_injection(res.headers())
            && let Some(host) = request_host(req_head)
        {
            if self.policy.load().has_scripts_of(host) {
                res.extensions_mut().insert(NeedsScriptInjection);
            }
        }

        ResponseAction::Continue
    }

    /// Buffer only top-level HTML documents eligible for script injection;
    /// other response bodies remain streamed to avoid unnecessary allocations.
    fn response_body_mode(
        &self,
        _meta: &ConnMeta,
        req_head: &http::request::Parts,
        res: &BufferedResponse,
    ) -> ResponseBodyMode {
        let _ = req_head;
        if res.extensions().get::<NeedsScriptInjection>().is_some() {
            ResponseBodyMode::Buffer
        } else {
            ResponseBodyMode::Stream
        }
    }

    async fn inspect_response(
        &self,
        _meta: &ConnMeta,
        req_head: &http::request::Parts,
        res: &mut BufferedResponse,
    ) -> ResponseAction {
        // Inject only into confirmed top-level HTML documents with a body-bearing
        // success status. Guessing from Accept can target sandboxed iframes, and
        // mutating 304/204/3xx responses violates HTTP framing semantics.
        if !is_top_level_document_request(req_head) || !is_injectable_html_response(res) {
            return ResponseAction::Continue;
        }

        let Some(host) = request_host(req_head).map(str::to_owned) else {
            return ResponseAction::Continue;
        };

        let scripts = self.policy.load().get_resistance_scripts_of(&host);
        if scripts.is_empty() {
            return ResponseAction::Continue;
        }

        if csp_headers_block_script_injection(res.headers()) {
            debug!(
                %host,
                "skipping resistance injection because CSP sandbox forbids scripts"
            );
            return ResponseAction::Continue;
        }

        // Detect and decode compression with a strict decompressed size cap to
        // prevent decompression bombs from exhausting service memory.
        let content_encoding = res
            .headers()
            .get(http::header::CONTENT_ENCODING)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();

        let is_uncompressed = content_encoding.is_empty() || content_encoding == "identity";
        if is_uncompressed && res.body().len() > MAX_PREFIX_INJECTABLE_HTML_BYTES {
            warn!(
                %host,
                limit = MAX_PREFIX_INJECTABLE_HTML_BYTES,
                "skipping resistance injection because uncompressed HTML exceeded safety limit"
            );
            return ResponseAction::Continue;
        }

        // Cap concurrent HTML decompression/DOM-rewrite tasks to bound peak memory.
        let Ok(_injection_permit) = self.html_injection_semaphore.acquire().await else {
            return ResponseAction::Continue;
        };

        // Generate one nonce and apply it to every enforcing CSP header.
        // Browsers enforce repeated CSP headers independently, so every
        // policy must authorize the injected scripts.
        let nonce = generate_nonce();
        let body_bytes = res.body().clone();
        let host_for_injection = host.clone();
        let nonce_for_injection = nonce.clone();

        // Decompression, UTF-8 validation, and HTML rewriting are all
        // CPU/memory-bound; run them together in one blocking task off Tokio workers.
        // Documents above MAX_INJECTABLE_HTML_BYTES use DOM-free `<head>` prefix
        // injection to avoid 4-8x DOM memory amplification while keeping Resistance Mode active.
        let outcome = match tokio::task::spawn_blocking(move || {
            let html_string = if content_encoding.is_empty() || content_encoding == "identity" {
                match std::str::from_utf8(&body_bytes) {
                    Ok(text) => text.to_owned(),
                    Err(error) => return HtmlInjectionOutcome::SkippedNonUtf8(error),
                }
            } else {
                match content_encoding.as_str() {
                    "gzip" | "x-gzip" | "deflate" | "br" | "zstd" => {}
                    _ => return HtmlInjectionOutcome::UnsupportedEncoding,
                }
                let decoded_bytes = match decompress_html_sync(
                    &content_encoding,
                    body_bytes,
                    MAX_PREFIX_INJECTABLE_HTML_BYTES,
                ) {
                    Ok(bytes) => bytes,
                    Err(error) => return HtmlInjectionOutcome::DecompressFailed(error),
                };
                if decoded_bytes.len() > MAX_PREFIX_INJECTABLE_HTML_BYTES {
                    return HtmlInjectionOutcome::SkippedOversized;
                }
                match String::from_utf8(decoded_bytes) {
                    Ok(text) => text,
                    Err(error) => {
                        return HtmlInjectionOutcome::SkippedNonUtf8(error.utf8_error());
                    }
                }
            };

            if html_string.len() > MAX_INJECTABLE_HTML_BYTES {
                match inject_scripts_prefix_with_nonce(
                    &host_for_injection,
                    html_string,
                    &scripts,
                    &nonce_for_injection,
                ) {
                    PrefixInjectionOutcome::Injected(rewritten) => {
                        HtmlInjectionOutcome::Injected(rewritten)
                    }
                    PrefixInjectionOutcome::HeadNotFound => {
                        HtmlInjectionOutcome::SkippedHeadNotFound
                    }
                }
            } else {
                HtmlInjectionOutcome::Injected(inject_scripts_with_nonce(
                    &host_for_injection,
                    html_string,
                    &scripts,
                    &nonce_for_injection,
                ))
            }
        })
        .await
        {
            Ok(outcome) => outcome,
            Err(error) => {
                error!("Resistance script injection task failed for {host}: {error}");
                return ResponseAction::Continue;
            }
        };

        let new_html = match outcome {
            HtmlInjectionOutcome::Injected(rewritten) => {
                self.blocked_attempts.record_resistance_intervention();
                rewritten
            }
            HtmlInjectionOutcome::SkippedHeadNotFound => {
                warn!(
                    %host,
                    "skipping resistance injection for oversized HTML because no <head> insertion point was found"
                );
                return ResponseAction::Continue;
            }
            HtmlInjectionOutcome::SkippedOversized => {
                warn!(
                    %host,
                    limit = MAX_PREFIX_INJECTABLE_HTML_BYTES,
                    "skipping resistance injection because decompressed HTML exceeded hard safety limit"
                );
                return ResponseAction::Continue;
            }
            HtmlInjectionOutcome::SkippedNonUtf8(error) => {
                debug!(%host, %error, "skipping resistance injection for non-UTF-8 HTML body");
                return ResponseAction::Continue;
            }
            HtmlInjectionOutcome::UnsupportedEncoding => return ResponseAction::Continue,
            HtmlInjectionOutcome::DecompressFailed(error) => {
                error!("Failed to decompress body for {host}: {error}");
                return ResponseAction::Continue;
            }
        };

        modify_csp_headers_with_nonce(res.headers_mut(), &nonce);

        // The body is now context-specific (Resistance Mode state + CSP
        // nonce). Never let a browser cache this modified top-level response
        // and later reuse it for an iframe navigation, where a sandbox may
        // forbid the embedded Ace scripts. Origin validators also describe
        // the unmodified upstream body and are no longer valid.
        res.headers_mut().remove(http::header::CONTENT_ENCODING);
        res.headers_mut().remove(http::header::CONTENT_LENGTH);
        res.headers_mut().remove(http::header::ETAG);
        res.headers_mut().remove(http::header::LAST_MODIFIED);
        res.headers_mut().insert(
            http::header::CACHE_CONTROL,
            http::HeaderValue::from_static("no-store"),
        );
        res.headers_mut().append(
            http::header::VARY,
            http::HeaderValue::from_static("Sec-Fetch-Dest"),
        );

        *res.body_mut() = Bytes::from(new_html);

        ResponseAction::Continue
    }
}

// ---------------------------------------------------------------------------
// Interception contract
// ---------------------------------------------------------------------------

/// Keep HTTPS opaque by default. TLS is terminated only when the current Ace
/// policy for that host genuinely requires decrypted HTTP (regex/path rules,
/// URL exceptions, Safe Search rewriting, or Resistance script injection).
///
/// Hostname-only blocking forces a TLS response through `inspect_connect`.
/// Ordinary allowed browsing retains the browser's native TLS/HTTP fingerprint.
#[derive(Debug)]
pub struct ProxyInterceptDecider {
    policy: Arc<dyn ProxyPolicyProvider>,
    /// Production traffic always keeps loopback hosts (`localhost`, `127.0.0.1`,
    /// `::1`) outside MITM interception even when regex rules or Resistance Mode
    /// scripts are active. Only loopback end-to-end tests override this flag.
    exempt_local_hosts: bool,
}

impl ProxyInterceptDecider {
    pub fn new(policy: Arc<dyn ProxyPolicyProvider>) -> Self {
        Self {
            policy,
            exempt_local_hosts: true,
        }
    }

    pub fn new_allowing_loopback_for_test(policy: Arc<dyn ProxyPolicyProvider>) -> Self {
        Self {
            policy,
            exempt_local_hosts: false,
        }
    }
}

impl InterceptDecider for ProxyInterceptDecider {
    fn recover_hostname_for_ip_connect(&self) -> bool {
        true
    }

    fn inspect_plaintext_connect(&self) -> bool {
        true
    }

    fn should_intercept(&self, authority: &http::uri::Authority, sni: Option<&str>) -> bool {
        let host = authority.host();
        let policy_requires_interception =
            if self.exempt_local_hosts && ProxyAdapter::is_local_host(host) {
                false
            } else {
                self.policy.load().connect_host_policy(host).1
            };
        let should_intercept = policy_requires_interception;
        debug!(
            authority = %authority,
            sni = ?sni,
            policy_requires_interception,
            should_intercept,
            "proxy interception decision"
        );
        should_intercept
    }
}

/// Selective HTTP/3 admission while preserving client-certificate sites.
///
/// Hostname-level blocks can be enforced without an origin request; even a
/// client-certificate site receives a block response before the proxy dials
/// upstream. Request/response inspection for otherwise allowed origins still
/// uses TCP CONNECT, which has an asynchronous client-certificate probe before
/// the browser's TLS session is terminated. A QUIC certificate resolver is
/// synchronous and cannot safely perform that probe during the handshake.
/// Those origins are therefore denied H3 so browsers can retry over TCP.
pub fn http3_host_policy_admits(
    blocking_result: BlockingResult,
    _requires_request_inspection: bool,
) -> bool {
    blocking_result.is_blocked()
}

/// Wire the engine's inspection hooks and interception contract onto a
/// [`MitmProxy`].
pub fn wire_interception(
    config: ProxyConfig,
    request_inspector: Arc<dyn RequestInspector>,
    response_inspector: Arc<dyn ResponseInspector>,
    policy: Arc<dyn ProxyPolicyProvider>,
) -> MitmProxy {
    MitmProxy::new(config)
        .with_request_inspector(request_inspector)
        .with_response_inspector(response_inspector)
        .with_intercept_decider(Arc::new(ProxyInterceptDecider::new(policy)))
}

// ---------------------------------------------------------------------------
// AceProxy — lifecycle wrapper
// ---------------------------------------------------------------------------

/// Runs the mitm-proxy instance wired to the engine's blocking logic and
/// `ace-tun` (WinTun virtual adapter + userland TCP/IP stack).
pub struct AceProxy {
    adapter: Arc<ProxyAdapter>,
    statistics_db: Arc<EngineDB>,
    cert_dir: PathBuf,
    listen_addr: SocketAddr,
    http3_addr: SocketAddr,
    /// Shared with the background start-retry task (see [`AceProxy::start`]).
    tun: Arc<TunRedirect>,
}

// ── Rule constants (ported from proxybridge's configure_for_ace) ──────────

impl AceProxy {
    /// Create a new proxy service backed by `policy` and `statistics_db`.
    ///
    /// The proxy uses its own CA cert/key at
    /// `{cert_dir}/mitm_ca.pem` / `{cert_dir}/mitm_ca.key`.
    pub fn new(
        policy: Arc<dyn ProxyPolicyProvider>,
        statistics_db: Arc<EngineDB>,
        cert_dir: PathBuf,
        listen_port: u16,
    ) -> Result<Self> {
        if !cert_dir.exists() {
            std::fs::create_dir_all(&cert_dir)?;
        }

        // Select the actual loopback UDP destination before configuring TUN.
        // A later bind race is fatal to proxy startup, never a direct-UDP fallback.
        let http3_socket = std::net::UdpSocket::bind("127.0.0.1:0")
            .wrap_err("Failed to select the HTTP/3 proxy port")?;
        let http3_addr = http3_socket.local_addr()?;
        drop(http3_socket);

        // ── ace-tun: build and configure, but defer start ──────────────
        // The adapter must not exist before the proxy has bound its port, or
        // the first browser connections arrive with nowhere to go.
        let protected_browsers = browser_processes();
        let tun = TunRedirect::builder(format!("127.0.0.1:{}", listen_port))
            .wrap_err("Failed to create ace-tun builder")?
            .quic_policy(ace_tun::QuicPolicy::Intercept)
            .quic_proxy_addr(http3_addr)
            .protect_processes(&protected_browsers)
            // 1. Exempt ace-engine + ace-app from ALL interception
            .add_rule(Rule::new(EXEMPT_PROCESSES.join(";")).action(RuleAction::Direct))
            // 2. Allow all processes to reach localhost directly
            .add_rule(
                Rule::new("*")
                    .hosts("127.0.0.1;::1")
                    .action(RuleAction::Direct),
            )
            // 3. Keep local anonymity/proxy helpers from turning a browser's
            //    loopback connection into an uninspected external relay. Desktop
            //    VPN clients are intentionally allowed; platform enforcement
            //    prevents them from becoming a route-level bypass.
            .add_rule(Rule::new(LOCAL_PROXY_PROCESSES.join(";")).action(RuleAction::Block))
            // 4. Browser VPN/proxy extensions can hide the destination
            //    inside an HTTPS relay, beyond network-layer host filtering.
            //    Deny recognized extension relay domains for protected browsers
            //    only, using DNS attribution when available. Never block
            //    unrelated apps (including native VPN clients) on this basis;
            //    relay domains and encrypted/DoH destinations are not reliably
            //    discoverable, so this is defense in depth, not a guarantee.
            .add_rule(
                Rule::new(protected_browsers.clone())
                    .domains(VPN_EXTENSION_DOMAINS)
                    .action(RuleAction::Block),
            )
            // 5. Deny the audited encrypted extension relay port for protected
            //    browsers. Do not block all alternative ports: browsers also
            //    use them for legitimate web and non-web traffic.
            .add_rule(browser_https_proxy_relay_guard(&protected_browsers))
            // 6. Browser-only MITM: route browsers TCP 80/443 through proxy.
            .add_rule(
                Rule::new(protected_browsers)
                    .ports("80;443")
                    .protocol(RuleProtocol::Tcp)
                    .action(RuleAction::Proxy),
            )
            // Browser QUIC goes only to the local HTTP/3 listener; unsupported
            // or denied handshakes fall back to inspected TCP, never direct UDP.
            // 7. Catch-all: allow remaining traffic directly. On Linux the
            //    relay is SO_MARKed and returns to the normal RPDB (including a
            //    user VPN); on Windows WFP ensures protected applications cannot
            //    escape ACE by selecting another network interface.
            .add_rule(Rule::new("*").action(RuleAction::Direct))
            .proxy_config(
                ace_tun::ProxyConfig::http("127.0.0.1", listen_port)
                    .preserve_http_destination(true),
            )
            .on_log(|msg| tracing::info!("[ace-tun] {}", msg))
            .on_connection(|info: &ConnectionInfo| {
                tracing::debug!(
                    process = %info.process_name,
                    pid = info.pid,
                    dest_ip = %info.dest_ip,
                    dest_port = info.dest_port,
                    action = ?info.action,
                    proxy = %info.proxy_info,
                    "[ace-tun conn] flow decision"
                );
            })
            .build()
            .wrap_err("Failed to build ace-tun")?;

        info!(
            "ace-tun configured with 7 rules (platform route guard enabled; protected-browser \
             QUIC selectively blocked through H3; IPv4 + available IPv6), forwarding to 127.0.0.1:{} (deferred start)",
            listen_port
        );

        let adapter = Arc::new(ProxyAdapter {
            policy,
            blocked_attempts: Arc::new(BlockedAttemptRecorder::default()),
            html_injection_semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_HTML_INJECTIONS)),
        });

        let listen_addr = SocketAddr::from_str(&format!("127.0.0.1:{}", listen_port))?;

        Ok(Self {
            adapter,
            statistics_db,
            cert_dir,
            listen_addr,
            http3_addr,
            tun: Arc::new(tun),
        })
    }

    /// Start the proxy and block until it stops or encounters a fatal error.
    pub async fn start(&self) -> Result<()> {
        let cert_dir = self.cert_dir.clone();
        // One event-driven worker handles statistics for every browser protocol.
        // It is independent of network enforcement and never holds up a 404.
        let statistics_db = self.statistics_db.clone();
        let statistics_worker =
            tokio::spawn(self.adapter.blocked_attempts.clone().persist(statistics_db));

        #[allow(unused_mut)]
        // `run()` provisions both Ace certificates, including Firefox-specific
        // Linux trust policy, before starting either service. Avoid repeating
        // trust-store mutations here after the listener task has been spawned.
        let mut config = ProxyConfig::new(self.listen_addr, cert_dir)
            .install_ca(false)
            .with_http3(self.http3_addr)
            .preserve_client_cert_auth(true);

        // Disable upstream verification in dev (managed certificates may be
        // self-signed during development).
        #[cfg(debug_assertions)]
        {
            config = config.verify_upstream(false);
        }

        let adapter = self.adapter.clone();
        let h3_policy = adapter.policy.clone();
        let proxy = wire_interception(
            config,
            adapter.clone() as Arc<dyn RequestInspector>,
            adapter.clone() as Arc<dyn ResponseInspector>,
            adapter.policy.clone(),
        )
        .with_policy_change_rx(adapter.policy.subscribe_generation())
        .with_http3_sni_policy(Arc::new(move |host| {
            if ProxyAdapter::is_local_host(host) {
                return false;
            }
            // Wait-free policy snapshot load: works synchronously inside QUIC
            // certificate resolution without ever contending with writer locks.
            let (blocking_result, requires_inspection) = h3_policy.load().connect_host_policy(host);
            http3_host_policy_admits(blocking_result, requires_inspection)
        }));

        // Spawn the proxy first so it binds the port before ace-tun starts
        // diverting traffic. Starting in the other order would send the first
        // browser connections to a port nobody is listening on.
        let mut proxy_handle = tokio::spawn(async move { proxy.run().await });

        // Both listeners must be live before any browser traffic is redirected.
        tokio::select! {
            readiness = async {
                wait_for_proxy_listener(self.listen_addr, std::time::Duration::from_secs(10)).await?;
                wait_for_http3_listener(self.http3_addr, std::time::Duration::from_secs(10)).await
            } => {
                if let Err(error) = readiness {
                    proxy_handle.abort();
                    let _ = proxy_handle.await;
                    statistics_worker.abort();
                    return Err(error);
                }
            },
            result = &mut proxy_handle => {
                let error = match result {
                    Ok(Ok(())) => eyre::eyre!("mitm-proxy stopped before becoming ready"),
                    Ok(Err(error)) => error.wrap_err("mitm-proxy failed before becoming ready"),
                    Err(error) => eyre::eyre!("mitm-proxy task failed before becoming ready: {error}"),
                };
                statistics_worker.abort();
                return Err(error);
            }
        }

        info!("🚀 Proxy listening on {}", self.listen_addr);

        // NOW start ace-tun — the proxy is already listening.
        //
        // A failure here is deliberately non-fatal. Without administrator
        // rights we cannot create the adapter, and the right response is to
        // keep running unfiltered rather than to take the machine's networking
        // with us. Blocking silently stops working, which is bad; killing the
        // engine would be worse.
        let mut retry_task: Option<tokio::task::JoinHandle<()>> = None;
        let intercepting = match self.tun.start().await {
            Ok(()) => {
                info!(
                    "ace-tun started — intercepting browser traffic \
                     (IPv4 + available IPv6, QUIC selectively admitted)"
                );
                true
            }
            Err(ace_tun::Error::NotElevated) => {
                #[cfg(target_os = "windows")]
                let privilege_hint = "administrator privileges";
                #[cfg(target_os = "linux")]
                let privilege_hint = "root privileges or CAP_NET_ADMIN";
                #[cfg(target_os = "macos")]
                let privilege_hint = "root privileges";
                warn!(
                    "ace-tun needs {privilege_hint}; running WITHOUT traffic interception — sites \
                     will not be blocked. Restart the engine elevated to enable blocking."
                );
                false
            }
            Err(error) => {
                warn!(
                    "ace-tun failed to start ({error}); retrying in the background — sites will not be \
                     blocked until the tunnel comes up."
                );
                // Transient failures (freshly installed wintun.dll while the
                // Windows Installer is still finalizing, AV first-touch scans,
                // slow disks) clear within seconds to minutes. Keep trying in
                // the background so a later service restart is not required;
                // the retry is aborted at shutdown, which drops the adapter
                // and restores the routing table.
                #[cfg(target_os = "linux")]
                warn_if_running_kernel_modules_are_missing();
                retry_task = Some(spawn_tun_retry(self.tun.clone()));
                false
            }
        };

        let proxy_exit_error = tokio::select! {
            result = &mut proxy_handle => {
                Some(match result {
                    Ok(Ok(())) => eyre::eyre!("mitm-proxy stopped unexpectedly"),
                    Ok(Err(error)) => error.wrap_err("mitm-proxy runtime failure"),
                    Err(error) => eyre::eyre!("mitm-proxy task failed: {error}"),
                })
            }
            _ = tokio::signal::ctrl_c() => {
                info!("Received Ctrl+C, shutting down proxy...");
                None
            }
        };

        // Stop the background tunnel retry (if any) so a late success is torn
        // down with the proxy.
        if let Some(task) = retry_task {
            task.abort();
            let _ = task.await;
        }

        info!("\n🛑 Proxy shutting down.");

        // Tear the tunnel down before returning so the routing table is
        // restored even if the process lingers.
        // A delayed retry can start TUN even if the initial attempt failed.
        // Inspect live state after the retry task is joined before teardown.
        if intercepting || self.tun.is_running() {
            let stats = self.tun.stats();
            info!(
                "ace-tun stats: {} tcp / {} udp flows, {} blocked, {} quic dropped, \
                 {} multicast dropped, {} udp send errors, {} proxy connection failures",
                stats.tcp_flows,
                stats.udp_flows,
                stats.blocked,
                stats.quic_dropped,
                stats.group_dropped,
                stats.udp_send_errors,
                stats.proxy_fallbacks
            );
            if let Err(error) = self.tun.stop().await {
                error!("Failed to stop ace-tun: {:?}", error);
            }
        }

        // Counts are disposable; do not delay shutdown for a final flush.
        statistics_worker.abort();

        if let Some(error) = proxy_exit_error {
            return Err(error);
        }

        Ok(())
    }
}

/// Verify the UDP endpoint responds as QUIC without admitting an SNI or
/// minting a certificate. An unsupported version elicits Version Negotiation.
pub async fn wait_for_http3_listener(addr: SocketAddr, timeout: std::time::Duration) -> Result<()> {
    let socket = tokio::net::UdpSocket::bind("127.0.0.1:0").await?;
    socket.connect(addr).await?;
    let connection_ids = uuid::Uuid::new_v4();
    let connection_ids = connection_ids.as_bytes();
    let mut probe = vec![0_u8; 1200];
    probe[..6].copy_from_slice(&[0xc0, 0xfa, 0xce, 0xb0, 0x0c, 8]);
    probe[6..14].copy_from_slice(&connection_ids[..8]);
    probe[14] = 8;
    probe[15..23].copy_from_slice(&connection_ids[8..]);
    let deadline = tokio::time::Instant::now() + timeout;
    let mut response = [0_u8; 1500];
    loop {
        socket.send(&probe).await?;
        if let Ok(Ok(length)) = tokio::time::timeout(
            std::time::Duration::from_millis(100),
            socket.recv(&mut response),
        )
        .await
        {
            if length >= 27
                && response[0] & 0x80 != 0
                && response[1..5] == [0, 0, 0, 0]
                && response[5] == 8
                && response[6..14] == connection_ids[8..]
                && response[14] == 8
                && response[15..23] == connection_ids[..8]
            {
                return Ok(());
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(eyre::eyre!(
                "HTTP/3 listener {addr} did not become ready within {timeout:?}"
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

pub async fn wait_for_proxy_listener(addr: SocketAddr, timeout: std::time::Duration) -> Result<()> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        match tokio::net::TcpStream::connect(addr).await {
            Ok(stream) => {
                drop(stream);
                return Ok(());
            }
            Err(error) if tokio::time::Instant::now() >= deadline => {
                return Err(eyre::eyre!(
                    "proxy listener {addr} did not become ready within {timeout:?}: {error}"
                ));
            }
            Err(_) => {}
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Initial backoff; keep retrying every minute after these delays.
const TUN_RETRY_DELAYS_SECS: &[u64] = &[5, 15, 30, 60, 60, 60, 60, 60, 60, 60, 60];

pub fn tun_retry_delay_secs(attempt_index: usize) -> u64 {
    TUN_RETRY_DELAYS_SECS
        .get(attempt_index)
        .copied()
        .unwrap_or(60)
}

/// Kernel upgrades may leave TUN temporarily unavailable. Keep retrying until
/// it starts; the task is cancelled on proxy shutdown.
fn spawn_tun_retry(tun: Arc<TunRedirect>) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        for attempt in 1_u64.. {
            let delay_secs =
                tun_retry_delay_secs(usize::try_from(attempt - 1).unwrap_or(usize::MAX));
            tokio::time::sleep(std::time::Duration::from_secs(delay_secs)).await;
            match tun.start().await {
                Ok(()) => {
                    info!("ace-tun started after background retry (attempt {attempt})");
                    return;
                }
                Err(ace_tun::Error::NotElevated) => {
                    error!("ace-tun cannot recover without privileges; restart elevated");
                    return;
                }
                Err(ace_tun::Error::AlreadyRunning) => return,
                Err(error) => {
                    if attempt <= TUN_RETRY_DELAYS_SECS.len() as u64 || attempt.is_multiple_of(10) {
                        warn!(
                            "ace-tun retry {attempt} failed: {error}; enforcement is OFF; retrying after {delay_secs}s"
                        );
                    }
                }
            }
        }
    })
}

#[cfg(target_os = "linux")]
fn warn_if_running_kernel_modules_are_missing() {
    let Ok(release) = std::fs::read_to_string("/proc/sys/kernel/osrelease") else {
        return;
    };
    let release = release.trim();
    let module_dir = std::path::Path::new("/lib/modules").join(release);
    if !module_dir.is_dir() {
        error!(
            running_kernel = release,
            expected_modules = %module_dir.display(),
            "Running kernel has no matching module tree; TUN may fail after a kernel update. Reboot with a matching kernel."
        );
    }
}
