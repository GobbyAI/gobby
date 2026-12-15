//! The probe's status boundary: only a success status reports a catalog. There is no public
//! health-row seam, so these run the private probe over a synthetic host directly.

use std::hash::RandomState;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, header};
use bytes::Bytes;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::json;
use tokio::sync::watch;

use super::{probe, project};
use crate::AiState;
use crate::config::{AiConfigSnapshot, SecretSource};
use crate::host::{AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError};

const MODEL: &str = "synthetic-model";

/// Answers every request with `status` and a valid catalog naming `MODEL`.
struct Host {
    status: StatusCode,
}

impl AiHost for Host {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        headers.insert(header::LOCATION, "/elsewhere".parse().unwrap());
        let response = HostResponse {
            status: self.status,
            headers,
            body: Bytes::from(json!({"data": [{"id": MODEL}]}).to_string()),
        };
        Box::pin(async move { Ok(response) })
    }

    fn run(&self, _: &[&str], _: Duration) -> BoxFut<'_, Result<CommandOutput, CommandError>> {
        panic!("the probe runs no command")
    }

    fn which(&self, _: &str) -> Option<PathBuf> {
        None
    }

    fn jitter(&self, low: f64, _: f64) -> f64 {
        low
    }
}

/// The endpoint is keyless, so no secret is read.
struct NoSecrets;

impl SecretSource for NoSecrets {
    fn open_sealed<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> BoxFut<'a, Result<Vec<u8>, SecretError>> {
        panic!("a keyless endpoint opens no binding")
    }

    fn secret<'a>(&'a self, _: &'a str) -> BoxFut<'a, Result<Option<String>, SecretError>> {
        panic!("a keyless endpoint reads no named secret")
    }
}

/// Probe the one synthetic endpoint through a host that answers `status`.
async fn probed(status: StatusCode) -> Option<usize> {
    let document = serde_json::from_value(json!({
        "active_values": {
            "ai.embeddings.model": "synthetic-embed", "ai.embeddings.dim": 2,
            "ai.generation.endpoints.synthetic.protocol": "openai-compatible",
            "ai.generation.endpoints.synthetic.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.synthetic.model": MODEL,
        },
        "active_bindings": {}, "desired_values": {}, "desired_bindings": {},
        "desired_overrides": {}, "pending_restart_keys": [], "failed_live_keys": {},
    }))
    .expect("synthetic active state document");
    let snapshot = AiConfigSnapshot::from_active(
        ActiveState {
            revision: 1,
            document,
        },
        "probe",
    )
    .expect("valid synthetic configuration");
    let keys = RandomState::new();
    let target = project(&snapshot, &keys)
        .into_iter()
        .next()
        .expect("the synthetic endpoint");
    let (_publisher, config) = watch::channel(Some(Arc::new(snapshot)));
    let state = AiState::new(config, Arc::new(NoSecrets), Arc::new(Host { status }));
    probe(&state, &keys, target)
        .await
        .map(|success| success.model_count)
}

#[tokio::test]
async fn a_redirect_with_a_valid_catalog_is_not_healthy() {
    assert_eq!(probed(StatusCode::FOUND).await, None);
}

#[tokio::test]
async fn a_success_with_a_valid_catalog_is_healthy() {
    assert_eq!(probed(StatusCode::OK).await, Some(1));
}
