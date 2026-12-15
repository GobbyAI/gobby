//! The probe's status boundary and vLLM catalog selection. There is no public health-row seam
//! for the composed probe, so these run the private probe over a synthetic host directly.

use std::hash::RandomState;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode, header};
use bytes::Bytes;
use gobby_core::route_family::BoxFut;
use gobby_runtime::config::ActiveState;
use gobby_runtime::secrets::SecretError;
use serde_json::{Value, json};
use tokio::sync::watch;

use super::{probe, project};
use crate::AiState;
use crate::config::{AiConfigSnapshot, SecretSource};
use crate::host::{AiHost, CommandError, CommandOutput, HostRequest, HostResponse, TransportError};
use crate::providers::endpoint_health::{ProbeOutcome, ProbeRefusal};

const MODEL: &str = "synthetic-model";
const OTHER: &str = "synthetic-other";
const OPENAI: &str = "openai-compatible";
const VLLM: &str = "vllm";
const AUTO: &str = "auto";

/// Answers every request with `status` and a valid catalog naming `catalog`.
struct Host {
    status: StatusCode,
    catalog: &'static [&'static str],
}

impl AiHost for Host {
    fn send(&self, _: HostRequest) -> BoxFut<'_, Result<HostResponse, TransportError>> {
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, "application/json".parse().unwrap());
        headers.insert(header::LOCATION, "/elsewhere".parse().unwrap());
        let data: Vec<Value> = self.catalog.iter().map(|id| json!({"id": id})).collect();
        let response = HostResponse {
            status: self.status,
            headers,
            body: Bytes::from(json!({"data": data}).to_string()),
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

/// Probe the one synthetic endpoint, configured with `protocol` and `model`, through a host
/// that answers `status` with `catalog`.
async fn probed(
    protocol: &str,
    model: &str,
    status: StatusCode,
    catalog: &'static [&'static str],
) -> Option<ProbeOutcome> {
    let document = serde_json::from_value(json!({
        "active_values": {
            "ai.embeddings.model": "synthetic-embed", "ai.embeddings.dim": 2,
            "ai.generation.endpoints.synthetic.protocol": protocol,
            "ai.generation.endpoints.synthetic.api_base": "http://127.0.0.1:9/v1",
            "ai.generation.endpoints.synthetic.model": model,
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
    let host = Host { status, catalog };
    let state = AiState::new(config, Arc::new(NoSecrets), Arc::new(host));
    probe(&state, &keys, target).await
}

/// The served model and catalog size of a healthy outcome.
fn healthy(outcome: Option<ProbeOutcome>) -> Option<(String, usize)> {
    match outcome? {
        ProbeOutcome::Healthy(success) => Some((success.served_model, success.model_count)),
        ProbeOutcome::Refused(_) => None,
    }
}

/// The refusal of a refused outcome.
fn refusal(outcome: Option<ProbeOutcome>) -> Option<ProbeRefusal> {
    match outcome? {
        ProbeOutcome::Refused(refusal) => Some(refusal),
        ProbeOutcome::Healthy(_) => None,
    }
}

#[tokio::test]
async fn a_redirect_with_a_valid_catalog_is_not_healthy() {
    let outcome = probed(OPENAI, MODEL, StatusCode::FOUND, &[MODEL]).await;
    assert!(outcome.is_none(), "a redirect yields no result");
}

#[tokio::test]
async fn a_success_with_a_valid_catalog_is_healthy() {
    let outcome = probed(OPENAI, MODEL, StatusCode::OK, &[MODEL]).await;
    assert_eq!(healthy(outcome), Some((MODEL.to_owned(), 1)));
}

#[tokio::test]
async fn vllm_auto_with_an_empty_catalog_is_refused() {
    let outcome = probed(VLLM, AUTO, StatusCode::OK, &[]).await;
    assert!(
        matches!(refusal(outcome), Some(ProbeRefusal::VllmAutoSelection)),
        "auto selection needs exactly one served model"
    );
}

#[tokio::test]
async fn vllm_auto_with_several_served_models_is_refused() {
    let outcome = probed(VLLM, AUTO, StatusCode::OK, &[MODEL, OTHER]).await;
    assert!(
        matches!(refusal(outcome), Some(ProbeRefusal::VllmAutoSelection)),
        "auto selection needs exactly one served model"
    );
}

#[tokio::test]
async fn vllm_explicit_model_absent_from_the_catalog_is_refused() {
    let outcome = probed(VLLM, MODEL, StatusCode::OK, &[OTHER]).await;
    assert!(
        matches!(refusal(outcome), Some(ProbeRefusal::VllmModelNotServed)),
        "an explicit model must be served"
    );
}

#[tokio::test]
async fn vllm_auto_with_one_served_model_selects_it() {
    let outcome = probed(VLLM, AUTO, StatusCode::OK, &[OTHER]).await;
    assert_eq!(healthy(outcome), Some((OTHER.to_owned(), 1)));
}

#[tokio::test]
async fn vllm_explicit_model_in_the_catalog_is_healthy() {
    let outcome = probed(VLLM, MODEL, StatusCode::OK, &[OTHER, MODEL]).await;
    assert_eq!(healthy(outcome), Some((MODEL.to_owned(), 2)));
}
