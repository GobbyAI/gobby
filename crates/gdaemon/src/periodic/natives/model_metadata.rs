//! R4 owns the three model metadata slots as one refresh.

use std::future::Future;
use std::io;
use std::sync::Arc;

use gobby_ai::providers::capabilities::coverage::CoverageAudit;
use gobby_ai::providers::model_metadata::{REGISTRY_URL, refresh_model_metadata_with};
use gobby_core::periodic::{NativeContext, NativeFuture, NativeOutcome, NativeStep, NativeStop};
use gobby_core::postgres_pool::{FenceCapture, Pool};
use hyper_rustls::ConfigBuilderExt;
use tokio_rustls::rustls::{ClientConfig, crypto::ring};

use crate::ai_transport::{AiHttpTransport, Destination, PeerScope, SystemResolver};

pub(super) const GROUP: &str = "model-metadata-refresh";
pub(super) const FETCH: &str = "fetch-models";
pub(super) const REPLACE: &str = "replace-model-metadata";
pub(super) const AUDIT: &str = "coverage-audit";
pub(super) const CUT: &str = "CP-WAVE1-CUT";
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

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
    let capture = pool
        .capture_fence_for(fence)
        .ok_or_else(|| unavailable("serve pool fence"))?;
    let auditor = family
        .extension::<Arc<dyn CoverageAudit>>()
        .ok_or_else(|| unavailable("coverage auditor"))?;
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
    Ok(Arc::new(Refresh {
        pool,
        capture,
        auditor: Arc::clone(auditor.as_ref()),
        transport: Arc::new(transport),
    }))
}

fn unavailable(component: &str) -> io::Error {
    io::Error::other(format!("model metadata refresh requires {component}"))
}

struct Refresh {
    pool: Arc<Pool>,
    capture: FenceCapture,
    auditor: Arc<dyn CoverageAudit>,
    transport: Arc<AiHttpTransport>,
}

impl NativeStep for Refresh {
    fn run(&self, stop: NativeStop) -> NativeFuture {
        let pool = Arc::clone(&self.pool);
        let capture = self.capture.clone();
        let auditor = Arc::clone(&self.auditor);
        let transport = Arc::clone(&self.transport);
        Box::pin(async move {
            run_refresh(
                stop,
                capture.scope(refresh_model_metadata_with(
                    &pool,
                    async |request| transport.send(request).await,
                    Some(auditor.as_ref()),
                )),
            )
            .await
        })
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
mod tests {
    use std::future::pending;

    use tokio::sync::watch;

    use super::*;

    #[tokio::test]
    async fn stopping_a_refresh_does_not_report_completion() {
        let (stop, receiver) = watch::channel(false);
        let result = run_refresh(NativeStop(receiver.clone()), async {
            stop.send(true).unwrap();
            pending().await
        })
        .await;
        assert!(!result.ok);
        assert_eq!(result.count, None);

        let completion = Completion.run(NativeStop(receiver)).await;
        assert!(!completion.ok);
        assert_eq!(completion.count, None);
    }
}
