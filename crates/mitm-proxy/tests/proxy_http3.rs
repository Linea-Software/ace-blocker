#![cfg(feature = "http3")]

//! Integration tests for HTTP/3 (QUIC) interception.
//!
//! Uses a Rust h3 client (h3 + h3-quinn + quinn) to drive our own server.
//! This is the canonical h3 regression test for the stream-FIN bug.

mod common;

use bytes::Buf;
use bytes::Bytes;
use common::*;
use futures::future;
use http::{Request, Response, StatusCode};
use std::net::SocketAddr;
use std::sync::Arc;
use tempfile::TempDir;

/// Build a Rust h3 client that trusts our proxy CA.
fn h3_client_config(ca_pem: &str) -> rustls::ClientConfig {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for cert in
        rustls::pki_types::CertificateDer::pem_slice_iter(ca_pem.as_bytes()).filter_map(Result::ok)
    {
        roots.add(cert).unwrap();
    }
    let mut cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    cfg.alpn_protocols = vec![b"h3".to_vec()];
    cfg
}

async fn h3_get(
    proxy_h3_addr: std::net::SocketAddr,
    ca_pem: &str,
    target_host: &str,
    target_port: u16,
    path: &str,
) -> (StatusCode, String) {
    let (status, _, body) =
        h3_get_full(proxy_h3_addr, ca_pem, target_host, target_port, path).await;
    (status, body)
}

/// Like [`h3_get`], but also returns the response header map so tests can
/// assert on stripped headers.
async fn h3_get_full(
    proxy_h3_addr: std::net::SocketAddr,
    ca_pem: &str,
    target_host: &str,
    target_port: u16,
    path: &str,
) -> (StatusCode, http::HeaderMap, String) {
    let tls_cfg = h3_client_config(ca_pem);
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls_cfg)).unwrap();

    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(std::time::Duration::from_secs(8).try_into().unwrap()));
    client_config.transport_config(Arc::new(transport));
    endpoint.set_default_client_config(client_config);

    let conn = endpoint
        .connect(proxy_h3_addr, target_host)
        .unwrap()
        .await
        .unwrap();

    let (mut connection, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();

    let drive_handle = tokio::spawn(async move {
        future::poll_fn(|cx| connection.poll_close(cx)).await;
    });

    let uri = if target_port == 443 {
        format!("https://{target_host}{path}")
    } else {
        format!("https://{target_host}:{target_port}{path}")
    };
    let req = Request::builder().method("GET").uri(&uri).body(()).unwrap();

    let mut stream = send_request.send_request(req).await.unwrap();
    stream.finish().await.unwrap();

    let resp = stream.recv_response().await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let mut body = Vec::new();
    while let Some(chunk) = stream.recv_data().await.unwrap() {
        body.extend_from_slice(chunk.chunk());
    }

    let trailers = stream.recv_trailers().await.unwrap();
    assert!(trailers.is_none(), "should be no trailers for a simple GET");

    drop(send_request);
    drive_handle.await.unwrap();

    (status, headers, String::from_utf8_lossy(&body).to_string())
}

/// Spawn an HTTPS origin whose responses advertise `alt-svc` (the way real
/// servers tell clients to retry over QUIC/H3).
async fn spawn_alt_svc_origin() -> SocketAddr {
    use std::convert::Infallible;

    use http_body_util::Full;
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    let cert = self_signed_cert();
    let tls_cfg = tls_server_config(&cert);
    let acceptor = TlsAcceptor::from(tls_cfg);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => return,
            };
            let a = acceptor.clone();
            tokio::spawn(async move {
                let tls = match a.accept(stream).await {
                    Ok(t) => t,
                    Err(_) => return,
                };
                let io = TokioIo::new(tls);
                let svc = service_fn(|_req: Request<Incoming>| async {
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .header("alt-svc", "h3=\":443\"; ma=86400")
                            .body(Full::new(Bytes::from("alt-svc-test")))
                            .unwrap(),
                    )
                });
                let _ = auto::Builder::new(TokioExecutor::new())
                    .serve_connection(io, svc)
                    .await;
            });
        }
    });

    addr
}

async fn h3_post(
    proxy_h3_addr: std::net::SocketAddr,
    ca_pem: &str,
    target_host: &str,
    target_port: u16,
    path: &str,
    body_bytes: &[u8],
) -> (StatusCode, String) {
    let tls_cfg = h3_client_config(ca_pem);
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls_cfg)).unwrap();

    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    let mut client_config = quinn::ClientConfig::new(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(std::time::Duration::from_secs(8).try_into().unwrap()));
    client_config.transport_config(Arc::new(transport));
    endpoint.set_default_client_config(client_config);

    let conn = endpoint
        .connect(proxy_h3_addr, target_host)
        .unwrap()
        .await
        .unwrap();

    let (mut connection, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();

    let drive_handle = tokio::spawn(async move {
        future::poll_fn(|cx| connection.poll_close(cx)).await;
    });

    let uri = if target_port == 443 {
        format!("https://{target_host}{path}")
    } else {
        format!("https://{target_host}:{target_port}{path}")
    };
    let req = Request::builder()
        .method("POST")
        .uri(&uri)
        .header("content-type", "application/json")
        .body(())
        .unwrap();

    let mut stream = send_request.send_request(req).await.unwrap();
    stream
        .send_data(Bytes::from(body_bytes.to_vec()))
        .await
        .unwrap();
    stream.finish().await.unwrap();

    let resp = stream.recv_response().await.unwrap();
    let status = resp.status();
    let mut body = Vec::new();
    while let Some(chunk) = stream.recv_data().await.unwrap() {
        body.extend_from_slice(chunk.chunk());
    }

    let trailers = stream.recv_trailers().await.unwrap();
    assert!(trailers.is_none());

    drop(send_request);
    drive_handle.await.unwrap();

    (status, String::from_utf8_lossy(&body).to_string())
}

// Security contract written before engine HTTP/3 integration: a transparent
// QUIC listener must not mint certificates for unrelated browser origins.
#[tokio::test]
async fn http3_selective_interception_accepts_policy_host_and_rejects_other_sni() {
    init_tracing();
    let (origin_addr, _cert) = spawn_https_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();
    let cfg = ProxyConfig::new(tcp_addr, ca_dir.path())
        .verify_upstream(false)
        .with_http3(h3_addr);
    let proxy = MitmProxy::new(cfg.clone())
        .with_http3_sni_policy(Arc::new(|host: &str| host == "localhost"));
    let handle = tokio::spawn(async move { proxy.run().await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let ca_pem = std::fs::read_to_string(&cfg.ca_cert_path).unwrap();

    let (status, body) = h3_get(h3_addr, &ca_pem, "localhost", origin_addr.port(), "/echo").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("GET"));

    let tls_cfg = h3_client_config(&ca_pem);
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls_cfg)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic_crypto)));
    let denied = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        endpoint.connect(h3_addr, "unrelated.example").unwrap(),
    )
    .await
    .expect("handshake should be rejected promptly");
    assert!(
        denied.is_err(),
        "unapproved SNI must not get a proxy certificate"
    );
    handle.abort();
}

// An HTTP/3 connection may carry requests for multiple origins. Authorizing
// its handshake SNI cannot authorize a different request :authority.
#[tokio::test]
async fn http3_rejects_unapproved_coalesced_authority_before_forwarding() {
    init_tracing();
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();
    let cfg = ProxyConfig::new(tcp_addr, ca_dir.path())
        .verify_upstream(false)
        .with_http3(h3_addr);
    let proxy = MitmProxy::new(cfg.clone())
        .with_http3_sni_policy(Arc::new(|host: &str| host == "localhost"));
    let server = tokio::spawn(async move { proxy.run().await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let ca_pem = std::fs::read_to_string(&cfg.ca_cert_path).unwrap();
    let client_tls = h3_client_config(&ca_pem);
    let quic_crypto =
        quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(client_tls)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic_crypto)));
    let conn = endpoint
        .connect(h3_addr, "localhost")
        .unwrap()
        .await
        .unwrap();
    let (mut connection, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    let drive = tokio::spawn(async move {
        future::poll_fn(|cx| connection.poll_close(cx)).await;
    });

    let request = Request::builder()
        .method("GET")
        .uri("https://unapproved.example/private")
        .body(())
        .unwrap();
    let mut stream = send_request.send_request(request).await.unwrap();
    stream.finish().await.unwrap();
    let response = stream.recv_response().await.unwrap();
    assert_eq!(response.status(), StatusCode::MISDIRECTED_REQUEST);
    drop(stream);
    drop(send_request);
    drive.abort();
    server.abort();
}

struct RejectH3Requests;

#[async_trait::async_trait]
impl RequestInspector for RejectH3Requests {
    async fn inspect_request(
        &self,
        meta: &mitm_proxy::ConnMeta,
        _request: &mut mitm_proxy::BufferedRequest,
    ) -> RequestAction {
        assert_eq!(meta.protocol, mitm_proxy::inspect::Protocol::Http3);
        RequestAction::Respond(
            Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Bytes::from_static(b"ACE blocked"))
                .unwrap(),
        )
    }
}

#[tokio::test]
async fn http3_blocking_inspector_responds_without_an_upstream_connection() {
    init_tracing();
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();
    let cfg = ProxyConfig::new(tcp_addr, ca_dir.path())
        .verify_upstream(false)
        .with_http3(h3_addr);
    let proxy = MitmProxy::new(cfg.clone())
        .with_request_inspector(Arc::new(RejectH3Requests))
        .with_http3_sni_policy(Arc::new(|host: &str| host == "localhost"));
    let server = tokio::spawn(async move { proxy.run().await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;

    let ca_pem = std::fs::read_to_string(&cfg.ca_cert_path).unwrap();
    // TCP port 9 has no origin: this must succeed entirely at the request
    // inspector, without attempting any upstream connection.
    let (status, body) = h3_get(h3_addr, &ca_pem, "localhost", 9, "/private").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, "ACE blocked");
    server.abort();
}

#[tokio::test]
async fn http3_get_body() {
    init_tracing();

    let (origin_addr, _cert) = spawn_https_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();

    let inspectors = Inspectors::default();
    let (ca_pem, _handle) =
        start_proxy_on(tcp_addr, Some(h3_addr), ca_dir.path(), inspectors).await;

    let (status, body) = h3_get(
        h3_addr,
        &ca_pem,
        "localhost",
        origin_addr.port(),
        "/echo?h3=1",
    )
    .await;

    assert_eq!(status, 200);
    assert!(body.contains("\"method\":\"GET\""));
    assert!(body.contains("/echo?h3=1"));
}

#[tokio::test]
async fn http3_post_body_roundtrip() {
    init_tracing();

    let (origin_addr, _cert) = spawn_https_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();

    let inspectors = Inspectors::default();
    let (ca_pem, _handle) =
        start_proxy_on(tcp_addr, Some(h3_addr), ca_dir.path(), inspectors).await;

    let body_bytes = br#"{"h3":"post-test"}"#;
    let (status, body) = h3_post(
        h3_addr,
        &ca_pem,
        "localhost",
        origin_addr.port(),
        "/echo",
        body_bytes,
    )
    .await;

    assert_eq!(status, 200);
    assert!(body.contains("\"method\":\"POST\""));
    assert!(body.contains("h3"));
    assert!(body.contains("post-test"));
}

#[tokio::test]
async fn http3_stream_finishes_cleanly() {
    init_tracing();

    let (origin_addr, _cert) = spawn_https_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();

    let inspectors = Inspectors::default();
    let (ca_pem, _handle) =
        start_proxy_on(tcp_addr, Some(h3_addr), ca_dir.path(), inspectors).await;

    for i in 0..3 {
        let (status, body) = h3_get(
            h3_addr,
            &ca_pem,
            "localhost",
            origin_addr.port(),
            &format!("/echo?seq={i}"),
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains(&format!("?seq={i}")));
    }
}

#[tokio::test]
async fn http3_strips_alt_svc_header() {
    init_tracing();

    let origin = spawn_alt_svc_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();

    let inspectors = Inspectors::default();
    let (ca_pem, _handle) =
        start_proxy_on(tcp_addr, Some(h3_addr), ca_dir.path(), inspectors).await;

    let (status, headers, body) =
        h3_get_full(h3_addr, &ca_pem, "localhost", origin.port(), "/").await;

    assert_eq!(status, 200);
    assert_eq!(body, "alt-svc-test");
    assert!(
        !headers.contains_key("alt-svc"),
        "alt-svc must not be forwarded to the client over H3"
    );
}

#[tokio::test]
async fn http3_streams_request_body_without_buffering() {
    use http_body_util::BodyExt;
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto;
    use tokio::net::TcpListener;
    use tokio::sync::oneshot;
    use tokio_rustls::TlsAcceptor;

    init_tracing();

    let (first_chunk_tx, first_chunk_rx) = oneshot::channel::<Vec<u8>>();
    let first_chunk_tx = Arc::new(tokio::sync::Mutex::new(Some(first_chunk_tx)));

    let cert = self_signed_cert();
    let tls_cfg = tls_server_config(&cert);
    let acceptor = TlsAcceptor::from(tls_cfg);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(stream).await.unwrap();
        let svc = service_fn(move |mut req: Request<Incoming>| {
            let first_chunk_tx = first_chunk_tx.clone();
            async move {
                let first = req.body_mut().frame().await.unwrap().unwrap();
                let data = first.into_data().unwrap();
                if let Some(tx) = first_chunk_tx.lock().await.take() {
                    let _ = tx.send(data.to_vec());
                }
                let rest = req.into_body().collect().await.unwrap().to_bytes();
                let mut combined = data.to_vec();
                combined.extend_from_slice(&rest);
                Ok::<_, std::convert::Infallible>(
                    Response::builder()
                        .status(StatusCode::OK)
                        .body(http_body_util::Full::new(Bytes::from(combined)))
                        .unwrap(),
                )
            }
        });
        let _ = auto::Builder::new(TokioExecutor::new())
            .serve_connection(TokioIo::new(tls), svc)
            .await;
    });

    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();
    // NoopInspector selects RequestBodyMode::Stream.
    let (ca_pem, _handle) =
        start_proxy_on(tcp_addr, Some(h3_addr), ca_dir.path(), Inspectors::default()).await;

    let tls_cfg = h3_client_config(&ca_pem);
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls_cfg)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic_crypto)));
    let conn = endpoint
        .connect(h3_addr, "localhost")
        .unwrap()
        .await
        .unwrap();
    let (mut connection, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    let drive = tokio::spawn(async move {
        future::poll_fn(|cx| connection.poll_close(cx)).await;
    });

    let req = Request::builder()
        .method("POST")
        .uri(format!("https://localhost:{}/upload", origin_addr.port()))
        .body(())
        .unwrap();
    let mut stream = send_request.send_request(req).await.unwrap();
    stream.send_data(Bytes::from_static(b"chunk-1:")).await.unwrap();

    // Origin must receive chunk-1 BEFORE the client sends chunk-2 or FIN.
    let got_first = tokio::time::timeout(std::time::Duration::from_secs(3), first_chunk_rx)
        .await
        .expect("HTTP/3 RequestBodyMode::Stream must forward first chunk before FIN")
        .unwrap();
    assert_eq!(got_first, b"chunk-1:");

    stream.send_data(Bytes::from_static(b"chunk-2")).await.unwrap();
    stream.finish().await.unwrap();

    let resp = stream.recv_response().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let mut body = Vec::new();
    while let Some(chunk) = stream.recv_data().await.unwrap() {
        body.extend_from_slice(chunk.chunk());
    }
    assert_eq!(body, b"chunk-1:chunk-2");

    drop(stream);
    drop(send_request);
    drive.abort();
}

struct RewriteToHttp {
    port: u16,
}

#[async_trait::async_trait]
impl RequestInspector for RewriteToHttp {
    async fn inspect_request_head(
        &self,
        _meta: &mitm_proxy::ConnMeta,
        req: &mut mitm_proxy::BufferedRequest,
    ) -> RequestAction {
        *req.uri_mut() = format!("http://127.0.0.1:{}/downgraded", self.port)
            .parse()
            .unwrap();
        RequestAction::Continue
    }

    fn request_body_mode(
        &self,
        _meta: &mitm_proxy::ConnMeta,
        _req: &mitm_proxy::BufferedRequest,
    ) -> mitm_proxy::RequestBodyMode {
        mitm_proxy::RequestBodyMode::Stream
    }

    async fn inspect_request(
        &self,
        _meta: &mitm_proxy::ConnMeta,
        _req: &mut mitm_proxy::BufferedRequest,
    ) -> RequestAction {
        RequestAction::Continue
    }
}

#[tokio::test]
async fn http3_inspector_scheme_change_to_http_uses_plaintext_upstream() {
    init_tracing();
    let origin = spawn_http1_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();
    let inspectors = Inspectors {
        request: Arc::new(RewriteToHttp { port: origin.port() }),
        ..Inspectors::default()
    };
    let (ca_pem, _handle) = start_proxy_on(tcp_addr, Some(h3_addr), ca_dir.path(), inspectors).await;

    let (status, body) = h3_get(h3_addr, &ca_pem, "localhost", 9, "/original").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("/downgraded"), "got body: {body}");
}

struct BufferResponses;

#[async_trait::async_trait]
impl mitm_proxy::ResponseInspector for BufferResponses {
    fn response_body_mode(
        &self,
        _meta: &mitm_proxy::ConnMeta,
        _req_head: &http::request::Parts,
        _res_head: &mitm_proxy::BufferedResponse,
    ) -> mitm_proxy::ResponseBodyMode {
        mitm_proxy::ResponseBodyMode::Buffer
    }

    async fn inspect_response(
        &self,
        _meta: &mitm_proxy::ConnMeta,
        _req_head: &http::request::Parts,
        _res: &mut mitm_proxy::BufferedResponse,
    ) -> mitm_proxy::ResponseAction {
        mitm_proxy::ResponseAction::Continue
    }
}

#[tokio::test]
async fn http3_sets_content_length_on_buffered_get_and_preserves_head_content_length() {
    use hyper::body::Incoming;
    use hyper::service::service_fn;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use hyper_util::server::conn::auto;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    init_tracing();

    let cert = self_signed_cert();
    let tls_cfg = tls_server_config(&cert);
    let acceptor = TlsAcceptor::from(tls_cfg);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let acceptor = acceptor.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let svc = service_fn(|req: Request<Incoming>| async move {
                    if req.method() == http::Method::HEAD {
                        Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .header(http::header::CONTENT_LENGTH, "4321")
                                .body(http_body_util::Full::new(Bytes::new()))
                                .unwrap(),
                        )
                    } else {
                        Ok::<_, std::convert::Infallible>(
                            Response::builder()
                                .status(StatusCode::OK)
                                .body(http_body_util::Full::new(Bytes::from_static(b"hello-h3")))
                                .unwrap(),
                        )
                    }
                });
                let _ = auto::Builder::new(TokioExecutor::new())
                    .serve_connection(TokioIo::new(tls), svc)
                    .await;
            });
        }
    });

    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let h3_addr = pick_udp_addr();
    let inspectors = Inspectors {
        response: Arc::new(BufferResponses),
        ..Inspectors::default()
    };
    let (ca_pem, _handle) = start_proxy_on(tcp_addr, Some(h3_addr), ca_dir.path(), inspectors).await;

    let (status, headers, body) =
        h3_get_full(h3_addr, &ca_pem, "localhost", origin_addr.port(), "/buffered").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "hello-h3");
    assert_eq!(
        headers.get(http::header::CONTENT_LENGTH).unwrap(),
        "8",
        "buffered HTTP/3 response must carry exact Content-Length"
    );

    let tls_cfg = h3_client_config(&ca_pem);
    let quic_crypto = quinn::crypto::rustls::QuicClientConfig::try_from(Arc::new(tls_cfg)).unwrap();
    let mut endpoint = quinn::Endpoint::client("127.0.0.1:0".parse().unwrap()).unwrap();
    endpoint.set_default_client_config(quinn::ClientConfig::new(Arc::new(quic_crypto)));
    let conn = endpoint
        .connect(h3_addr, "localhost")
        .unwrap()
        .await
        .unwrap();
    let (mut connection, mut send_request) = h3::client::new(h3_quinn::Connection::new(conn))
        .await
        .unwrap();
    let drive = tokio::spawn(async move {
        future::poll_fn(|cx| connection.poll_close(cx)).await;
    });
    let req = Request::builder()
        .method("HEAD")
        .uri(format!("https://localhost:{}/head", origin_addr.port()))
        .body(())
        .unwrap();
    let mut stream = send_request.send_request(req).await.unwrap();
    stream.finish().await.unwrap();
    let resp = stream.recv_response().await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(http::header::CONTENT_LENGTH).unwrap(),
        "4321",
        "unmutated HEAD Content-Length must be preserved over HTTP/3"
    );
    drop(stream);
    drop(send_request);
    drive.abort();
}
