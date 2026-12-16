//! The host seam: one HTTP hop, child processes, `PATH` lookup and jitter. Production supplies
//! the real host; tests supply a recording fake.

use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use axum::http::{HeaderMap, Method, StatusCode};
use bytes::Bytes;
use gobby_core::route_family::BoxFut;

use crate::config::AiConfigSnapshot;

pub trait AiHost: Send + Sync {
    /// Sends one request and follows no redirect.
    fn send(&self, request: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>>;

    /// Checks a named generation grant before consulting provider failure state.
    fn allows_generation(&self, _config: &AiConfigSnapshot, _endpoint: &str) -> bool {
        true
    }

    /// Sends a named endpoint generation request under the snapshot that selected it.
    fn send_generation<'a>(
        &'a self,
        _config: &'a AiConfigSnapshot,
        _endpoint: &'a str,
        _has_key: bool,
        request: HostRequest,
    ) -> BoxFut<'a, Result<HostResponse, GenerationTransportError>> {
        Box::pin(async move {
            self.send(request)
                .await
                .map_err(GenerationTransportError::Hop)
        })
    }

    fn run(
        &self,
        argv: &[&str],
        timeout: Duration,
    ) -> BoxFut<'_, Result<CommandOutput, CommandError>>;
    fn which(&self, name: &str) -> Option<PathBuf>;
    fn jitter(&self, low: f64, high: f64) -> f64;
}

/// Failure to establish generation authority or to complete an authorized exchange.
#[derive(Debug, PartialEq, Eq)]
pub enum GenerationTransportError {
    /// The selected configuration has no current authority to exchange a request.
    AuthorityRefused,
    /// An error from the HTTP transport.
    Hop(TransportError),
}

pub struct HostRequest {
    pub method: Method,
    pub url: String,
    pub headers: HeaderMap,
    pub body: Bytes,
    pub timeouts: HostTimeouts,
}

/// Prints the method, header names and the body's length only: the URL's userinfo and query,
/// header values and bodies can carry credentials.
impl fmt::Debug for HostRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostRequest")
            .field("method", &self.method)
            .field("url", &"[redacted]")
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("body_len", &self.body.len())
            .field("timeouts", &self.timeouts)
            .finish()
    }
}

pub struct HostResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Bytes,
}

/// Prints the status, header names and the body's length only: header values and bodies can
/// carry credentials.
impl fmt::Debug for HostResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HostResponse")
            .field("status", &self.status)
            .field("headers", &self.headers.keys().collect::<Vec<_>>())
            .field("body_len", &self.body.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HostTimeouts {
    pub connect: Duration,
    pub read: Duration,
}

#[derive(Debug, PartialEq, Eq)]
pub enum TransportError {
    Connect(String),
    Timeout,
    Other(String),
}

#[derive(Debug, PartialEq, Eq)]
pub struct CommandOutput {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum CommandError {
    NotFound,
    Timeout,
    Other(String),
}
