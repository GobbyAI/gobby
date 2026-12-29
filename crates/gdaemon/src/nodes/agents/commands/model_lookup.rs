//! The loaded model of a model server on this machine, for a spawn whose model is `auto`.

use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use gobby_ai::host::{
    AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError,
};
use gobby_ai::llm::endpoint_prepare::{ModelLookup, loaded_model};
use gobby_core::bootstrap::is_loopback_host;
use gobby_core::route_family::BoxFut;
use reqwest::{Client, Url, redirect};

/// A list of models is far smaller.
const BODY_LIMIT: usize = 8 * 1024 * 1024;

/// Whether the server of `lookup` is on this machine. Nothing is asked before this holds.
pub(super) fn is_here(lookup: &ModelLookup) -> bool {
    Url::parse(&lookup.api_base).is_ok_and(|address| {
        matches!(address.scheme(), "http" | "https")
            && address.username().is_empty()
            && address.password().is_none()
            && address.host_str().is_some_and(is_loopback_host)
    })
}

/// The loaded model's checked name. An error is a fixed text.
pub(super) async fn find(lookup: &ModelLookup) -> Result<String, &'static str> {
    loaded_model(&ThisMachine, lookup).await
}

/// Reaches the loopback addresses of this machine directly.
struct ThisMachine;

impl AiHost for ThisMachine {
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        Box::pin(exchange(request))
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        Box::pin(async { Err(CommandError::NotFound) })
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

/// The error's own text holds the address, so it is left out.
fn failure(error: reqwest::Error) -> TransportError {
    if error.is_timeout() {
        TransportError::Timeout
    } else if error.is_connect() {
        TransportError::Connect("the model server did not answer".into())
    } else {
        TransportError::Other("the exchange with the model server failed".into())
    }
}

async fn exchange(request: HostRequest) -> Result<HostResponse, TransportError> {
    // Port 0 stands for the address's own port.
    let loopback = [
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
        SocketAddr::from((Ipv6Addr::LOCALHOST, 0)),
    ];
    let client = Client::builder()
        .no_proxy()
        .redirect(redirect::Policy::none())
        .resolve_to_addrs("localhost", &loopback)
        .connect_timeout(request.timeouts.connect)
        .read_timeout(request.timeouts.read)
        .build()
        .map_err(failure)?;
    let mut response = client
        .request(request.method, request.url)
        .headers(request.headers)
        .body(request.body)
        .send()
        .await
        .map_err(failure)?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(failure)? {
        if body.len() + chunk.len() > BODY_LIMIT {
            return Err(TransportError::Other("the answer is too long".into()));
        }
        body.extend_from_slice(&chunk);
    }
    Ok(HostResponse {
        status: response.status(),
        headers: response.headers().clone(),
        body: body.into(),
    })
}
