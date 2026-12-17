//! Forwarding decrypted requests to origin servers.
//!
//! Ordinary HTTPS requests reuse a per-origin HTTP/2 connection when the
//! origin negotiates h2. HTTP/1.1 upgrades and HTTP/2 extended CONNECT keep
//! dedicated connections because they turn the request body into a long-lived
//! protocol stream.

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};
use std::task::Poll;
use std::time::Duration;

use bytes::Bytes;
use eyre::{Context, eyre};
use http::header::{HOST, HeaderValue};
use http::{Request, Response, Version};
use http_body_util::{BodyExt, combinators::UnsyncBoxBody};
use hyper::body::{Body, Incoming};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::ClientConfig;
use rustls::pki_types::ServerName;
use tokio::net::TcpStream;
use tokio::sync::Mutex as AsyncMutex;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tracing::debug;

use crate::error::{ProxyError, Result};
use crate::util::{authority_display, normalize_host, strip_brackets};

type BoxError = Box<dyn Error + Send + Sync>;
type UpstreamBody = UnsyncBoxBody<Bytes, BoxError>;
type H2Sender = hyper::client::conn::http2::SendRequest<UpstreamBody>;

// Hold protocol hints and reusable h2 senders for a bounded number of origins.
// Evicting a slot never aborts already active requests holding sender clones.
// Protocol probes do not retain sockets; reusable senders do. Keep their
// cache substantially smaller to preserve descriptor headroom on Linux.
const MAX_CACHED_ORIGINS: usize = 1024;
const MAX_CACHED_CONNECTION_ORIGINS: usize = 128;
pub(crate) const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const UPSTREAM_TLS_TIMEOUT: Duration = Duration::from_secs(15);
const CLIENT_CERT_PROBE_TIMEOUT: Duration = Duration::from_secs(5);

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
    fn new(host: &str, port: u16) -> Self {
        Self {
            host: normalize_host(host),
            port,
        }
    }
}

enum OriginProtocol {
    Unknown,
    Http1,
    Http2(H2Sender),
}

struct OriginSlot {
    protocol: AsyncMutex<OriginProtocol>,
}

impl OriginSlot {
    fn new() -> Self {
        Self {
            protocol: AsyncMutex::new(OriginProtocol::Unknown),
        }
    }
}

struct BoundedSlotCache<V> {
    slots: HashMap<OriginKey, Arc<V>>,
    insertion_order: VecDeque<OriginKey>,
    capacity: usize,
}

impl<V> BoundedSlotCache<V> {
    fn new(capacity: usize) -> Self {
        Self {
            slots: HashMap::new(),
            insertion_order: VecDeque::new(),
            capacity,
        }
    }

    fn get_or_insert_with(&mut self, key: OriginKey, create: impl FnOnce() -> V) -> Arc<V> {
        if let Some(existing) = self.slots.get(&key) {
            return existing.clone();
        }
        if self.slots.len() >= self.capacity {
            while let Some(oldest) = self.insertion_order.pop_front() {
                if self.slots.remove(&oldest).is_some() {
                    break;
                }
            }
        }
        let slot = Arc::new(create());
        self.insertion_order.push_back(key.clone());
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
    client_auth_required: Arc<StdMutex<BoundedSlotCache<AsyncMutex<Option<bool>>>>>,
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
        let probe_slot = self
            .client_auth_required
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert_with(OriginKey::new(host, port), || AsyncMutex::new(None));
        let mut cached = probe_slot.lock().await;
        if let Some(required) = *cached {
            return required;
        }

        let tcp = match connect_tcp_with_timeout(host, port, CLIENT_CERT_PROBE_TIMEOUT).await {
            Ok(tcp) => tcp,
            Err(_) => return false,
        };
        let bare_host = strip_brackets(host);
        let server_name = match ServerName::try_from(bare_host.to_owned()) {
            Ok(server_name) => server_name,
            Err(_) => return false,
        };
        let connector = TlsConnector::from(self.tls.clone());

        let handshake = tokio::time::timeout(
            CLIENT_CERT_PROBE_TIMEOUT,
            connector.connect(server_name, tcp),
        )
        .await;

        match handshake {
            Ok(Ok(tls)) => {
                *cached = Some(false);
                drop(cached);

                // Opportunistically seed the origin protocol/H2 pool from the
                // completed TLS session so the browser's first request skips a
                // second TCP+TLS handshake.
                let origin_slot = self.origin_slot(host, port);
                if let Ok(mut protocol) = origin_slot.protocol.try_lock()
                    && matches!(*protocol, OriginProtocol::Unknown)
                {
                    if tls.get_ref().1.alpn_protocol() == Some(b"h2") {
                        let authority = authority_display(host, port, true);
                        if let Ok(sender) = self
                            .open_h2_sender(TokioIo::new(tls), &authority, false)
                            .await
                        {
                            *protocol = OriginProtocol::Http2(sender);
                            debug!(
                                authority = %authority,
                                "seeded upstream HTTP/2 connection from client-cert probe"
                            );
                        }
                    } else {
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
                *cached = Some(true);
                true
            }
            _ => false,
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
    ) -> Result<Response<Incoming>>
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
    ) -> Result<Response<Incoming>>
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
    ) -> Result<Response<Incoming>> {
        let authority = format!("{host}:{port}");
        let requires_h2 = req.extensions().get::<hyper::ext::Protocol>().is_some();
        let requires_h1_upgrade = req.version() == http::Version::HTTP_11
            && req.headers().contains_key(http::header::UPGRADE)
            && req
                .headers()
                .get_all(http::header::CONNECTION)
                .iter()
                .filter_map(|value| value.to_str().ok())
                .flat_map(|value| value.split(','))
                .any(|token| token.trim().eq_ignore_ascii_case("upgrade"));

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
                return self.send_h1(TokioIo::new(tls), &authority, req).await;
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
                    .await;
            }

            return self
                .send_secure_reusable_h2(host, port, &authority, req)
                .await;
        }

        if requires_h2 {
            return Err(ProxyError::Upstream {
                authority,
                source: eyre!("extended CONNECT requires an HTTP/2 upstream"),
            }
            .into());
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
        self.send_h1(TokioIo::new(tcp), &authority, req).await
    }

    /// Use a cached HTTP/2 sender when possible. The per-origin async mutex is
    /// held across only the *first* TCP/TLS/HTTP2 handshake so concurrent first
    /// requests do not each create their own connection. Once h2 is established,
    /// callers clone the sender and multiplex outside the lock.
    ///
    /// If a pooled sender becomes closed before accepting the request (e.g. an
    /// origin GOAWAY or idle timeout), the slot is evicted and the request is
    /// retried once on a fresh connection because `req` has not been sent yet.
    async fn send_secure_reusable_h2(
        &self,
        host: &str,
        port: u16,
        authority: &str,
        mut req: Request<UpstreamBody>,
    ) -> Result<Response<Incoming>> {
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
                    return Ok(response);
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
                        return Self::send_h2_request(sender, authority, req).await;
                    }
                    *protocol = OriginProtocol::Unknown;
                }
            } else {
                *protocol = OriginProtocol::Unknown;
            }
        }

        if matches!(*protocol, OriginProtocol::Http1) {
            drop(protocol);
            let tls = self
                .connect_tls(host, port, authority, AlpnMode::Http1Only)
                .await?;
            return self.send_h1(TokioIo::new(tls), authority, req).await;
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
            Self::send_h2_request(sender, authority, req).await
        } else {
            *protocol = OriginProtocol::Http1;
            drop(protocol);
            self.send_h1(TokioIo::new(tls), authority, req).await
        }
    }

    fn origin_slot(&self, host: &str, port: u16) -> Arc<OriginSlot> {
        let key = OriginKey::new(host, port);
        self.origins
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get_or_insert_with(key, OriginSlot::new)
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

    async fn send_h1<I>(
        &self,
        io: I,
        authority: &str,
        mut req: Request<UpstreamBody>,
    ) -> Result<Response<Incoming>>
    where
        I: hyper::rt::Read + hyper::rt::Write + Send + Unpin + 'static,
    {
        prepare_http1_request(&mut req)?;
        let (mut sender, conn) =
            hyper::client::conn::http1::handshake(io)
                .await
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
        Ok(response)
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
        let mut builder = hyper::client::conn::http2::Builder::new(TokioExecutor::new());
        builder.adaptive_window(true);
        let (sender, mut conn) =
            builder
                .handshake(io)
                .await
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
}
