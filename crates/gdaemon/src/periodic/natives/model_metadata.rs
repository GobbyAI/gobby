//! R4 owns the three model metadata slots as one refresh.

use std::future::Future;
use std::io;
use std::sync::Arc;

use gobby_ai::host::{HostRequest, HostResponse, TransportError};
use gobby_ai::providers::capabilities::coverage::CoverageAudit;
use gobby_ai::providers::model_metadata::{REGISTRY_URL, refresh_model_metadata_with};
use gobby_core::periodic::{NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};
use gobby_core::postgres_pool::Pool;
use gobby_core::write_fence::WriteFence;
use hyper_rustls::ConfigBuilderExt;
use tokio_rustls::rustls::{ClientConfig, crypto::ring};

use crate::ai_transport::{AiHttpTransport, Destination, PeerScope, SystemResolver};

pub(super) const GROUP: &str = "model-metadata-refresh";
pub(super) const FETCH: &str = "fetch-models";
pub(super) const REPLACE: &str = "replace-model-metadata";
pub(super) const AUDIT: &str = "coverage-audit";
pub(super) const CUT: &str = "CP-WAVE1-CUT";
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;
const LEASE_LOST: &str = "model metadata lease was lost";

pub(super) fn cut_active(id: &str, _context: &NativeContext<'_>) -> bool {
    id == CUT
}

pub(super) fn refresh(context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    let fence = context.fence.ok_or_else(|| unavailable("lease fence"))?;
    let family = context
        .family
        .ok_or_else(|| unavailable("family context"))?;
    let pool = family
        .serve_pool()
        .ok_or_else(|| unavailable("serve pool"))?;
    let auditor = family
        .extension::<Arc<dyn CoverageAudit>>()
        .ok_or_else(|| unavailable("coverage auditor"))?;
    Ok(Arc::new(bind(pool, fence, Arc::clone(auditor.as_ref()))?))
}

fn bind(
    pool: Arc<Pool>,
    fence: &WriteFence,
    auditor: Arc<dyn CoverageAudit>,
) -> io::Result<Refresh> {
    if pool.capture_fence_for(fence).is_none() {
        return Err(unavailable("serve pool fence"));
    }
    let destination = Destination::new(REGISTRY_URL, PeerScope::Public)
        .ok_or_else(|| unavailable("public registry destination"))?;
    let tls = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| unavailable("registry TLS configuration"))?
        .with_webpki_roots()
        .with_no_client_auth();
    let transport = AiHttpTransport::new(
        vec![destination],
        Arc::new(SystemResolver),
        tls,
        MAX_RESPONSE_BYTES,
    );
    Ok(Refresh {
        pool,
        fence: fence.clone(),
        auditor,
        transport: Arc::new(transport),
    })
}

fn unavailable(component: &str) -> io::Error {
    io::Error::other(format!("model metadata refresh requires {component}"))
}

#[derive(Clone)]
struct Refresh {
    pool: Arc<Pool>,
    /// The lease the step was built under. Each run is admitted under it anew, so one that
    /// starts after the pool was revoked or rebound sends and writes nothing.
    fence: WriteFence,
    auditor: Arc<dyn CoverageAudit>,
    transport: Arc<AiHttpTransport>,
}

impl Refresh {
    async fn attempt(
        self,
        stop: NativeStop,
        send: impl AsyncFnOnce(HostRequest) -> Result<HostResponse, TransportError>,
    ) -> NativeOutcome {
        let Some(capture) = self.pool.capture_fence_for(&self.fence) else {
            return outcome(Some(LEASE_LOST));
        };
        let refreshed = run_refresh(
            stop,
            capture.clone().scope(refresh_model_metadata_with(
                &self.pool,
                send,
                Some(self.auditor.as_ref()),
            )),
        )
        .await;
        if capture.refused() {
            outcome(Some(LEASE_LOST))
        } else {
            refreshed
        }
    }
}

impl NativeStep for Refresh {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let transport = Arc::clone(&self.transport);
        Box::pin(
            self.clone()
                .attempt(stop, async move |request| transport.send(request).await),
        )
    }
}

async fn run_refresh(mut stop: NativeStop, attempt: impl Future<Output = bool>) -> NativeOutcome {
    tokio::select! {
        biased;
        () = stop.stopped() => outcome(Some("model metadata refresh stopped")),
        published = attempt => outcome((!published).then_some("model metadata was not published")),
    }
}

/// The first slot publishes and audits in one attempt. The remaining slots carry no effect.
/// R4 skips them when the first slot fails within the worker row's shared error scope.
pub(super) fn completion(_context: &NativeContext<'_>) -> io::Result<Arc<dyn NativeStep>> {
    Ok(Arc::new(Completion))
}

struct Completion;

impl NativeStep for Completion {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        Box::pin(
            async move { outcome((*stop.0.borrow()).then_some("model metadata refresh stopped")) },
        )
    }
}

fn outcome(error: Option<&str>) -> NativeOutcome {
    NativeOutcome {
        ok: error.is_none(),
        error: error.map(str::to_owned),
        next_delay: None,
        count: None,
    }
}

#[cfg(test)]
mod tests;
