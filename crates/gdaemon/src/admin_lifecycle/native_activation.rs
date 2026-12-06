//! The signed managed activation, verified natively (R24; rulings 4fb7f84b, 1a8e0ce8 and
//! 105a24b3). While the runtime-signed family owns the signed-request store, a signed restart is
//! proved here, its nonce spent once, and only then is its capability decided through the narrow
//! [`ActivationCapabilityPort`]. While it does not, and for every bearer request, the worker's
//! `admit_managed_activation` decides unchanged.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use bytes::Bytes;
use futures_util::future::BoxFuture;
use gobby_core::admission::AgentClaims;
use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_runtime::signed::{self, SignedRequest, SignedRequests, SignedVerdict};
use serde_json::json;

use super::RESTART_PATH;
use super::ports::{
    ActivationCapabilityPort, CapabilityDecision, ManagedActivationPort, ManagedRequest,
    ManagedVerdict, PortUnavailable, SignedHeaders, VerifiedActivation,
};
use crate::front_door::admission::agent::{AgentAuthority, agent_claims};

/// What a native signed proof reads: the store the runtime-signed family issues from, whether
/// that family owns it, the Gobby home holding the capability signing key, and the liveness
/// authority.
pub struct SignedProof {
    pub store: &'static SignedRequests,
    pub owner: fn() -> bool,
    pub home: PathBuf,
    pub authority: Option<Arc<dyn AgentAuthority>>,
}

impl SignedProof {
    /// The proof the runtime-signed family's store and owner flag decide: the one store its
    /// nonce route issues from.
    pub fn runtime(home: PathBuf, authority: Option<Arc<dyn AgentAuthority>>) -> Self {
        Self {
            store: signed::requests(),
            owner: signed::native_owner,
            home,
            authority,
        }
    }
}

/// The managed activation port: the signed form natively while the store is owned here, the
/// worker's decision otherwise.
pub struct NativeManagedActivation<W> {
    worker: W,
    capability: Option<Arc<dyn ActivationCapabilityPort>>,
    proof: SignedProof,
}

impl<W: ManagedActivationPort> NativeManagedActivation<W> {
    /// `capability` is `None` until its owner binds it; a signed activation then refuses.
    pub fn new(
        worker: W,
        capability: Option<Arc<dyn ActivationCapabilityPort>>,
        proof: SignedProof,
    ) -> Self {
        Self {
            worker,
            capability,
            proof,
        }
    }
}

impl<W: ManagedActivationPort> ManagedActivationPort for NativeManagedActivation<W> {
    fn admit(
        &self,
        request: ManagedRequest,
    ) -> BoxFuture<'_, Result<ManagedVerdict, PortUnavailable>> {
        if !(self.proof.owner)() || request.signed.is_none() {
            return self.worker.admit(request);
        }
        let Some(operation) = signed::route_operation(&request.method, &request.raw_path) else {
            return self.worker.admit(request);
        };
        Box::pin(self.admit_signed(request, operation))
    }
}

impl<W: ManagedActivationPort> NativeManagedActivation<W> {
    /// Proof first: the MAC verifies, the nonce is spent once and the capability is live. Only
    /// then is the capability decided, and an unbound or unreachable port refuses.
    async fn admit_signed(
        &self,
        request: ManagedRequest,
        operation: &'static str,
    ) -> Result<ManagedVerdict, PortUnavailable> {
        let Some(signed_headers) = request.signed.as_ref() else {
            return Ok(rejected("signed_request_rejected"));
        };
        let Some(headers) = signed_header_map(signed_headers) else {
            return Ok(rejected("signed_request_rejected"));
        };
        let query = std::str::from_utf8(&request.raw_query).ok();
        // The key file is read on the blocking pool, so a slow file never holds an async worker.
        let home = self.proof.home.clone();
        let key = tokio::task::spawn_blocking(move || read_capability_signing_key(&home).ok())
            .await
            .ok()
            .flatten();
        let authority = self.proof.authority.clone();
        let verdict = self
            .proof
            .store
            .admit(
                &SignedRequest {
                    method: &request.method,
                    path: &request.raw_path,
                    query: query.filter(|query| !query.is_empty()),
                    headers: &headers,
                    body: &request.body,
                    now: unix_now(),
                },
                key.as_ref(),
                |claims| async move {
                    let Some(authority) = authority else {
                        return false;
                    };
                    authority.liveness(&agent_claims(claims)).await == Ok(true)
                },
            )
            .await
            .map_err(|_| PortUnavailable)?;
        let claims = match verdict {
            SignedVerdict::Admitted(claims) => claims,
            SignedVerdict::NotSigned | SignedVerdict::Rejected => {
                return Ok(rejected("signed_request_rejected"));
            }
            SignedVerdict::RunInactive => return Ok(rejected("run_inactive")),
        };
        let Some(capability) = self.capability.as_ref() else {
            return Err(PortUnavailable);
        };
        let bearer = key
            .as_ref()
            .and_then(|key| signed::signed_bearer(key, &signed_headers.payload).ok())
            .map(|(token, _)| token);
        let activation = VerifiedActivation {
            claims: agent_claims(claims),
            operation,
            bearer,
        };
        Ok(match capability.decide(&activation).await? {
            CapabilityDecision::Allowed => ManagedVerdict::Admitted,
            CapabilityDecision::Refused { status, body } => {
                ManagedVerdict::Refused { status, body }
            }
        })
    }
}

/// The three signed headers as the store reads them, or `None` when one is not a header value.
fn signed_header_map(signed: &SignedHeaders) -> Option<HeaderMap> {
    let mut headers = HeaderMap::new();
    for (name, value) in [
        (signed::PAYLOAD_HEADER, &signed.payload),
        (signed::NONCE_HEADER, &signed.nonce),
        (signed::MAC_HEADER, &signed.mac),
    ] {
        headers.insert(name, HeaderValue::from_str(value).ok()?);
    }
    Some(headers)
}

fn rejected(code: &str) -> ManagedVerdict {
    ManagedVerdict::Refused {
        status: StatusCode::UNAUTHORIZED,
        body: json!({"error": "Request rejected", "code": code}),
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i64::try_from(elapsed.as_secs()).ok())
        .unwrap_or(i64::MAX)
}

/// The interim capability binding (ruling 105a24b3): the worker's `admit_managed_activation` in
/// bearer form, sent only the verified capability and identity headers synthesized from its
/// claims. CP-WAVE4-CUT rebinds the port to the AgentDefinitions seam and deletes this binding.
pub struct WorkerActivationCapability<W>(W);

impl<W: ManagedActivationPort> WorkerActivationCapability<W> {
    pub fn new(worker: W) -> Self {
        Self(worker)
    }
}

impl<W: ManagedActivationPort> ActivationCapabilityPort for WorkerActivationCapability<W> {
    fn decide<'a>(
        &'a self,
        activation: &'a VerifiedActivation,
    ) -> BoxFuture<'a, Result<CapabilityDecision, PortUnavailable>> {
        let (Some(bearer), "restart") = (activation.bearer.as_ref(), activation.operation) else {
            return Box::pin(async { Err(PortUnavailable) });
        };
        let Some(identity) = claimed_identity(&activation.claims) else {
            return Box::pin(async { Err(PortUnavailable) });
        };
        let request = ManagedRequest {
            method: Method::POST,
            raw_path: RESTART_PATH.to_owned(),
            raw_query: Bytes::new(),
            body: Bytes::new(),
            signed: None,
            bearer: Some(bearer.clone()),
            identity,
        };
        Box::pin(async move {
            Ok(match self.0.admit(request).await? {
                ManagedVerdict::Admitted => CapabilityDecision::Allowed,
                ManagedVerdict::Refused { status, body } => {
                    CapabilityDecision::Refused { status, body }
                }
            })
        })
    }
}

/// The managed identity headers, synthesized only from the verified claims, in the order the
/// worker reads them. Nothing the caller sent is forwarded.
fn claimed_identity(claims: &AgentClaims) -> Option<HeaderMap> {
    let mut headers = HeaderMap::new();
    let fields = [
        ("x-gobby-caller-project-id", Some(&claims.project_id)),
        ("x-gobby-project-id", Some(&claims.project_id)),
        ("x-gobby-session-id", Some(&claims.session_id)),
        ("x-gobby-agent-run-id", claims.agent_run_id.as_ref()),
        (
            "x-gobby-managed-execution-id",
            claims.managed_execution_id.as_ref(),
        ),
    ];
    for (name, value) in fields {
        if let Some(value) = value {
            headers.insert(name, HeaderValue::from_str(value).ok()?);
        }
    }
    Some(headers)
}

#[cfg(all(test, unix))]
mod tests;
