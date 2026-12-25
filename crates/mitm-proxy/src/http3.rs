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

use std::error::Error;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Buf, BufMut, Bytes, BytesMut};
use http::header::{CONTENT_LENGTH, HeaderValue, TRANSFER_ENCODING};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::error::Result;
use crate::inspect::{ConnMeta, Protocol, RequestAction, RequestBodyMode, ResponseBodyMode};
use crate::state::{
    BodyCollectError, BudgetLease, PermitBody, SharedState, collect_body_with_budget,
};
use crate::upstream::UpstreamResponseBody;
use crate::util::{
    absolute_uri, authority_display, effective_upstream_target, ensure_host_header,
    is_bodyless_status, is_content_length_preservable, snapshot_request_head, strip_hop_by_hop,
};

type BoxError = Box<dyn Error + Send + Sync>;
/// The h3 request stream type over a quinn connection, carrying `Bytes` bodies.
type H3Stream = h3::server::RequestStream<h3_quinn::BidiStream<Bytes>, Bytes>;
type H3SendStream = h3::server::RequestStream<h3_quinn::SendStream<Bytes>, Bytes>;
type SniPolicy = Arc<dyn Fn(&str) -> bool + Send + Sync>;

const MAX_BUFFERED_REQUEST_BODY: usize = 16 * 1024 * 1024;
const MAX_BUFFERED_RESPONSE_BODY: usize = 32 * 1024 * 1024;
const MAX_H3_FIELD_SECTION_SIZE: u64 = 64 * 1024;
const REQUEST_BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
const RESPONSE_BODY_READ_TIMEOUT: Duration = Duration::from_secs(60);
const STREAM_CHANNEL_CAPACITY: usize = 16;
const QUIC_MAX_CONCURRENT_BIDI_STREAMS: u32 = 128;
const QUIC_STREAM_RECEIVE_WINDOW: u32 = 4 * 1024 * 1024;
const QUIC_RECEIVE_WINDOW: u32 = 16 * 1024 * 1024;
const QUIC_MAX_INCOMING: usize = 256;

/// Adapter forwarding HTTP/3 request body chunks from a bounded mpsc channel.
struct ChannelBody {
    rx: mpsc::Receiver<std::result::Result<Bytes, BoxError>>,
}

impl Body for ChannelBody {
    type Data = Bytes;
    type Error = BoxError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<std::result::Result<Frame<Self::Data>, Self::Error>>> {
        match self.rx.poll_recv(cx) {
            Poll::Ready(Some(Ok(chunk))) => Poll::Ready(Some(Ok(Frame::data(chunk)))),
            Poll::Ready(Some(Err(err))) => Poll::Ready(Some(Err(err))),
            Poll::Ready(None) => Poll::Ready(None),
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Bind the QUIC endpoint and serve HTTP/3 until the process exits.
pub async fn serve(state: SharedState, addr: SocketAddr, policy: Option<SniPolicy>) -> Result<()> {
    let quic_crypto = quinn::crypto::rustls::QuicServerConfig::try_from(state.h3_tls.clone())
        .map_err(|error| eyre::eyre!("building QUIC server crypto: {error}"))?;
    let mut server_config = quinn::ServerConfig::with_crypto(Arc::new(quic_crypto));
    let mut transport = quinn::TransportConfig::default();
    transport.max_concurrent_bidi_streams(quinn::VarInt::from_u32(
        QUIC_MAX_CONCURRENT_BIDI_STREAMS,
    ));
    transport.stream_receive_window(quinn::VarInt::from_u32(QUIC_STREAM_RECEIVE_WINDOW));
    transport.receive_window(quinn::VarInt::from_u32(QUIC_RECEIVE_WINDOW));
    server_config.transport_config(Arc::new(transport));
    server_config.max_incoming(QUIC_MAX_INCOMING);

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
        .max_field_section_size(MAX_H3_FIELD_SECTION_SIZE)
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
        return respond_error_static(&mut stream, StatusCode::BAD_REQUEST, "missing :authority")
            .await;
    };
    let port = parts.uri.port_u16().unwrap_or(443);
    if policy.as_ref().is_some_and(|policy| !policy(&host)) {
        return respond_error_static(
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
    let orig_scheme = abs_uri.scheme().cloned();
    let orig_authority = abs_uri.authority().cloned();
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
        RequestAction::Respond(resp) => return send_response(&mut stream, resp, false).await,
    }

    let body_mode = state
        .inspectors
        .request
        .request_body_mode(&meta, &request_head);

    let (send_stream, upstream_resp, head_snapshot) = match body_mode {
        RequestBodyMode::Stream => {
            let (send_stream, mut recv_stream) = stream.split();
            let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
            tokio::spawn(async move {
                loop {
                    let received = tokio::select! {
                        _ = tx.closed() => break,
                        result = recv_stream.recv_data() => result,
                    };
                    match received {
                        Ok(Some(mut chunk)) => {
                            let bytes = chunk.copy_to_bytes(chunk.remaining());
                            if tx.send(Ok(bytes)).await.is_err() {
                                break;
                            }
                        }
                        Ok(None) => break,
                        Err(error) => {
                            let _ = tx.send(Err(Box::new(error) as BoxError)).await;
                            break;
                        }
                    }
                }
            });

            let (req_head, _) = request_head.into_parts();
            let (target_secure, target_host, target_port) =
                if req_head.uri.scheme() == orig_scheme.as_ref()
                    && req_head.uri.authority() == orig_authority.as_ref()
                {
                    (true, host, port)
                } else {
                    effective_upstream_target(&req_head.uri, true, &host, port)
                };
            let head_snapshot = snapshot_request_head(&req_head);
            let mut ureq = Request::from_parts(req_head, ChannelBody { rx });
            strip_hop_by_hop(ureq.headers_mut());
            ensure_host_header(&mut ureq, &target_host, target_port, target_secure);

            let upstream_resp = match state
                .upstream
                .send(target_secure, &target_host, target_port, ureq)
                .await
            {
                Ok(resp) => resp,
                Err(error) => {
                    warn!("h3 upstream {target_host}:{target_port} failed: {error:#}");
                    let mut send_stream = send_stream;
                    return respond_error_on_send(
                        &mut send_stream,
                        StatusCode::BAD_GATEWAY,
                        Bytes::from_static(b"upstream failed"),
                    )
                    .await;
                }
            };
            (send_stream, upstream_resp, head_snapshot)
        }
        RequestBodyMode::Buffer => {
            let mut lease = BudgetLease::new(state.body_budget.clone());
            let mut body = BytesMut::new();
            let read_result = tokio::time::timeout(REQUEST_BODY_READ_TIMEOUT, async {
                while let Some(mut chunk) = stream
                    .recv_data()
                    .await
                    .map_err(|error| BodyCollectError::Read(error.to_string()))?
                {
                    let new_len = body.len().saturating_add(chunk.remaining());
                    if new_len > MAX_BUFFERED_REQUEST_BODY {
                        return Err(BodyCollectError::TooLarge);
                    }
                    lease.reserve_for(new_len).await?;
                    body.put(&mut chunk);
                }
                Ok::<(), BodyCollectError>(())
            })
            .await;

            match read_result {
                Ok(Ok(())) => {}
                Ok(Err(BodyCollectError::TooLarge)) => {
                    return respond_error_static(
                        &mut stream,
                        StatusCode::PAYLOAD_TOO_LARGE,
                        "request body too large",
                    )
                    .await;
                }
                Ok(Err(BodyCollectError::BudgetExhausted)) => {
                    return respond_error_static(
                        &mut stream,
                        StatusCode::SERVICE_UNAVAILABLE,
                        "proxy memory budget exhausted",
                    )
                    .await;
                }
                Ok(Err(BodyCollectError::Read(error))) => {
                    return Err(eyre::eyre!("reading h3 request body: {error}"));
                }
                Ok(Err(BodyCollectError::Timeout)) | Err(_) => {
                    return respond_error_static(
                        &mut stream,
                        StatusCode::REQUEST_TIMEOUT,
                        "request body read timed out",
                    )
                    .await;
                }
            }

            let req_permit = lease.into_permit();
            let (req_head, _) = request_head.into_parts();
            let mut buffered = Request::from_parts(req_head, body.freeze());

            match state
                .inspectors
                .request
                .inspect_request(&meta, &mut buffered)
                .await
            {
                RequestAction::Continue => {}
                RequestAction::Respond(resp) => {
                    drop(req_permit);
                    return send_response(&mut stream, resp, false).await;
                }
            }

            let (req_head, req_body) = buffered.into_parts();
            let (target_secure, target_host, target_port) =
                if req_head.uri.scheme() == orig_scheme.as_ref()
                    && req_head.uri.authority() == orig_authority.as_ref()
                {
                    (true, host, port)
                } else {
                    effective_upstream_target(&req_head.uri, true, &host, port)
                };
            let head_snapshot = snapshot_request_head(&req_head);
            let mut ureq = Request::from_parts(req_head, PermitBody::new(Full::new(req_body), req_permit));
            strip_hop_by_hop(ureq.headers_mut());
            // Remove stale Content-Length after buffered inspection so hyper sets exact length.
            ureq.headers_mut().remove(CONTENT_LENGTH);
            ensure_host_header(&mut ureq, &target_host, target_port, target_secure);

            let upstream_resp = match state
                .upstream
                .send(target_secure, &target_host, target_port, ureq)
                .await
            {
                Ok(resp) => resp,
                Err(error) => {
                    warn!("h3 upstream {target_host}:{target_port} failed: {error:#}");
                    return respond_error_static(
                        &mut stream,
                        StatusCode::BAD_GATEWAY,
                        "upstream failed",
                    )
                    .await;
                }
            };
            let (send_stream, _) = stream.split();
            (send_stream, upstream_resp, head_snapshot)
        }
    };

    let mut send_stream = send_stream;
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
            send_streaming_response(&mut send_stream, Response::from_parts(parts, body)).await
        }
        ResponseBodyMode::Buffer => {
            let (body, resp_permit) = match collect_body_with_budget(
                body,
                MAX_BUFFERED_RESPONSE_BODY,
                state.body_budget.clone(),
                RESPONSE_BODY_READ_TIMEOUT,
            )
            .await
            {
                Ok(pair) => pair,
                Err(BodyCollectError::TooLarge) => {
                    warn!(
                        authority = %meta.authority,
                        limit = MAX_BUFFERED_RESPONSE_BODY,
                        "buffered upstream h3 response exceeded safety limit"
                    );
                    return respond_error_on_send(
                        &mut send_stream,
                        StatusCode::BAD_GATEWAY,
                        Bytes::from_static(b"upstream response body too large to buffer"),
                    )
                    .await;
                }
                Err(BodyCollectError::BudgetExhausted) => {
                    return respond_error_on_send(
                        &mut send_stream,
                        StatusCode::SERVICE_UNAVAILABLE,
                        Bytes::from_static(b"proxy memory budget exhausted"),
                    )
                    .await;
                }
                Err(BodyCollectError::Timeout) => {
                    return respond_error_on_send(
                        &mut send_stream,
                        StatusCode::GATEWAY_TIMEOUT,
                        Bytes::from_static(b"upstream response body timed out"),
                    )
                    .await;
                }
                Err(BodyCollectError::Read(error)) => {
                    return Err(eyre::eyre!("reading upstream h3 response body: {error}"));
                }
            };
            let original_body_len = body.len();
            let original_content_length = parts.headers.get(CONTENT_LENGTH).cloned();
            let mut buffered_resp = Response::from_parts(parts, body);
            state
                .inspectors
                .response
                .inspect_response(&meta, &head_snapshot, &mut buffered_resp)
                .await;
            let preserve_content_length =
                is_content_length_preservable(&head_snapshot.method, buffered_resp.status())
                    && buffered_resp.body().len() == original_body_len
                    && buffered_resp.headers().get(CONTENT_LENGTH)
                        == original_content_length.as_ref();
            let result = send_response_on_send(
                &mut send_stream,
                buffered_resp,
                preserve_content_length,
            )
            .await;
            drop(resp_permit);
            result
        }
    }
}

/// Send an upstream response over HTTP/3 without aggregating its body.
async fn send_streaming_response(
    stream: &mut H3SendStream,
    resp: Response<UpstreamResponseBody>,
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

fn prepare_buffered_h3_headers(
    headers: &mut http::HeaderMap,
    status: StatusCode,
    body_len: usize,
    preserve_content_length: bool,
) {
    strip_hop_by_hop(headers);
    headers.remove(TRANSFER_ENCODING);
    if preserve_content_length {
        return;
    }
    if is_bodyless_status(status) {
        headers.remove(CONTENT_LENGTH);
    } else if let Ok(value) = HeaderValue::from_str(&body_len.to_string()) {
        headers.insert(CONTENT_LENGTH, value);
    }
}

/// Send a buffered response over an unsplit HTTP/3 request stream.
async fn send_response(
    stream: &mut H3Stream,
    resp: Response<Bytes>,
    preserve_content_length: bool,
) -> Result<()> {
    let (mut parts, body) = resp.into_parts();
    prepare_buffered_h3_headers(
        &mut parts.headers,
        parts.status,
        body.len(),
        preserve_content_length,
    );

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

/// Send a buffered response over a split HTTP/3 send stream.
async fn send_response_on_send(
    stream: &mut H3SendStream,
    resp: Response<Bytes>,
    preserve_content_length: bool,
) -> Result<()> {
    let (mut parts, body) = resp.into_parts();
    prepare_buffered_h3_headers(
        &mut parts.headers,
        parts.status,
        body.len(),
        preserve_content_length,
    );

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

/// Send a minimal static error response over an HTTP/3 stream without allocating.
async fn respond_error_static(
    stream: &mut H3Stream,
    status: StatusCode,
    msg: &'static str,
) -> Result<()> {
    let resp = Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Bytes::from_static(msg.as_bytes()))
        .expect("static error response is valid");
    send_response(stream, resp, false).await
}

async fn respond_error_on_send(
    stream: &mut H3SendStream,
    status: StatusCode,
    body: Bytes,
) -> Result<()> {
    let resp = Response::builder()
        .status(status)
        .header(http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(body)
        .expect("static error response is valid");
    send_response_on_send(stream, resp, false).await
}
