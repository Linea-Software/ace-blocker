//! HTTP/3 over QUIC interception.
//!
//! Unlike the TCP proxy there is no cleartext CONNECT step in QUIC: a client
//! that reaches this UDP endpoint is already speaking QUIC + HTTP/3 to us. We
//! terminate QUIC with a per-host certificate (same [`DynamicCertResolver`] the
//! TCP side uses), decode each HTTP/3 request, run it through the inspect hooks,
//! and forward it upstream over HTTPS (HTTP/2 or HTTP/1.x — protocol downgrade
//! toward the origin is transparent to the client).
//!
//! QUIC concerns the task didn't have to solve by hand are handled by quinn:
//! * unreliable UDP transport, loss recovery and flow control,
//! * connection migration across network paths,
//! * 0-RTT (accepted when the client offers it and the TLS config allows it).
//!
//! Each request stream is served on its own task, so the multiplexed streams of
//! one connection are handled concurrently.

use std::net::SocketAddr;
use std::sync::Arc;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full, Limited};
use tracing::{debug, info, warn};

use crate::error::Result;
use crate::inspect::{ConnMeta, Protocol, RequestAction, RequestBodyMode, ResponseBodyMode};
use crate::state::SharedState;
use crate::util::{
    absolute_uri, authority_display, ensure_host_header, snapshot_request_head, strip_hop_by_hop,
};

/// The h3 request stream type over a quinn connection, carrying `Bytes` bodies.
type H3Stream = h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;
type SniPolicy = Arc<dyn Fn(&str) -> bool + Send + Sync>;
const MAX_BUFFERED_REQUEST_BODY: usize = 16 * 1024 * 1024;
const MAX_BUFFERED_RESPONSE_BODY: usize = 32 * 1024 * 1024;

/// Bind the QUIC endpoint and serve HTTP/3 until the process exits.
pub async fn serve(state: SharedState, addr: SocketAddr, policy: Option<SniPolicy>) -> Result<()> {
    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(state.h3_tls.clone())
        .map_err(|error| eyre::eyre!("building QUIC server crypto: {error}"))?;
    let server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));

    let endpoint = quinn::Endpoint::server(server_config, addr)
        .map_err(|error| eyre::eyre!("binding QUIC endpoint on {addr}: {error}"))?;
    info!("HTTP/3 (QUIC) proxy listening on udp://{addr}");

    while let Some(incoming) = endpoint.accept().await {
        let state = state.clone();
        let policy = policy.clone();
        tokio::spawn(async move {
            if let Err(error) = serve_connection(incoming, state, policy).await {
                debug!("h3 connection ended: {error:#}");
            }
        });
    }

    Ok(())
}

/// Complete the QUIC handshake and serve every HTTP/3 request on the connection.
async fn serve_connection(
    incoming: quinn::Incoming,
    state: SharedState,
    policy: Option<SniPolicy>,
) -> Result<()> {
    let connecting = incoming
        .accept()
        .map_err(|error| eyre::eyre!("accepting QUIC connection: {error}"))?;
    let conn = connecting
        .await
        .map_err(|error| eyre::eyre!("QUIC handshake failed: {error}"))?;
    let peer = conn.remote_address();
    debug!("QUIC connection established from {peer}");

    let mut h3_conn: h3::server::Connection<h3_quinn::Connection, Bytes> = h3::server::builder()
        .send_grease(false)
        .build(h3_quinn::Connection::new(conn))
        .await
        .map_err(|error| eyre::eyre!("establishing h3 connection: {error}"))?;

    loop {
        match h3_conn.accept().await {
            Ok(Some(resolver)) => {
                let state = state.clone();
                let policy = policy.clone();
                tokio::spawn(async move {
                    let (req, stream) = match resolver.resolve_request().await {
                        Ok(pair) => pair,
                        Err(error) => {
                            debug!("resolving h3 request failed: {error}");
                            return;
                        }
                    };
                    if let Err(error) = handle_request(req, stream, peer, state, policy).await {
                        debug!("h3 request error: {error:#}");
                    }
                });
            }
            // No more requests on this connection.
            Ok(None) => break,
            Err(error) => {
                debug!("h3 accept error: {error}");
                break;
            }
        }
    }

    Ok(())
}

/// Handle a single decoded HTTP/3 request end-to-end.
async fn handle_request(
    req: Request<()>,
    mut stream: H3Stream,
    peer: SocketAddr,
    state: SharedState,
    policy: Option<SniPolicy>,
) -> Result<()> {
    let (parts, ()) = req.into_parts();

    // The `:authority`/`:scheme`/`:path` pseudo-headers give us an absolute URI.
    let Some(host) = parts.uri.host().map(str::to_owned) else {
        return respond_error(&mut stream, StatusCode::BAD_REQUEST, "missing :authority").await;
    };
    let port = parts.uri.port_u16().unwrap_or(443);
    if policy.as_ref().is_some_and(|policy| !policy(&host)) {
        return respond_error(
            &mut stream,
            StatusCode::MISDIRECTED_REQUEST,
            "unapproved :authority",
        )
        .await;
    }
    let authority = authority_display(&host, port, true);

    let meta = ConnMeta {
        client_addr: peer,
        protocol: Protocol::Http3,
        is_tls: true,
        authority,
    };

    // Rebuild an absolute target URI to match TCP path behaviour inside the
    // tunnel — origin-form URIs from HTTP/3 pseudo-headers may lack
    // scheme/authority depending on the h3 library version.
    let abs_uri = absolute_uri(&parts.uri, &host, port, true)
        .map_err(|error| eyre::eyre!("bad h3 request URI: {error}"))?;
    let original_abs_uri = abs_uri.clone();
    let mut parts = parts;
    parts.uri = abs_uri;

    // Inspect request metadata before draining the QUIC request body so blocked
    // requests fail immediately without buffering megabytes of upload payload.
    let mut request_head = Request::from_parts(parts, Bytes::new());
    match state
        .inspectors
        .request
        .inspect_request_head(&meta, &mut request_head)
        .await
    {
        RequestAction::Continue => {}
        RequestAction::Respond(resp) => return send_response(&mut stream, resp).await,
    }

    let body_mode = state
        .inspectors
        .request
        .request_body_mode(&meta, &request_head);

    // Drain the request body from the QUIC stream.
    let mut body = BytesMut::new();
    while let Some(mut chunk) = stream
        .recv_data()
        .await
        .map_err(|error| eyre::eyre!("reading h3 request body: {error}"))?
    {
        if body.len().saturating_add(chunk.remaining()) > MAX_BUFFERED_REQUEST_BODY {
            return respond_error(
                &mut stream,
                StatusCode::PAYLOAD_TOO_LARGE,
                "request body too large",
            )
            .await;
        }
        body.put(&mut chunk);
    }
    let body = body.freeze();

    let (req_head, _) = request_head.into_parts();
    let mut buffered = Request::from_parts(req_head, body);

    if body_mode == RequestBodyMode::Buffer {
        match state
            .inspectors
            .request
            .inspect_request(&meta, &mut buffered)
            .await
        {
            RequestAction::Continue => {}
            RequestAction::Respond(resp) => return send_response(&mut stream, resp).await,
        }
    }

    // Build the upstream call (always HTTPS from an intercepted h3 request).
    let (req_head, req_body) = buffered.into_parts();
    let (target_host, target_port) = if req_head.uri == original_abs_uri {
        (host.clone(), port)
    } else {
        let target_host = req_head
            .uri
            .host()
            .map(str::to_owned)
            .unwrap_or_else(|| host.clone());
        let target_port = if req_head.uri.authority().is_some() {
            req_head.uri.port_u16().unwrap_or(443)
        } else {
            port
        };
        (target_host, target_port)
    };
    let head_snapshot = snapshot_request_head(&req_head);
    let mut ureq = Request::from_parts(req_head, Full::new(req_body));
    strip_hop_by_hop(ureq.headers_mut());
    ensure_host_header(&mut ureq, &target_host, target_port, true);

    // --- forward upstream -----------------------------------------------
    let upstream_resp = match state
        .upstream
        .send(true, &target_host, target_port, ureq)
        .await
    {
        Ok(resp) => resp,
        Err(error) => {
            warn!("h3 upstream {target_host}:{target_port} failed: {error:#}");
            return respond_error(&mut stream, StatusCode::BAD_GATEWAY, "upstream failed").await;
        }
    };

    let (parts, body) = upstream_resp.into_parts();
    let mut response_head = Response::from_parts(parts, Bytes::new());
    state
        .inspectors
        .response
        .inspect_response_head(&meta, &head_snapshot, &mut response_head)
        .await;
    let body_mode =
        state
            .inspectors
            .response
            .response_body_mode(&meta, &head_snapshot, &response_head);
    let (parts, _) = response_head.into_parts();

    match body_mode {
        ResponseBodyMode::Stream => {
            send_streaming_response(&mut stream, Response::from_parts(parts, body)).await
        }
        ResponseBodyMode::Buffer => {
            let body = match Limited::new(body, MAX_BUFFERED_RESPONSE_BODY)
                .collect()
                .await
            {
                Ok(body) => body.to_bytes(),
                Err(error) => {
                    if error
                        .downcast_ref::<http_body_util::LengthLimitError>()
                        .is_some()
                    {
                        warn!(
                            authority = %meta.authority,
                            limit = MAX_BUFFERED_RESPONSE_BODY,
                            "buffered upstream h3 response exceeded safety limit"
                        );
                        return respond_error(
                            &mut stream,
                            StatusCode::BAD_GATEWAY,
                            "upstream response body too large to buffer",
                        )
                        .await;
                    }
                    return Err(eyre::eyre!("reading upstream h3 response body: {error}"));
                }
            };
            let mut buffered_resp = Response::from_parts(parts, body);
            state
                .inspectors
                .response
                .inspect_response(&meta, &head_snapshot, &mut buffered_resp)
                .await;
            send_response(&mut stream, buffered_resp).await
        }
    }
}

/// Send an upstream response over HTTP/3 without aggregating its body.
async fn send_streaming_response(
    stream: &mut H3Stream,
    resp: Response<hyper::body::Incoming>,
) -> Result<()> {
    let (mut parts, mut body) = resp.into_parts();
    strip_hop_by_hop(&mut parts.headers);

    let head = Response::from_parts(parts, ());
    stream
        .send_response(head)
        .await
        .map_err(|error| eyre::eyre!("sending h3 streaming response head: {error}"))?;

    while let Some(frame) = body.frame().await {
        let frame =
            frame.map_err(|error| eyre::eyre!("reading upstream streaming frame: {error}"))?;
        match frame.into_data() {
            Ok(data) => stream
                .send_data(data)
                .await
                .map_err(|error| eyre::eyre!("sending h3 streaming response data: {error}"))?,
            Err(frame) => {
                if let Ok(trailers) = frame.into_trailers() {
                    stream.send_trailers(trailers).await.map_err(|error| {
                        eyre::eyre!("sending h3 streaming response trailers: {error}")
                    })?;
                }
            }
        }
    }

    stream
        .finish()
        .await
        .map_err(|error| eyre::eyre!("finishing h3 streaming response: {error}"))
}

/// Send a buffered response over an HTTP/3 request stream.
async fn send_response(stream: &mut H3Stream, resp: Response<Bytes>) -> Result<()> {
    let (mut parts, body) = resp.into_parts();
    strip_hop_by_hop(&mut parts.headers);
    // HTTP/3 frames the body by stream length; drop HTTP/1-style framing hints.
    parts.headers.remove(http::header::CONTENT_LENGTH);
    parts.headers.remove(http::header::TRANSFER_ENCODING);

    let head = Response::from_parts(parts, ());
    stream
        .send_response(head)
        .await
        .map_err(|error| eyre::eyre!("sending h3 response head: {error}"))?;

    if !body.is_empty() {
        stream
            .send_data(body)
            .await
            .map_err(|error| eyre::eyre!("sending h3 response body: {error}"))?;
    }

    stream
        .finish()
        .await
        .map_err(|error| eyre::eyre!("finishing h3 stream: {error}"))
}

/// Send a minimal error response over an HTTP/3 stream.
async fn respond_error(stream: &mut H3Stream, status: StatusCode, msg: &str) -> Result<()> {
    let resp = Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Bytes::from(msg.to_owned()))
        .expect("static error response is valid");
    send_response(stream, resp).await
}
