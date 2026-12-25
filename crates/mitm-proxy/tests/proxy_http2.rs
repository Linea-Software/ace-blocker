//! Integration tests for HTTP/2 MITM through the CONNECT tunnel.

mod common;

use bytes::Bytes;
use common::*;
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::Poll;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;

async fn h2_extended_connect_echo(
    mut req: Request<Incoming>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    assert_eq!(req.method(), http::Method::CONNECT);
    let protocol = req
        .extensions()
        .get::<hyper::ext::Protocol>()
        .expect(":protocol must reach the origin");
    assert_eq!(protocol.as_str(), "websocket");
    let upgrade = hyper::upgrade::on(&mut req);
    tokio::spawn(async move {
        let mut stream = TokioIo::new(upgrade.await.unwrap());
        let mut buffer = [0; 1024];
        while let Ok(count) = stream.read(&mut buffer).await {
            if count == 0 || stream.write_all(&buffer[..count]).await.is_err() {
                break;
            }
        }
    });
    Ok(Response::new(Full::new(Bytes::new())))
}

async fn spawn_h2_extended_connect_origin() -> (std::net::SocketAddr, SelfSignedCert) {
    let cert = self_signed_cert();
    let mut tls_cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert.cert_chain.clone(), cert.key_der())
        .unwrap();
    tls_cfg.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        let service = service_fn(h2_extended_connect_echo);
        let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
        builder.enable_connect_protocol();
        let _ = builder.serve_connection(TokioIo::new(tls), service).await;
    });

    (addr, cert)
}

async fn spawn_h2_large_header_origin() -> (std::net::SocketAddr, SelfSignedCert) {
    let cert = self_signed_cert();
    let mut tls_cfg = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(cert.cert_chain.clone(), cert.key_der())
        .unwrap();
    tls_cfg.alpn_protocols = vec![b"h2".to_vec()];
    let acceptor = TlsAcceptor::from(Arc::new(tls_cfg));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let tls = acceptor.accept(tcp).await.unwrap();
        let service = service_fn(|_req: Request<Incoming>| async {
            Ok::<_, Infallible>(Response::new(Full::new(Bytes::new())))
        });
        let mut builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
        builder.max_header_list_size(64 * 1024);
        let _ = builder.serve_connection(TokioIo::new(tls), service).await;
    });

    (addr, cert)
}

/// Helper: do a CONNECT tunnel (raw TCP), then make multiple h2 requests on
/// the same TLS connection.
async fn h2_multiplexed_requests(
    proxy_addr: std::net::SocketAddr,
    ca_pem: &str,
    host: &str,
    port: u16,
) {
    use rustls::pki_types::pem::PemObject;
    let mut roots = rustls::RootCertStore::empty();
    for cert in
        rustls::pki_types::CertificateDer::pem_slice_iter(ca_pem.as_bytes()).filter_map(Result::ok)
    {
        roots.add(cert).unwrap();
    }
    let mut tls_cfg = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    tls_cfg.alpn_protocols = vec![b"h2".to_vec()];
    let tls_cfg = Arc::new(tls_cfg);

    // Raw CONNECT — write the request, read the 200, then upgrade to TLS.
    let mut tcp = tokio::net::TcpStream::connect(proxy_addr).await.unwrap();
    tcp.set_nodelay(true).ok();

    let connect_bytes = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n\r\n");
    tokio::io::AsyncWriteExt::write_all(&mut tcp, connect_bytes.as_bytes())
        .await
        .unwrap();

    // Read response until double CRLF
    let mut buf = [0u8; 4096];
    use tokio::io::AsyncReadExt;
    let mut total = 0;
    let mut found_end = false;
    while total < buf.len() {
        let n = tcp.read(&mut buf[total..total + 1]).await.unwrap();
        if n == 0 {
            break;
        }
        total += n;
        if total >= 4 && &buf[total - 4..total] == b"\r\n\r\n" {
            found_end = true;
            break;
        }
    }
    assert!(found_end, "CONNECT response must end with double CRLF");
    let response_head = String::from_utf8_lossy(&buf[..total]);
    assert!(
        response_head.contains("200"),
        "CONNECT must return 200, got: {response_head}"
    );

    let tls_stream = tokio_rustls::TlsConnector::from(tls_cfg)
        .connect(
            rustls::pki_types::ServerName::try_from(host.to_string()).unwrap(),
            tcp,
        )
        .await
        .unwrap();

    // Verify ALPN via the TLS session state without consuming the stream.
    let (_, tls_state) = tls_stream.get_ref();
    assert_eq!(
        tls_state.alpn_protocol(),
        Some(b"h2".as_slice()),
        "ALPN must negotiate h2"
    );

    let tls_io = TokioIo::new(tls_stream);
    let (mut h2_sender, h2_conn) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), tls_io)
            .await
            .unwrap();
    tokio::spawn(async {
        let _ = h2_conn.await;
    });

    let req1 = Request::builder()
        .method("GET")
        .uri("/echo?a=1")
        .header("host", host)
        .body(Full::new(Bytes::new()))
        .unwrap();
    let req2 = Request::builder()
        .method("GET")
        .uri("/echo?b=2")
        .header("host", host)
        .body(Full::new(Bytes::new()))
        .unwrap();

    let (resp1, resp2) = tokio::join!(h2_sender.send_request(req1), h2_sender.send_request(req2));

    let resp1 = resp1.unwrap();
    let resp2 = resp2.unwrap();

    assert_eq!(resp1.status(), 200);
    assert_eq!(resp2.status(), 200);

    let body1 = resp1.into_body().collect().await.unwrap().to_bytes();
    let body2 = resp2.into_body().collect().await.unwrap().to_bytes();
    let b1 = String::from_utf8_lossy(&body1);
    let b2 = String::from_utf8_lossy(&body2);

    assert!(b1.contains("/echo?a=1"));
    assert!(b2.contains("/echo?b=2"));
}

#[tokio::test]
async fn http2_mitm_get() {
    init_tracing();

    let (origin_addr, _cert) = spawn_https_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;

    let inspectors = Inspectors::default();
    let (ca_pem, _handle) = start_proxy_on(tcp_addr, None, ca_dir.path(), inspectors).await;

    let (status, body) = proxy_connect_get(
        tcp_addr,
        &ca_pem,
        "localhost",
        origin_addr.port(),
        "/echo?h2=1",
    )
    .await;

    assert_eq!(status, http::StatusCode::OK);
    assert!(body.contains("\"method\":\"GET\""));
    assert!(body.contains("/echo?h2=1"));
}

#[tokio::test]
async fn http2_post_body_roundtrip() {
    init_tracing();

    let (origin_addr, _cert) = spawn_https_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;

    let inspectors = Inspectors::default();
    let (ca_pem, _handle) = start_proxy_on(tcp_addr, None, ca_dir.path(), inspectors).await;

    let (status, body) = proxy_connect_post(
        tcp_addr,
        &ca_pem,
        "localhost",
        origin_addr.port(),
        "/echo",
        r#"{"key":"value"}"#,
        &[("x-test", "h2-post")],
    )
    .await;

    assert_eq!(status, http::StatusCode::OK);
    assert!(body.contains("\"method\":\"POST\""));
    assert!(body.contains("\"key\":\"value\""));
    assert!(body.contains("h2-post"));
}

#[tokio::test]
async fn http2_concurrent_multiplexed_streams() {
    init_tracing();

    let (origin_addr, _cert) = spawn_https_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;

    let inspectors = Inspectors::default();
    let (ca_pem, _handle) = start_proxy_on(tcp_addr, None, ca_dir.path(), inspectors).await;

    h2_multiplexed_requests(tcp_addr, &ca_pem, "localhost", origin_addr.port()).await;
}

#[tokio::test]
async fn http2_accepts_request_headers_larger_than_hyper_default() {
    init_tracing();

    let (origin_addr, _cert) = spawn_h2_large_header_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let inspectors = Inspectors::default();
    let (ca_pem, _handle) = start_proxy_on(tcp_addr, None, ca_dir.path(), inspectors).await;

    let tls = connect_tls_through_proxy(
        tcp_addr,
        &ca_pem,
        "localhost",
        origin_addr.port(),
        vec![b"h2".to_vec()],
    )
    .await;
    let (mut sender, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    tokio::spawn(async move {
        let _ = connection.await;
    });

    // Hyper's server-side HTTP/2 default is currently 16 KiB. Real browser
    // requests can exceed that once cookies and client-hint headers accumulate.
    let large_header = "x".repeat(20 * 1024);
    let request = Request::builder()
        .method("GET")
        .uri("/large-header")
        .header("host", "localhost")
        .header("x-large-header", large_header)
        .body(Full::new(Bytes::new()))
        .unwrap();

    let response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn http2_reuses_one_upstream_connection_for_multiple_streams() {
    init_tracing();

    let (origin_addr, _cert, accept_count) = spawn_https_origin_with_accept_count().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;

    let inspectors = Inspectors::default();
    let (ca_pem, _handle) = start_proxy_on(tcp_addr, None, ca_dir.path(), inspectors).await;

    h2_multiplexed_requests(tcp_addr, &ca_pem, "localhost", origin_addr.port()).await;

    assert_eq!(
        accept_count.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "two browser h2 streams should reuse one upstream TLS/h2 connection"
    );
}
#[tokio::test]
async fn http2_extended_connect_preserves_protocol_and_stream_body() {
    exercise_extended_connect(false).await;
}

#[tokio::test]
async fn http2_extended_connect_closes_after_policy_change() {
    exercise_extended_connect(true).await;
}

async fn exercise_extended_connect(terminate: bool) {
    init_tracing();

    let (origin_addr, _cert) = spawn_h2_extended_connect_origin().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let policy = Arc::new(MutableTunnelPolicy::default());
    let inspectors = Inspectors {
        request: policy.clone(),
        ..Inspectors::default()
    };
    let (ca_pem, _handle) = start_proxy_on(tcp_addr, None, ca_dir.path(), inspectors).await;

    let tls = connect_tls_through_proxy(
        tcp_addr,
        &ca_pem,
        "localhost",
        origin_addr.port(),
        vec![b"h2".to_vec()],
    )
    .await;
    let (mut sender, mut connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(tls))
            .await
            .unwrap();
    tokio::time::timeout(
        std::time::Duration::from_secs(2),
        std::future::poll_fn(|context| {
            let result = Pin::new(&mut connection).poll(context);
            if connection.is_extended_connect_protocol_enabled() {
                Poll::Ready(())
            } else {
                assert!(
                    result.is_pending(),
                    "connection closed before CONNECT setting"
                );
                Poll::Pending
            }
        }),
    )
    .await
    .expect("proxy must advertise extended CONNECT");
    tokio::spawn(async move {
        let _ = connection.await;
    });

    let request = Request::builder()
        .method(http::Method::CONNECT)
        .version(http::Version::HTTP_2)
        .uri(format!(
            "https://localhost:{}/websocket",
            origin_addr.port()
        ))
        .header("host", "localhost")
        .extension(hyper::ext::Protocol::from_static("websocket"))
        .body(Full::new(Bytes::new()))
        .unwrap();
    let mut response = sender.send_request(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        let mut stream = TokioIo::new(hyper::upgrade::on(&mut response).await.unwrap());
        for payload in [b"first message".as_slice(), b"second message".as_slice()] {
            stream.write_all(payload).await.unwrap();
            let mut echoed = vec![0; payload.len()];
            stream.read_exact(&mut echoed).await.unwrap();
            assert_eq!(echoed, payload);
        }
        if terminate {
            policy
                .terminate
                .store(true, std::sync::atomic::Ordering::SeqCst);
            let mut byte = [0];
            assert!(matches!(stream.read(&mut byte).await, Ok(0) | Err(_)));
        }
    })
    .await
    .expect("extended CONNECT must relay after its handshake");
}

#[tokio::test]
async fn http2_reconnects_transparently_when_pooled_upstream_closes() {
    init_tracing();

    let cert = self_signed_cert();
    let tls_cfg = tls_server_config(&cert);
    let acceptor = TlsAcceptor::from(tls_cfg);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin_addr = listener.local_addr().unwrap();
    let accept_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let accepts_for_server = accept_count.clone();
    let (close_first_tx, close_first_rx) = tokio::sync::oneshot::channel::<()>();
    let close_first_rx = Arc::new(tokio::sync::Mutex::new(Some(close_first_rx)));

    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let connection_index =
                accepts_for_server.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let acceptor = acceptor.clone();
            let close_first_rx = close_first_rx.clone();
            tokio::spawn(async move {
                let Ok(tls) = acceptor.accept(stream).await else {
                    return;
                };
                let service = service_fn(|req: Request<Incoming>| async move {
                    let body = format!("ok:{}", req.uri().path());
                    Ok::<_, Infallible>(
                        Response::builder()
                            .status(StatusCode::OK)
                            .body(Full::new(Bytes::from(body)))
                            .unwrap(),
                    )
                });
                let builder = hyper::server::conn::http2::Builder::new(TokioExecutor::new());
                let conn = builder.serve_connection(TokioIo::new(tls), service);
                if connection_index == 0 {
                    let rx = close_first_rx.lock().await.take();
                    tokio::pin!(conn);
                    if let Some(rx) = rx {
                        tokio::select! {
                            _ = &mut conn => {}
                            _ = rx => {
                                conn.as_mut().graceful_shutdown();
                                let _ = conn.await;
                            }
                        }
                    } else {
                        let _ = conn.await;
                    }
                } else {
                    let _ = conn.await;
                }
            });
        }
    });

    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let (ca_pem, _handle) =
        start_proxy_on(tcp_addr, None, ca_dir.path(), Inspectors::default()).await;

    let (status1, body1) =
        proxy_connect_get(tcp_addr, &ca_pem, "localhost", origin_addr.port(), "/first").await;
    assert_eq!(status1, StatusCode::OK);
    assert_eq!(body1, "ok:/first");

    // Gracefully close the first pooled H2 connection from the origin side.
    close_first_tx.send(()).unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;

    // Next request must transparently reconnect rather than surfacing 502.
    let (status2, body2) = proxy_connect_get(
        tcp_addr,
        &ca_pem,
        "localhost",
        origin_addr.port(),
        "/second",
    )
    .await;
    assert_eq!(status2, StatusCode::OK);
    assert_eq!(body2, "ok:/second");
    assert_eq!(
        accept_count.load(std::sync::atomic::Ordering::SeqCst),
        2,
        "proxy must open a fresh upstream H2 connection after the pooled one closed"
    );
}

#[tokio::test]
async fn client_cert_probe_reuses_h2_connection_for_first_request() {
    init_tracing();

    let (origin_addr, _cert, accept_count) = spawn_https_origin_with_accept_count().await;
    let ca_dir = TempDir::new().unwrap();
    let tcp_addr = pick_tcp_addr().await;
    let config = ProxyConfig::new(tcp_addr, ca_dir.path())
        .verify_upstream(false)
        .preserve_client_cert_auth(true);
    let ca_path = config.ca_cert_path.clone();
    let proxy = MitmProxy::new(config)
        .with_inspectors(Inspectors::default())
        .with_intercept_decider(Arc::new(InterceptAll));
    let handle = tokio::spawn(async move {
        let _ = proxy.run().await;
    });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let ca_pem = std::fs::read_to_string(ca_path).unwrap();

    let (status, body) =
        proxy_connect_get(tcp_addr, &ca_pem, "localhost", origin_addr.port(), "/echo").await;
    assert_eq!(status, StatusCode::OK);
    assert!(body.contains("/echo"));
    assert_eq!(
        accept_count.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "client-cert probe must seed the H2 pool instead of wasting a second TLS handshake"
    );
    handle.abort();
}
