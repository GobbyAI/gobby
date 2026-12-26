//! Authority for daemon-owned named endpoint generation and summary CLI discovery.

use std::ffi::OsString;
use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{Uri, header::CONTENT_TYPE};
use gobby_ai::config::AiConfigSnapshot;
use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, GenerationTransportError, HostRequest, HostResponse,
    TransportError,
};
use gobby_core::route_family::BoxFut;
use tokio::sync::watch;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto::ring};

use super::DormantAiHost;
use super::native_host::{absolute_search_path, resolve_ai_program};
use crate::ai_transport::{
    AiHttpTransport, Destination, PeerScope, REFUSED_DESTINATION, SystemResolver,
};

// Bound buffered JSON, including provider metadata, independently of the model's token limit.
const MAX_RESPONSE_BYTES: usize = 8 * 1024 * 1024;

pub(super) type SnapshotReceiver = watch::Receiver<Option<Arc<AiConfigSnapshot>>>;

pub(super) struct GenerationHost {
    config: SnapshotReceiver,
    summary_search_path: Option<OsString>,
}

impl GenerationHost {
    pub(super) fn new(config: SnapshotReceiver) -> Self {
        Self {
            config,
            summary_search_path: None,
        }
    }

    pub(super) fn for_summary(config: SnapshotReceiver) -> Self {
        Self {
            config,
            summary_search_path: absolute_search_path(),
        }
    }
}

impl AiHost for GenerationHost {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        DormantAiHost.send(request)
    }

    fn allows_generation(&self, config: &AiConfigSnapshot, endpoint: &str) -> bool {
        active_destination(&mut self.config.clone(), config, endpoint).is_some()
    }

    fn send_generation<'a>(
        &'a self,
        config: &'a AiConfigSnapshot,
        endpoint: &'a str,
        has_key: bool,
        request: HostRequest,
    ) -> BoxFut<'a, Result<HostResponse, GenerationTransportError>> {
        Box::pin(async move {
            let refused = GenerationTransportError::AuthorityRefused;
            if has_key || request.headers.keys().any(|name| *name != CONTENT_TYPE) {
                return Err(refused);
            }
            let mut active = self.config.clone();
            let destination = active_destination(&mut active, config, endpoint)
                .ok_or(GenerationTransportError::AuthorityRefused)?;
            let tls = ClientConfig::builder_with_provider(Arc::new(ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|_| {
                    GenerationTransportError::Hop(TransportError::Other(REFUSED_DESTINATION.into()))
                })?
                .with_root_certificates(RootCertStore::empty())
                .with_no_client_auth();
            let transport = AiHttpTransport::new(
                vec![destination],
                Arc::new(SystemResolver),
                tls,
                MAX_RESPONSE_BYTES,
            );
            // A replacement or closed publisher retires the authority for this exchange.
            tokio::select! {
                biased;
                _ = active.changed() => Err(refused),
                result = transport.send(request) => result.map_err(GenerationTransportError::Hop),
            }
        })
    }

    fn run(
        &self,
        argv: &[&str],
        timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        DormantAiHost.run(argv, timeout)
    }

    fn which(&self, name: &str) -> Option<PathBuf> {
        let search_path = self.summary_search_path.as_deref()?;
        if matches!(name, "claude" | "codex") {
            resolve_ai_program(name, Some(search_path))
        } else {
            None
        }
    }

    fn jitter(&self, low: f64, high: f64) -> f64 {
        DormantAiHost.jitter(low, high)
    }
}

fn active_destination(
    active: &mut SnapshotReceiver,
    config: &AiConfigSnapshot,
    name: &str,
) -> Option<Destination> {
    if active.has_changed().is_err()
        || !active
            .borrow_and_update()
            .as_deref()
            .is_some_and(|published| std::ptr::eq(published, config))
        || config.generation_endpoint_has_credential(name)
    {
        return None;
    }
    let endpoint = config.generation_endpoints().remove(name)?;
    loopback_destination(&endpoint.api_base)
}

fn loopback_destination(base: &str) -> Option<Destination> {
    let uri: Uri = base.parse().ok()?;
    let host = uri.host()?;
    let literal = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    let ip = literal.parse::<IpAddr>().ok()?;
    if uri.scheme_str() != Some("http") || !ip.is_loopback() {
        return None;
    }
    Destination::new(base, PeerScope::Loopback)
}
