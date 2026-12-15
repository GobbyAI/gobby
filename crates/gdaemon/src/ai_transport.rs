//! Behavior-free adapter shape for the tests-first slice.

use std::io;
use std::net::SocketAddr;
use std::sync::Arc;

use gobby_ai::host::{HostRequest, HostResponse, TransportError};
use gobby_core::route_family::BoxFut;
use tokio_rustls::rustls::ClientConfig;

#[derive(Clone, Copy)]
pub enum PeerScope {
    Loopback,
    Public,
}

pub struct Destination;

impl Destination {
    pub fn new(_base: &str, _peers: PeerScope) -> Option<Self> {
        Some(Self)
    }
}

pub trait Resolve: Send + Sync {
    fn resolve<'a>(&'a self, host: &'a str, port: u16) -> BoxFut<'a, io::Result<Vec<SocketAddr>>>;
}

pub struct AiHttpTransport;

impl AiHttpTransport {
    pub fn new(
        _destinations: Vec<Destination>,
        _resolver: Arc<dyn Resolve>,
        _tls: ClientConfig,
        _max_body: usize,
    ) -> Self {
        let _resolve = <dyn Resolve as Resolve>::resolve;
        Self
    }

    pub fn send(&self, _request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(async { Err(TransportError::Other("AI HTTP transport is dormant".into())) })
    }

    pub fn close(&self) {}
}
