//! Shared, immutable-after-startup state handed to every connection task.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use http_body_util::BodyExt;
use hyper::body::{Body, Frame, SizeHint};
use rustls::ServerConfig;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, watch};

use crate::InterceptDecider;
use crate::cert_resolver::DynamicCertResolver;
use crate::config::ProxyConfig;
use crate::inspect::Inspectors;
use crate::upstream::Upstream;

/// Global in-flight buffered body budget (128 MiB at 1 permit per KiB).
pub(crate) const GLOBAL_BODY_BUDGET_KIB: usize = 128 * 1024;
const BUDGET_ACQUIRE_TIMEOUT: Duration = Duration::from_millis(250);

/// Create the shared global memory budget semaphore for buffered bodies.
pub(crate) fn new_body_budget() -> Arc<Semaphore> {
    Arc::new(Semaphore::new(GLOBAL_BODY_BUDGET_KIB))
}

/// Incremental semaphore lease tracking KiB permits for one buffered body.
pub(crate) struct BudgetLease {
    budget: Arc<Semaphore>,
    acquired_kib: usize,
    permit: Option<OwnedSemaphorePermit>,
}

impl BudgetLease {
    pub(crate) fn new(budget: Arc<Semaphore>) -> Self {
        Self {
            budget,
            acquired_kib: 0,
            permit: None,
        }
    }

    pub(crate) async fn reserve_for(&mut self, total_bytes: usize) -> Result<(), BodyCollectError> {
        let needed_kib = total_bytes.div_ceil(1024);
        let delta = needed_kib.saturating_sub(self.acquired_kib);
        if delta == 0 {
            return Ok(());
        }
        let permit_count = u32::try_from(delta).map_err(|_| BodyCollectError::BudgetExhausted)?;
        let acquired = tokio::time::timeout(
            BUDGET_ACQUIRE_TIMEOUT,
            self.budget.clone().acquire_many_owned(permit_count),
        )
        .await
        .map_err(|_| BodyCollectError::BudgetExhausted)?
        .map_err(|_| BodyCollectError::BudgetExhausted)?;
        match self.permit.as_mut() {
            Some(existing) => existing.merge(acquired),
            None => self.permit = Some(acquired),
        }
        self.acquired_kib = needed_kib;
        Ok(())
    }

    pub(crate) fn into_permit(self) -> Option<OwnedSemaphorePermit> {
        self.permit
    }
}

/// Failure modes while collecting a bounded, budgeted body.
pub(crate) enum BodyCollectError {
    TooLarge,
    Timeout,
    BudgetExhausted,
    Read(String),
}

/// Collect an HTTP body up to `max_bytes`, acquiring global memory permits
/// incrementally as bytes arrive and enforcing a total read `timeout`.
pub(crate) async fn collect_body_with_budget<B>(
    mut body: B,
    max_bytes: usize,
    budget: Arc<Semaphore>,
    timeout: Duration,
) -> Result<(Bytes, Option<OwnedSemaphorePermit>), BodyCollectError>
where
    B: Body<Data = Bytes> + Unpin,
    B::Error: std::fmt::Display,
{
    let mut lease = BudgetLease::new(budget);
    let mut collected = BytesMut::new();
    let result = tokio::time::timeout(timeout, async {
        while let Some(frame_result) = body.frame().await {
            let frame = frame_result.map_err(|err| BodyCollectError::Read(err.to_string()))?;
            if let Ok(data) = frame.into_data() {
                let new_len = collected.len().saturating_add(data.len());
                if new_len > max_bytes {
                    return Err(BodyCollectError::TooLarge);
                }
                lease.reserve_for(new_len).await?;
                collected.extend_from_slice(&data);
            }
        }
        Ok(())
    })
    .await;

    match result {
        Ok(Ok(())) => Ok((collected.freeze(), lease.into_permit())),
        Ok(Err(err)) => Err(err),
        Err(_) => Err(BodyCollectError::Timeout),
    }
}

/// Body wrapper that holds a global memory permit until the body finishes or is
/// dropped, keeping buffered-body accounting accurate across async writes.
pub(crate) struct PermitBody<B> {
    inner: B,
    _permit: Option<OwnedSemaphorePermit>,
}

impl<B> PermitBody<B> {
    pub(crate) fn new(inner: B, permit: Option<OwnedSemaphorePermit>) -> Self {
        Self {
            inner,
            _permit: permit,
        }
    }
}

impl<B: Body + Unpin> Body for PermitBody<B> {
    type Data = B::Data;
    type Error = B::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        Pin::new(&mut self.inner).poll_frame(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}

/// Everything a connection handler needs. Cheap to clone (all `Arc`s).
pub struct ProxyState {
    /// TLS config for MITM'ing TCP connections (advertises h2 + http/1.1).
    pub server_tls: Arc<ServerConfig>,
    /// Shared leaf-certificate factory used by per-CONNECT resolvers.
    pub cert_resolver: Arc<DynamicCertResolver>,
    /// TLS config for the QUIC/HTTP/3 listener (advertises h3).
    #[cfg(feature = "http3")]
    pub h3_tls: Arc<ServerConfig>,
    /// Upstream forwarding client.
    pub upstream: Upstream,
    /// Request/response inspection hooks.
    pub inspectors: Inspectors,
    /// Decides which `CONNECT` tunnels get TLS-terminated. Tunnels the decider
    /// rejects are relayed byte-for-byte without touching TLS.
    pub intercept_decider: Arc<dyn InterceptDecider>,
    /// Optional watch channel that wakes tunnel termination checks immediately
    /// when policy changes while still falling back to periodic safety checks.
    pub policy_change_rx: Option<watch::Receiver<u64>>,
    /// Global permit budget (1 permit per KiB) for concurrent buffered bodies.
    pub body_budget: Arc<Semaphore>,
    /// Effective configuration.
    pub config: Arc<ProxyConfig>,
}

/// Reference-counted handle to [`ProxyState`].
pub type SharedState = Arc<ProxyState>;
