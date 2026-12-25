//! Forwarding decrypted requests to origin servers.
//!
//! Ordinary HTTPS requests reuse a per-origin HTTP/2 connection when the
//! origin negotiates h2. HTTP/1.1 upgrades and HTTP/2 extended CONNECT keep
//! dedicated connections because they turn the request body into a long-lived
//! protocol stream.

use std::borrow::Borrow;
use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::future::Future;
use std::hash::{Hash, Hasher};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use eyre::{Context as _, eyre};
use http::header::{CONNECTION, HOST, HeaderValue};
use http::{Request, Response, StatusCode, Version};
use http_body_util::{BodyExt, combinators::UnsyncBoxBody};
use hyper::body::{Body, Frame, Incoming, SizeHint};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tracing::debug;

use crate::error::{ProxyError, Result};
use crate::util::{authority_display, header_has_token, normalize_host_cow, strip_brackets};

type BoxError = Box<dyn Error + Send + Sync>;
type UpstreamBody = UnsyncBoxBody<Bytes, BoxError>;
type H1Sender = hyper::client::conn::http1::SendRequest<UpstreamBody>;
type H2Sender = hyper::client::conn::http2::SendRequest<UpstreamBody>;

// Hold protocol hints and reusable senders for a bounded number of origins.
// Evicting a slot never aborts already active requests holding sender clones.
// Protocol probes do not retain sockets; reusable senders do. Keep their
// cache substantially smaller to preserve descriptor headroom on Linux.
const MAX_CACHED_ORIGINS: usize = 1024;
const MAX_CACHED_CONNECTION_ORIGINS: usize = 128;
const MAX_IDLE_H1_PER_ORIGIN: usize = 4;
const IDLE_H1_TIMEOUT: Duration = Duration::from_secs(60);
pub(crate) const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_TLS_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);
const SPECULATIVE_H2_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
const CLIENT_CERT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const CLIENT_CERT_POSITIVE_TTL: Duration = Duration::from_secs(5 * 60);
const CLIENT_CERT_NEGATIVE_BACKOFF_TTL: Duration = Duration::from_secs(10);

#[derive(Clone, Copy)]
enum AlpnMode {
    Default,
    Http1Only,
    Http2Only,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct OriginKey {
    host: String,
    port: u16,
}

impl OriginKey {
    #[cfg(test)]
    fn new(host: &str, port: u16) -> Self {
        Self {
            host: crate::util::normalize_host(host),
            port,
        }
    }
}

trait OriginKeyLike {
    fn host(&self) -> &str;
    fn port(&self) -> u16;
}

impl OriginKeyLike for OriginKey {
    fn host(&self) -> &str {
        &self.host
    }

    fn port(&self) -> u16 {
        self.port
    }
}

impl<'a> Borrow<dyn OriginKeyLike + 'a> for OriginKey {
    fn borrow(&self) -> &(dyn OriginKeyLike + 'a) {
        self
    }
}

impl PartialEq for dyn OriginKeyLike + '_ {
    fn eq(&self, other: &Self) -> bool {
        self.host() == other.host() && self.port() == other.port()
    }
}

impl Eq for dyn OriginKeyLike + '_ {}

impl Hash for dyn OriginKeyLike + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.host().hash(state);
        self.port().hash(state);
    }
}

struct BorrowedOriginKey<'a> {
    host: &'a str,
    port: u16,
}

impl OriginKeyLike for BorrowedOriginKey<'_> {
    fn host(&self) -> &str {
        self.host
    }

    fn port(&self) -> u16 {
        self.port
    }
}

enum ClientCertProbeState {
    Empty,
    Required { expires_at: Instant },
    NotRequired { expires_at: Instant },
    TransientError { retry_after: Instant },
}

struct IdleH1Sender {
    sender: H1Sender,
    secure: bool,
    returned_at: Instant,
}

type IdleH1Pool = Arc<StdMutex<VecDeque<IdleH1Sender>>>;

/// Response body wrapper that returns a pooled HTTP/1.1 `SendRequest` back to
/// the origin's idle pool ONLY after the body reaches `is_end_stream()` cleanly.
pub(crate) struct PoolReturnBody<B> {
    inner: B,
    sender: Option<H1Sender>,
    pool: IdleH1Pool,
    secure: bool,
    saw_error: bool,
    returned: bool,
}

impl<B> PoolReturnBody<B> {
    fn new(inner: B, sender: H1Sender, pool: IdleH1Pool, secure: bool) -> Self {
        Self {
            inner,
            sender: Some(sender),
            pool,
            secure,
            saw_error: false,
            returned: false,
        }
    }

    fn try_return_sender(&mut self) {
        if self.returned || self.saw_error {
            return;
        }
        self.returned = true;
        if let Some(sender) = self.sender.take() {
            return_idle_h1_sender(&self.pool, self.secure, sender);
        }
    }
}

impl<B: Body + Unpin> Body for PoolReturnBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        let poll = Pin::new(&mut self.inner).poll_frame(cx);
        match &poll {
            Poll::Ready(Some(Ok(_))) => {
                if self.inner.is_end_stream() {
                    self.try_return_sender();
                }
            }
            Poll::Ready(Some(Err(_))) => {
                self.saw_error = true;
                self.sender = None;
            }
            Poll::Ready(None) => {
                self.try_return_sender();
            }
            Poll::Pending => {}
        }
        poll
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Upstream response body that either streams directly or returns an HTTP/1.1
/// keep-alive sender once the response stream finishes cleanly.
pub(crate) enum UpstreamResponseBody {
    Plain(Incoming),
    Pooled(PoolReturnBody<Incoming>),
}

impl Body for UpstreamResponseBody {
    type Data = Bytes;
    type Error = hyper::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        match self.get_mut() {
            Self::Plain(body) => Pin::new(body).poll_frame(cx),
            Self::Pooled(body) => Pin::new(body).poll_frame(cx),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Plain(body) => body.is_end_stream(),
            Self::Pooled(body) => body.is_end_stream(),
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Plain(body) => body.size_hint(),
            Self::Pooled(body) => body.size_hint(),
        }
    }
}

fn return_idle_h1_sender(pool: &IdleH1Pool, secure: bool, sender: H1Sender) {
    if sender.is_closed() {
        return;
    }
    let now = Instant::now();
    let mut guard = pool
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|entry| {
        !entry.sender.is_closed() && now.duration_since(entry.returned_at) < IDLE_H1_TIMEOUT
    });
    if guard.len() < MAX_IDLE_H1_PER_ORIGIN {
        guard.push_back(IdleH1Sender {
            sender,
            secure,
            returned_at: now,
        });
    }
}

fn take_idle_h1_sender(pool: &IdleH1Pool, secure: bool) -> Option<H1Sender> {
    let now = Instant::now();
    let mut guard = pool
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.retain(|entry| {
        !entry.sender.is_closed() && now.duration_since(entry.returned_at) < IDLE_H1_TIMEOUT
    });
    let position = guard.iter().rposition(|entry| entry.secure == secure)?;
    guard.remove(position).map(|entry| entry.sender)
}

fn response_allows_keepalive<B>(resp: &Response<B>, req_version: Version) -> bool {
    if resp.status() == StatusCode::SWITCHING_PROTOCOLS
        || header_has_token(resp.headers(), &CONNECTION, "close")
    {
        return false;
    }
    match resp.version() {
        Version::HTTP_11 => req_version != Version::HTTP_10 || header_has_token(resp.headers(), &CONNECTION, "keep-alive"),
        Version::HTTP_10 => header_has_token(resp.headers(), &CONNECTION, "keep-alive"),
        _ => false,
    }
}

enum OriginProtocol {
    Unknown,
    Http1,
    Http2(H2Sender),
}

struct OriginSlot {
    protocol: AsyncMutex<OriginProtocol>,
    idle_h1: IdleH1Pool,
}

impl OriginSlot {
    fn new() -> Self {
        Self {
            protocol: AsyncMutex::new(OriginProtocol::Unknown),
            idle_h1: Arc::new(StdMutex::new(VecDeque::new())),
        }
    }
}

struct BoundedSlotCache<V> {
    slots: HashMap<OriginKey, Arc<V>>,
    lru_order: VecDeque<OriginKey>,
    capacity: usize,
}

impl<V> BoundedSlotCache<V> {
    fn new(capacity: usize) -> Self {
        Self {
            slots: HashMap::new(),
            lru_order: VecDeque::new(),
            capacity,
        }
    }

    fn touch_borrowed(&mut self, host: &str, port: u16) {
        if self
            .lru_order
            .back()
            .is_some_and(|key| key.host == host && key.port == port)
        {
            return;
        }
        if let Some(pos) = self
            .lru_order
            .iter()
            .position(|key| key.host == host && key.port == port)
            && let Some(key) = self.lru_order.remove(pos)
        {
            self.lru_order.push_back(key);
        }
    }

    fn get_or_insert_by_host(
        &mut self,
        host: &str,
        port: u16,
        create: impl FnOnce() -> V,
    ) -> Arc<V> {
        let normalized = normalize_host_cow(host);
        let lookup = BorrowedOriginKey {
            host: normalized.as_ref(),
            port,
        };
        if let Some(existing) = self.slots.get(&lookup as &dyn OriginKeyLike) {
            let slot = existing.clone();
            self.touch_borrowed(normalized.as_ref(), port);
            return slot;
        }
        self.insert_new(
            OriginKey {
                host: normalized.into_owned(),
                port,
            },
            create,
        )
    }

    #[cfg(test)]
    fn get_or_insert_with(&mut self, key: OriginKey, create: impl FnOnce() -> V) -> Arc<V> {
        if let Some(existing) = self.slots.get(&key) {
            let slot = existing.clone();
            self.touch_borrowed(&key.host, key.port);
            return slot;
        }
        self.insert_new(key, create)
    }

    fn insert_new(&mut self, key: OriginKey, create: impl FnOnce() -> V) -> Arc<V> {
        if self.slots.len() >= self.capacity {
            while let Some(oldest) = self.lru_order.pop_front() {
                if self.slots.remove(&oldest).is_some() {
                    break;
                }
            }
        }
        let slot = Arc::new(create());
        self.lru_order.push_back(key.clone());
        self.slots.insert(key, slot.clone());
        slot
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.slots.len()
    }
}

/// Connect TCP to `host:port` with a bounded timeout, properly handling
/// bracketed IPv6 literals (`[::1]`) that `getaddrinfo` would otherwise reject.
pub(crate) async fn connect_tcp_with_timeout(
    host: &str,
    port: u16,
    timeout: Duration,
) -> std::io::Result<TcpStream> {
    let bare_host = strip_brackets(host);
    let connect_future = async {
        if let Ok(ip) = bare_host.parse::<IpAddr>() {
            TcpStream::connect(SocketAddr::new(ip, port)).await
        } else {
            TcpStream::connect((bare_host, port)).await
        }
    };
    let tcp = tokio::time::timeout(timeout, connect_future)
        .await
        .map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::TimedOut, "tcp connect timed out")
        })??;
    tcp.set_nodelay(true).ok();
    Ok(tcp)
}

fn tls_config_with_alpn(base: &ClientConfig, alpn: &[&[u8]]) -> Arc<ClientConfig> {
    let mut config = base.clone();
    config.alpn_protocols = alpn.iter().map(|value| value.to_vec()).collect();
    Arc::new(config)
}

/// Opens connections to upstream origins and relays requests without
/// aggregating their response bodies.
#[derive(Clone)]
pub struct Upstream {
    tls: Arc<ClientConfig>,
    tls_h1: Arc<ClientConfig>,
    tls_h2: Arc<ClientConfig>,
    origins: Arc<StdMutex<BoundedSlotCache<OriginSlot>>>,
    client_auth_required: Arc<StdMutex<BoundedSlotCache<AsyncMutex<ClientCertProbeState>>>>,
}

impl Upstream {
    pub fn new(tls: Arc<ClientConfig>) -> Self {
        let tls_h1 = tls_config_with_alpn(&tls, &[b"http/1.1"]);
        let tls_h2 = tls_config_with_alpn(&tls, &[b"h2"]);
        Self {
            tls,
            tls_h1,
            tls_h2,
            origins: Arc::new(StdMutex::new(BoundedSlotCache::new(
                MAX_CACHED_CONNECTION_ORIGINS,
            ))),
            client_auth_required: Arc::new(StdMutex::new(BoundedSlotCache::new(
                MAX_CACHED_ORIGINS,
            ))),
        }
    }

    /// Probe whether the origin requires a TLS client certificate. Concurrent
    /// probes for the same origin are deduplicated per origin. When a probe
    /// succeeds without requiring a client certificate, the live handshake is
    /// reused to seed the origin's HTTP/2 pool or protocol hint, avoiding a
    /// duplicate TCP+TLS round trip on the first request.
    pub async fn requires_client_certificate(&self, host: &str, port: u16) -> bool {
        let bare_host = strip_brackets(host);
        let server_name = match ServerName::try_from(bare_host.to_owned()) {
            Ok(server_name) => server_name,
            Err(_) => return false,
        };

        let probe_slot = self
            .client_auth_required
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert_by_host(host, port, || AsyncMutex::new(ClientCertProbeState::Empty));
        let mut cached = probe_slot.lock().await;
        let now = Instant::now();
        match &*cached {
            ClientCertProbeState::Required { expires_at } if now < *expires_at => return true,
            ClientCertProbeState::NotRequired { expires_at } if now < *expires_at => return false,
            ClientCertProbeState::TransientError { retry_after } if now < *retry_after => {
                return false;
            }
            _ => {}
        }

        let tcp = match connect_tcp_with_timeout(host, port, CLIENT_CERT_PROBE_TIMEOUT).await {
            Ok(tcp) => tcp,
            Err(_) => {
                *cached = ClientCertProbeState::TransientError {
                    retry_after: Instant::now() + CLIENT_CERT_NEGATIVE_BACKOFF_TTL,
                };
                return false;
            }
        };
        let connector = TlsConnector::from(self.tls.clone());

        let handshake = tokio::time::timeout(
            CLIENT_CERT_PROBE_TIMEOUT,
            connector.connect(server_name, tcp),
        )
        .await;

        match handshake {
            Ok(Ok(tls)) => {
                *cached = ClientCertProbeState::NotRequired {
                    expires_at: Instant::now() + CLIENT_CERT_POSITIVE_TTL,
                };
                drop(cached);

                // Opportunistically seed the origin protocol/H2 pool from the
                // completed TLS session without holding `slot.protocol` across
                // the speculative HTTP/2 handshake.
                let origin_slot = self.origin_slot(host, port);
                let should_seed = origin_slot
                    .protocol
                    .try_lock()
                    .is_ok_and(|protocol| matches!(*protocol, OriginProtocol::Unknown));
                if should_seed {
                    if tls.get_ref().1.alpn_protocol() == Some(b"h2") {
                        let authority = authority_display(host, port, true);
                        if let Ok(sender) = self
                            .open_h2_sender_with_timeout(
                                TokioIo::new(tls),
                                &authority,
                                false,
                                SPECULATIVE_H2_HANDSHAKE_TIMEOUT,
                            )
                            .await
                            && let Ok(mut protocol) = origin_slot.protocol.try_lock()
                            && matches!(*protocol, OriginProtocol::Unknown)
                        {
                            *protocol = OriginProtocol::Http2(sender);
                            debug!(
                                authority = %authority,
                                "seeded upstream HTTP/2 connection from client-cert probe"
                            );
                        }
                    } else if let Ok(mut protocol) = origin_slot.protocol.try_lock()
                        && matches!(*protocol, OriginProtocol::Unknown)
                    {
                        *protocol = OriginProtocol::Http1;
                    }
                }
                false
            }
            Ok(Err(error))
                if error
                    .get_ref()
                    .and_then(|source| source.downcast_ref::<rustls::Error>())
                    .is_some_and(|error| {
                        matches!(
                            error,
                            rustls::Error::AlertReceived(
                                rustls::AlertDescription::CertificateRequired
                            )
                        )
                    }) =>
            {
                *cached = ClientCertProbeState::Required {
                    expires_at: Instant::now() + CLIENT_CERT_POSITIVE_TTL,
                };
                true
            }
            _ => {
                *cached = ClientCertProbeState::TransientError {
                    retry_after: Instant::now() + CLIENT_CERT_NEGATIVE_BACKOFF_TTL,
                };
                false
            }
        }
    }

    /// Send `req` to `host:port`, using TLS when `secure` is set. The response
    /// body remains streaming; callers decide whether it needs aggregation.
    pub async fn send<B>(
        &self,
        secure: bool,
        host: &str,
        port: u16,
        req: Request<B>,
    ) -> Result<Response<UpstreamResponseBody>>
    where
        B: Body<Data = Bytes> + Send + Unpin + 'static,
        B::Error: Into<BoxError>,
    {
        let req: Request<UpstreamBody> = req.map(|body| {
            body.map_err(|error| -> BoxError { error.into() })
                .boxed_unsync()
        });
        self.send_boxed(secure, host, port, req, None).await
    }

    /// Transparent HTTP must connect to the socket destination selected by
    /// the browser; Host is policy/HTTP authority, not a second DNS lookup.
    pub(crate) async fn send_plaintext_to<B>(
        &self,
        host: &str,
        destination: std::net::SocketAddr,
        req: Request<B>,
    ) -> Result<Response<UpstreamResponseBody>>
    where
        B: Body<Data = Bytes> + Send + Unpin + 'static,
        B::Error: Into<BoxError>,
    {
        let req = req.map(|body| {
            body.map_err(|error| -> BoxError { error.into() })
                .boxed_unsync()
        });
        self.send_boxed(false, host, destination.port(), req, Some(destination))
            .await
    }

    async fn send_boxed(
        &self,
        secure: bool,
        host: &str,
        port: u16,
        req: Request<UpstreamBody>,
        destination: Option<std::net::SocketAddr>,
    ) -> Result<Response<UpstreamResponseBody>> {
        let authority = authority_display(host, port, secure);
        let requires_h2 = req.extensions().get::<hyper::ext::Protocol>().is_some();
        let requires_h1_upgrade = req.version() == http::Version::HTTP_11
            && req.headers().contains_key(http::header::UPGRADE)
            && header_has_token(req.headers(), &CONNECTION, "upgrade");
        let req_has_close = header_has_token(req.headers(), &CONNECTION, "close");
        let req_has_keepalive = header_has_token(req.headers(), &CONNECTION, "keep-alive");
        let req_version = req.version();
        let allow_h1_pool = destination.is_none()
            && !requires_h1_upgrade
            && !req_has_close
            && (req_version != Version::HTTP_10 || req_has_keepalive);

        debug!(
            authority = %authority,
            secure,
            method = %req.method(),
            version = ?req.version(),
            path = %req.uri().path(),
            requires_h2,
            requires_h1_upgrade,
            "forwarding upstream request"
        );

        if secure {
            if requires_h1_upgrade {
                let tls = self
                    .connect_tls(host, port, &authority, AlpnMode::Http1Only)
                    .await?;
                return self
                    .send_h1_pooled(TokioIo::new(tls), &authority, req, None, true, false)
                    .await;
            }

            if requires_h2 {
                let tls = self
                    .connect_tls(host, port, &authority, AlpnMode::Http2Only)
                    .await?;
                if tls.get_ref().1.alpn_protocol() != Some(b"h2") {
                    return Err(ProxyError::Upstream {
                        authority,
                        source: eyre!("origin did not negotiate HTTP/2 for extended CONNECT"),
                    }
                    .into());
                }
                return self
                    .send_h2_fresh(TokioIo::new(tls), &authority, req, true)
                    .await
                    .map(|resp| resp.map(UpstreamResponseBody::Plain));
            }

            return self
                .send_secure_reusable(host, port, &authority, req, allow_h1_pool)
                .await;
        }

        if requires_h2 {
            return Err(ProxyError::Upstream {
                authority,
                source: eyre!("extended CONNECT requires an HTTP/2 upstream"),
            }
            .into());
        }

        if allow_h1_pool {
            let slot = self.origin_slot(host, port);
            let mut req = req;
            if let Some(mut sender) = self.pop_ready_idle_h1(&slot.idle_h1, false).await {
                prepare_http1_request(&mut req)?;
                match sender.send_request(req).await {
                    Ok(response) => {
                        return Ok(wrap_h1_response(
                            response,
                            sender,
                            slot.idle_h1.clone(),
                            false,
                            true,
                            req_version,
                        ));
                    }
                    Err(error) => {
                        return Err(eyre!("http/1 request to {authority} failed: {error}"));
                    }
                }
            }
            let tcp = self.connect_tcp(host, port, &authority).await?;
            return self
                .send_h1_pooled(
                    TokioIo::new(tcp),
                    &authority,
                    req,
                    Some(slot.idle_h1.clone()),
                    false,
                    true,
                )
                .await;
        }

        let tcp = match destination {
            Some(address) => {
                let tcp =
                    tokio::time::timeout(UPSTREAM_CONNECT_TIMEOUT, TcpStream::connect(address))
                        .await
                        .map_err(|_| ProxyError::Upstream {
                            authority: authority.clone(),
                            source: eyre!("tcp connect to original destination timed out"),
                        })?
                        .map_err(|error| ProxyError::Upstream {
                            authority: authority.clone(),
                            source: eyre!("tcp connect to original destination: {error}"),
                        })?;
                tcp.set_nodelay(true).ok();
                tcp
            }
            None => self.connect_tcp(host, port, &authority).await?,
        };
        self.send_h1_pooled(TokioIo::new(tcp), &authority, req, None, false, false)
            .await
    }

    async fn pop_ready_idle_h1(&self, pool: &IdleH1Pool, secure: bool) -> Option<H1Sender> {
        while let Some(mut sender) = take_idle_h1_sender(pool, secure) {
            if !sender.is_closed() && sender.ready().await.is_ok() {
                return Some(sender);
            }
        }
        None
    }

    async fn send_secure_reusable(
        &self,
        host: &str,
        port: u16,
        authority: &str,
        mut req: Request<UpstreamBody>,
        allow_h1_pool: bool,
    ) -> Result<Response<UpstreamResponseBody>> {
        let req_version = req.version();
        let slot = self.origin_slot(host, port);
        let mut protocol = slot.protocol.lock().await;

        if let OriginProtocol::Http2(sender) = &*protocol {
            if !sender.is_closed() {
                let mut sender = sender.clone();
                drop(protocol);
                debug!(authority = %authority, "reusing upstream HTTP/2 connection");
                if sender.ready().await.is_ok() {
                    prepare_http2_request(&mut req);
                    let response = sender
                        .send_request(req)
                        .await
                        .wrap_err_with(|| format!("http/2 request to {authority} failed"))?;
                    debug!(authority = %authority, status = %response.status(), "upstream HTTP/2 response received");
                    return Ok(response.map(UpstreamResponseBody::Plain));
                }

                // The pooled connection closed before we dispatched `req`.
                // Re-acquire the slot lock, clear the dead sender if it is
                // still closed, and fall through to open a fresh connection.
                debug!(
                    authority = %authority,
                    "pooled HTTP/2 connection closed before ready; reconnecting"
                );
                protocol = slot.protocol.lock().await;
                if let OriginProtocol::Http2(current) = &*protocol {
                    if !current.is_closed() {
                        let sender = current.clone();
                        drop(protocol);
                        return Self::send_h2_request(sender, authority, req)
                            .await
                            .map(|resp| resp.map(UpstreamResponseBody::Plain));
                    }
                    *protocol = OriginProtocol::Unknown;
                }
            } else {
                *protocol = OriginProtocol::Unknown;
            }
        }

        if matches!(*protocol, OriginProtocol::Http1) {
            drop(protocol);
            if allow_h1_pool
                && let Some(mut sender) = self.pop_ready_idle_h1(&slot.idle_h1, true).await
            {
                debug!(authority = %authority, "reusing pooled upstream HTTP/1.1 connection");
                prepare_http1_request(&mut req)?;
                let response = sender
                    .send_request(req)
                    .await
                    .wrap_err_with(|| format!("http/1 request to {authority} failed"))?;
                return Ok(wrap_h1_response(
                    response,
                    sender,
                    slot.idle_h1.clone(),
                    true,
                    true,
                    req_version,
                ));
            }
            let tls = self
                .connect_tls(host, port, authority, AlpnMode::Http1Only)
                .await?;
            let pool = if allow_h1_pool {
                Some(slot.idle_h1.clone())
            } else {
                None
            };
            return self
                .send_h1_pooled(TokioIo::new(tls), authority, req, pool, true, allow_h1_pool)
                .await;
        }

        // Keep this origin's lock while the first protocol negotiation runs.
        // Other origins are unaffected, and once h2 is cached the lock is only
        // held long enough to clone the sender.
        let tls = self
            .connect_tls(host, port, authority, AlpnMode::Default)
            .await?;
        let is_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");

        if is_h2 {
            let sender = self
                .open_h2_sender(TokioIo::new(tls), authority, false)
                .await?;
            *protocol = OriginProtocol::Http2(sender.clone());
            drop(protocol);
            debug!(authority = %authority, "cached upstream HTTP/2 connection");
            Self::send_h2_request(sender, authority, req)
                .await
                .map(|resp| resp.map(UpstreamResponseBody::Plain))
        } else {
            *protocol = OriginProtocol::Http1;
            drop(protocol);
            let pool = if allow_h1_pool {
                Some(slot.idle_h1.clone())
            } else {
                None
            };
            self.send_h1_pooled(TokioIo::new(tls), authority, req, pool, true, allow_h1_pool)
                .await
        }
    }

    fn origin_slot(&self, host: &str, port: u16) -> Arc<OriginSlot> {
        self.origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert_by_host(host, port, OriginSlot::new)
    }

    async fn connect_tcp(&self, host: &str, port: u16, authority: &str) -> Result<TcpStream> {
        debug!(authority = %authority, "opening upstream TCP connection");
        let tcp = connect_tcp_with_timeout(host, port, UPSTREAM_CONNECT_TIMEOUT)
            .await
            .map_err(|error| ProxyError::Upstream {
                authority: authority.to_string(),
                source: eyre!("tcp connect: {error}"),
            })?;
        debug!(authority = %authority, "upstream TCP connection established");
        Ok(tcp)
    }

    async fn connect_tls(
        &self,
        host: &str,
        port: u16,
        authority: &str,
        alpn_mode: AlpnMode,
    ) -> Result<TlsStream<TcpStream>> {
        let tcp = self.connect_tcp(host, port, authority).await?;
        let tls_config = match alpn_mode {
            AlpnMode::Default => self.tls.clone(),
            AlpnMode::Http1Only => self.tls_h1.clone(),
            AlpnMode::Http2Only => self.tls_h2.clone(),
        };
        let connector = TlsConnector::from(tls_config);
        let bare_host = strip_brackets(host);
        let server_name = ServerName::try_from(bare_host.to_owned())
            .map_err(|error| eyre!("invalid upstream server name {host:?}: {error}"))?;
        debug!(authority = %authority, server_name = %bare_host, "starting upstream TLS handshake");
        let tls = tokio::time::timeout(UPSTREAM_TLS_TIMEOUT, connector.connect(server_name, tcp))
            .await
            .map_err(|_| ProxyError::Upstream {
                authority: authority.to_string(),
                source: eyre!("tls handshake timed out"),
            })?
            .map_err(|error| ProxyError::Upstream {
                authority: authority.to_string(),
                source: eyre!("tls handshake: {error}"),
            })?;

        let is_h2 = tls.get_ref().1.alpn_protocol() == Some(b"h2");
        debug!(
            authority = %authority,
            alpn = if is_h2 { "h2" } else { "http/1.1" },
            "upstream TLS handshake completed"
        );
        Ok(tls)
    }

    #[cfg(test)]
    async fn send_h1<I>(
        &self,
        io: I,
        authority: &str,
        req: Request<UpstreamBody>,
    ) -> Result<Response<UpstreamResponseBody>>
    where
        I: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    {
        self.send_h1_pooled(io, authority, req, None, false, false)
            .await
    }

    async fn send_h1_pooled<I>(
        &self,
        io: I,
        authority: &str,
        mut req: Request<UpstreamBody>,
        pool: Option<IdleH1Pool>,
        secure: bool,
        allow_pool: bool,
    ) -> Result<Response<UpstreamResponseBody>>
    where
        I: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    {
        prepare_http1_request(&mut req)?;
        let req_version = req.version();
        let (mut sender, conn) = tokio::time::timeout(
            UPSTREAM_HANDSHAKE_TIMEOUT,
            hyper::client::conn::http1::handshake(io),
        )
        .await
        .map_err(|_| ProxyError::Upstream {
            authority: authority.to_string(),
            source: eyre!("http/1 handshake timed out"),
        })?
        .map_err(|error| ProxyError::Upstream {
            authority: authority.to_string(),
            source: eyre!("http/1 handshake: {error}"),
        })?;

        // `with_upgrades` is required for WebSocket and other HTTP/1.1 protocol
        // switches. Without it, `hyper::upgrade::on(response)` never resolves.
        tokio::spawn(async move {
            if let Err(error) = conn.with_upgrades().await {
                debug!("upstream http/1 connection closed: {error}");
            }
        });

        let response = sender
            .send_request(req)
            .await
            .wrap_err_with(|| format!("http/1 request to {authority} failed"))?;
        debug!(authority = %authority, status = %response.status(), "upstream HTTP/1 response received");
        match pool {
            Some(pool) => Ok(wrap_h1_response(
                response,
                sender,
                pool,
                secure,
                allow_pool,
                req_version,
            )),
            None => Ok(response.map(UpstreamResponseBody::Plain)),
        }
    }

    async fn send_h2_fresh<I>(
        &self,
        io: I,
        authority: &str,
        req: Request<UpstreamBody>,
        wait_for_extended_connect: bool,
    ) -> Result<Response<Incoming>>
    where
        I: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    {
        let sender = self
            .open_h2_sender(io, authority, wait_for_extended_connect)
            .await?;
        Self::send_h2_request(sender, authority, req).await
    }

    async fn open_h2_sender<I>(
        &self,
        io: I,
        authority: &str,
        wait_for_extended_connect: bool,
    ) -> Result<H2Sender>
    where
        I: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    {
        self.open_h2_sender_with_timeout(
            io,
            authority,
            wait_for_extended_connect,
            UPSTREAM_HANDSHAKE_TIMEOUT,
        )
        .await
    }

    async fn open_h2_sender_with_timeout<I>(
        &self,
        io: I,
        authority: &str,
        wait_for_extended_connect: bool,
        handshake_timeout: Duration,
    ) -> Result<H2Sender>
    where
        I: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    {
        let mut builder = hyper::client::conn::http2::Builder::new(TokioExecutor::new());
        builder.adaptive_window(true);
        let (sender, mut conn) = tokio::time::timeout(handshake_timeout, builder.handshake(io))
            .await
            .map_err(|_| ProxyError::Upstream {
                authority: authority.to_string(),
                source: eyre!("http/2 handshake timed out"),
            })?
            .map_err(|error| ProxyError::Upstream {
                authority: authority.to_string(),
                source: eyre!("http/2 handshake: {error}"),
            })?;

        if wait_for_extended_connect {
            let wait_for_setting = std::future::poll_fn(|cx| {
                let connection_poll = Pin::new(&mut conn).poll(cx);
                if conn.is_extended_connect_protocol_enabled() {
                    return Poll::Ready(Ok(()));
                }

                match connection_poll {
                    Poll::Ready(Ok(())) => Poll::Ready(Err(eyre!(
                        "HTTP/2 connection closed before enabling extended CONNECT"
                    ))),
                    Poll::Ready(Err(error)) => Poll::Ready(Err(eyre!(
                        "HTTP/2 connection failed before enabling extended CONNECT: {error}"
                    ))),
                    Poll::Pending => Poll::Pending,
                }
            });

            tokio::time::timeout(Duration::from_secs(5), wait_for_setting)
                .await
                .map_err(|_| ProxyError::Upstream {
                    authority: authority.to_string(),
                    source: eyre!("timed out waiting for SETTINGS_ENABLE_CONNECT_PROTOCOL"),
                })?
                .map_err(|source| ProxyError::Upstream {
                    authority: authority.to_string(),
                    source,
                })?;
        }

        tokio::spawn(async move {
            if let Err(error) = conn.await {
                debug!("upstream http/2 connection closed: {error}");
            }
        });

        Ok(sender)
    }

    async fn send_h2_request(
        mut sender: H2Sender,
        authority: &str,
        mut req: Request<UpstreamBody>,
    ) -> Result<Response<Incoming>> {
        prepare_http2_request(&mut req);
        sender
            .ready()
            .await
            .wrap_err_with(|| format!("http/2 connection to {authority} is not ready"))?;
        let response = sender
            .send_request(req)
            .await
            .wrap_err_with(|| format!("http/2 request to {authority} failed"))?;
        debug!(authority = %authority, status = %response.status(), "upstream HTTP/2 response received");
        Ok(response)
    }
}

fn wrap_h1_response(
    response: Response<Incoming>,
    sender: H1Sender,
    pool: IdleH1Pool,
    secure: bool,
    allow_pool: bool,
    req_version: Version,
) -> Response<UpstreamResponseBody> {
    if !allow_pool || !response_allows_keepalive(&response, req_version) {
        return response.map(UpstreamResponseBody::Plain);
    }
    if response.body().is_end_stream() {
        return_idle_h1_sender(&pool, secure, sender);
        return response.map(UpstreamResponseBody::Plain);
    }
    response.map(|body| {
        UpstreamResponseBody::Pooled(PoolReturnBody::new(body, sender, pool, secure))
    })
}

fn prepare_http2_request<B>(request: &mut Request<B>) {
    if request.version() != Version::HTTP_2 {
        *request.version_mut() = Version::HTTP_2;
    }
}

/// Normalize only after selecting the upstream protocol: the incoming version
/// describes the browser connection, which may use HTTP/2 or HTTP/3 instead.
fn prepare_http1_request<B>(request: &mut Request<B>) -> Result<()> {
    // The effective URI (including inspector changes) is authoritative. Hyper's
    // low-level HTTP/1 sender does not create Host from an absolute URI or from
    // HTTP/2's :authority. Replace conflicting Host values as RFC 9112 requires.
    if let Some(authority) = request.uri().authority() {
        let host = HeaderValue::from_str(authority.as_str())
            .wrap_err("invalid authority for upstream Host header")?;
        request.headers_mut().insert(HOST, host);
        // We are connected directly to the origin, not to a forward proxy.
        // Emit origin-form rather than an absolute request target. Preserve
        // authority-form CONNECT and asterisk-form OPTIONS.
        if request.method() != http::Method::CONNECT && request.uri().scheme().is_some() {
            let target = request
                .uri()
                .path_and_query()
                .map(|pq| pq.as_str())
                .unwrap_or("/");
            *request.uri_mut() = target
                .parse()
                .wrap_err("invalid HTTP/1 origin-form target")?;
        }
    } else if !request.headers().contains_key(HOST) {
        return Err(eyre!(
            "HTTP/1 upstream request has neither authority nor Host"
        ));
    }

    if matches!(request.version(), Version::HTTP_2 | Version::HTTP_3) {
        *request.version_mut() = Version::HTTP_11;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reusable_origin_slots_have_a_small_bound() {
        let upstream =
            Upstream::new(crate::tls::client_config(true, crate::tls::TCP_ALPN).unwrap());
        let first = upstream.origin_slot("example.test", 443);
        assert!(Arc::ptr_eq(
            &first,
            &upstream.origin_slot("example.test", 443)
        ));
        for origin in 0..(MAX_CACHED_CONNECTION_ORIGINS * 2) {
            upstream.origin_slot(&format!("origin-{origin}.test"), 443);
        }
        assert_eq!(
            upstream.origins.lock().unwrap().len(),
            MAX_CACHED_CONNECTION_ORIGINS
        );
    }

    #[test]
    fn certificate_required_alert_is_detectable_through_io_error() {
        let error = std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            rustls::Error::AlertReceived(rustls::AlertDescription::CertificateRequired),
        );
        assert!(
            error
                .get_ref()
                .and_then(|source| source.downcast_ref::<rustls::Error>())
                .is_some_and(|error| matches!(
                    error,
                    rustls::Error::AlertReceived(rustls::AlertDescription::CertificateRequired)
                ))
        );
    }
    use http_body_util::Full;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[tokio::test]
    async fn http2_and_http3_downgrades_emit_http11_with_authoritative_host() {
        for version in [Version::HTTP_2, Version::HTTP_3] {
            for authority in ["example.com", "example.com:8443", "[::1]:8443"] {
                let (client, mut origin) = tokio::io::duplex(4096);
                let origin_task = tokio::spawn(async move {
                    let mut wire = Vec::new();
                    while !wire.ends_with(b"\r\n\r\n") {
                        wire.push(origin.read_u8().await.unwrap());
                        assert!(wire.len() < 4096);
                    }
                    origin
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
                        .await
                        .unwrap();
                    String::from_utf8(wire).unwrap()
                });
                let upstream =
                    Upstream::new(crate::tls::client_config(true, crate::tls::TCP_ALPN).unwrap());
                let request = Request::builder()
                    .uri(format!("https://{authority}/path?query=value"))
                    .version(version)
                    .header(HOST, "stale.example")
                    .header(HOST, "duplicate.example")
                    .body(
                        Full::new(Bytes::new())
                            .map_err(|never| -> BoxError { match never {} })
                            .boxed_unsync(),
                    )
                    .unwrap();
                let response = tokio::time::timeout(
                    Duration::from_secs(5),
                    upstream.send_h1(TokioIo::new(client), authority, request),
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(response.status(), http::StatusCode::OK);
                let wire = origin_task.await.unwrap();
                assert!(wire.lines().next().unwrap().ends_with(" HTTP/1.1"));
                let hosts: Vec<_> = wire
                    .lines()
                    .filter(|line| line.starts_with("host:"))
                    .collect();
                assert_eq!(hosts, [format!("host: {authority}")]);
            }
        }
    }

    #[test]
    fn http1_upgrade_headers_body_and_version_survive_preparation() {
        let mut request = Request::builder()
            .uri("https://example.com:8443/socket")
            .version(Version::HTTP_11)
            .header("connection", "Upgrade")
            .header("upgrade", "websocket")
            .body("payload")
            .unwrap();
        prepare_http1_request(&mut request).unwrap();
        assert_eq!(request.version(), Version::HTTP_11);
        assert_eq!(request.headers()[HOST], "example.com:8443");
        assert_eq!(request.headers()["connection"], "Upgrade");
        assert_eq!(request.headers()["upgrade"], "websocket");
        assert_eq!(request.body(), &"payload");
    }

    #[test]
    fn origin_form_retains_host_and_http10_version() {
        let mut request = Request::builder()
            .uri("/path")
            .version(Version::HTTP_10)
            .header(HOST, "example.com")
            .body(())
            .unwrap();
        prepare_http1_request(&mut request).unwrap();
        assert_eq!(request.version(), Version::HTTP_10);
        assert_eq!(request.headers()[HOST], "example.com");
        request.headers_mut().remove(HOST);
        assert!(prepare_http1_request(&mut request).is_err());
    }

    #[tokio::test]
    async fn connect_tcp_with_timeout_handles_bracketed_ipv6() {
        let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move { listener.accept().await.unwrap() });
        let stream = connect_tcp_with_timeout("[::1]", port, Duration::from_secs(2))
            .await
            .expect("bracketed IPv6 literal must connect");
        drop(stream);
        accept.await.unwrap();
    }

    #[test]
    fn bounded_slot_cache_evicts_oldest_in_fifo_order() {
        let mut cache = BoundedSlotCache::new(MAX_CACHED_CONNECTION_ORIGINS);
        let _first =
            cache.get_or_insert_with(OriginKey::new("first.example", 443), OriginSlot::new);
        for index in 0..MAX_CACHED_CONNECTION_ORIGINS {
            let _ = cache.get_or_insert_with(
                OriginKey::new(&format!("host-{index}.example"), 443),
                OriginSlot::new,
            );
        }
        assert_eq!(cache.len(), MAX_CACHED_CONNECTION_ORIGINS);
        assert!(
            !cache
                .slots
                .contains_key(&OriginKey::new("first.example", 443))
        );
        assert!(
            cache
                .slots
                .contains_key(&OriginKey::new("host-0.example", 443))
        );
    }

    #[test]
    fn bounded_slot_cache_refreshes_lru_on_hit() {
        let mut cache = BoundedSlotCache::new(3);
        let _a = cache.get_or_insert_by_host("a.example", 443, OriginSlot::new);
        let _b = cache.get_or_insert_by_host("b.example", 443, OriginSlot::new);
        let _c = cache.get_or_insert_by_host("c.example", 443, OriginSlot::new);
        // Hit refreshes a.example to MRU so b.example is evicted next.
        let _a2 = cache.get_or_insert_by_host("A.EXAMPLE.", 443, OriginSlot::new);
        let _d = cache.get_or_insert_by_host("d.example", 443, OriginSlot::new);
        assert!(cache.slots.contains_key(&OriginKey::new("a.example", 443)));
        assert!(!cache.slots.contains_key(&OriginKey::new("b.example", 443)));
        assert!(cache.slots.contains_key(&OriginKey::new("c.example", 443)));
        assert!(cache.slots.contains_key(&OriginKey::new("d.example", 443)));
    }

    #[tokio::test]
    async fn requires_client_certificate_caches_negative_backoff_for_unreachable_host() {
        let upstream =
            Upstream::new(crate::tls::client_config(true, crate::tls::TCP_ALPN).unwrap());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);

        assert!(!upstream.requires_client_certificate("127.0.0.1", port).await);
        let slot = upstream
            .client_auth_required
            .lock()
            .unwrap()
            .get_or_insert_by_host("127.0.0.1", port, || {
                AsyncMutex::new(ClientCertProbeState::Empty)
            });
        assert!(matches!(
            *slot.lock().await,
            ClientCertProbeState::TransientError { .. }
        ));
    }

    #[tokio::test]
    async fn http1_pool_reuses_sender_only_after_clean_end_of_body() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts_for_server = accept_count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener.accept().await else {
                    break;
                };
                accepts_for_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    loop {
                        let mut head = Vec::new();
                        while !head.ends_with(b"\r\n\r\n") {
                            let Ok(byte) = tcp.read_u8().await else {
                                return;
                            };
                            head.push(byte);
                        }
                        if tcp
                            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                            .await
                            .is_err()
                        {
                            return;
                        }
                    }
                });
            }
        });

        let upstream =
            Upstream::new(crate::tls::client_config(true, crate::tls::TCP_ALPN).unwrap());
        let make_req = || {
            Request::builder()
                .uri(format!("http://127.0.0.1:{}/ping", addr.port()))
                .header(HOST, format!("127.0.0.1:{}", addr.port()))
                .body(
                    Full::new(Bytes::new())
                        .map_err(|never| -> BoxError { match never {} })
                        .boxed_unsync(),
                )
                .unwrap()
        };

        // First request: drain body completely so sender returns to idle pool.
        let resp1 = upstream
            .send(false, "127.0.0.1", addr.port(), make_req())
            .await
            .unwrap();
        assert_eq!(resp1.into_body().collect().await.unwrap().to_bytes(), "ok");

        // Second request: must reuse the same TCP connection.
        let resp2 = upstream
            .send(false, "127.0.0.1", addr.port(), make_req())
            .await
            .unwrap();
        // Drop resp2 BEFORE draining body: sender must NOT be returned to pool.
        drop(resp2);
        assert_eq!(accept_count.load(std::sync::atomic::Ordering::SeqCst), 1);

        // Third request: must open a new connection because resp2 was dropped early.
        let resp3 = upstream
            .send(false, "127.0.0.1", addr.port(), make_req())
            .await
            .unwrap();
        assert_eq!(resp3.into_body().collect().await.unwrap().to_bytes(), "ok");
        assert_eq!(accept_count.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn http1_pool_does_not_reuse_when_connection_close_requested() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let accept_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let accepts_for_server = accept_count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut tcp, _)) = listener.accept().await else {
                    break;
                };
                accepts_for_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    while !head.ends_with(b"\r\n\r\n") {
                        let Ok(byte) = tcp.read_u8().await else {
                            return;
                        };
                        head.push(byte);
                    }
                    let _ = tcp
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: 2\r\n\r\nok",
                        )
                        .await;
                });
            }
        });

        let upstream =
            Upstream::new(crate::tls::client_config(true, crate::tls::TCP_ALPN).unwrap());
        for _ in 0..2 {
            let req = Request::builder()
                .uri(format!("http://127.0.0.1:{}/close", addr.port()))
                .header(HOST, format!("127.0.0.1:{}", addr.port()))
                .body(
                    Full::new(Bytes::new())
                        .map_err(|never| -> BoxError { match never {} })
                        .boxed_unsync(),
                )
                .unwrap();
            let resp = upstream
                .send(false, "127.0.0.1", addr.port(), req)
                .await
                .unwrap();
            assert_eq!(resp.into_body().collect().await.unwrap().to_bytes(), "ok");
        }
        assert_eq!(accept_count.load(std::sync::atomic::Ordering::SeqCst), 2);
    }
}
