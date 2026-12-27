//! Managed activation verifies the proof before asking [`ActivationCapabilityPort`] to decide.
//! The worker retains signed restarts while the runtime-signed family leaves the nonce store
//! under Python ownership.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use axum::http::{HeaderMap, HeaderValue, StatusCode};
use futures_util::future::BoxFuture;
use gobby_core::admission::AgentClaims;
use gobby_core::capabilities::{ACTIVATE_DAEMON, holds_capability};
use gobby_core::capability_signing_key::read_capability_signing_key;
use gobby_core::capability_token::classify_agent_token;
use gobby_runtime::signed::{self, SignedRequest, SignedRequests, SignedVerdict};
use gobby_workflows::engine::native_driver::DefinitionReads;
use serde_json::json;

use super::admission::restart_intent_target;
use super::bodies::MANAGED_ACTIVATION_REFUSED;
use super::ports::{
    ActivationCapabilityPort, CapabilityDecision, ManagedActivationPort, ManagedRequest,
    ManagedVerdict, PortUnavailable, SignedHeaders, VerifiedActivation,
};
use crate::front_door::admission::agent::{AgentAuthority, agent_claims, identity_matches_checked};
use crate::front_door::admission::matrix::capability_allows;

// Match the previous worker admission budget for the installed-definition lookup.
const DEFINITION_READ_TIMEOUT: Duration = Duration::from_millis(4500);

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

/// The managed activation port with a worker fallback for Python-owned signed requests.
pub struct NativeManagedActivation<W> {
    worker: W,
    capability: Option<Arc<dyn ActivationCapabilityPort>>,
    proof: SignedProof,
}

impl<W: ManagedActivationPort> NativeManagedActivation<W> {
    /// An unbound `capability` fails closed after verification.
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
        if request.signed.is_none() {
            return Box::pin(self.admit_bearer(request));
        }
        if !(self.proof.owner)() {
            return self.worker.admit(request);
        }
        let Some(operation) = signed::route_operation(&request.method, &request.raw_path) else {
            return Box::pin(async { Ok(rejected("signed_request_rejected")) });
        };
        Box::pin(self.admit_signed(request, operation))
    }
}

impl<W: ManagedActivationPort> NativeManagedActivation<W> {
    async fn admit_bearer(
        &self,
        request: ManagedRequest,
    ) -> Result<ManagedVerdict, PortUnavailable> {
        let Some(bearer) = request.bearer.as_deref() else {
            return Ok(rejected("invalid_token"));
        };
        let home = self.proof.home.clone();
        let key = tokio::task::spawn_blocking(move || read_capability_signing_key(&home).ok())
            .await
            .map_err(|_| PortUnavailable)?;
        let claims = match classify_agent_token(bearer, key.as_ref(), unix_now()) {
            Ok(claims) => agent_claims(claims),
            Err(refusal) => return Ok(rejected(refusal.code())),
        };
        if !restart_intent_target(&request.raw_path, &request.raw_query) {
            return Ok(rejected("route_not_permitted"));
        }
        let Some(route) = capability_allows(&request.method, &request.raw_path) else {
            return Ok(rejected("route_not_permitted"));
        };
        let authority = self.proof.authority.as_deref().ok_or(PortUnavailable)?;
        if !authority
            .liveness(&claims)
            .await
            .map_err(|_| PortUnavailable)?
        {
            return Ok(rejected("run_inactive"));
        }
        if !identity_matches_checked(authority, &claims, &request.identity, route.bind_identity)
            .await
            .map_err(|_| PortUnavailable)?
        {
            return Ok(rejected("identity_mismatch"));
        }
        self.decide(claims, "restart").await
    }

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
        self.decide(agent_claims(claims), operation).await
    }

    async fn decide(
        &self,
        claims: AgentClaims,
        operation: &'static str,
    ) -> Result<ManagedVerdict, PortUnavailable> {
        let capability = self.capability.as_ref().ok_or(PortUnavailable)?;
        let activation = VerifiedActivation { claims, operation };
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

/// The capability decision from a verified session's enabled installed definition.
pub(crate) struct DefinitionActivationCapability(pub(crate) DefinitionReads);

impl ActivationCapabilityPort for DefinitionActivationCapability {
    fn decide<'a>(
        &'a self,
        activation: &'a VerifiedActivation,
    ) -> BoxFuture<'a, Result<CapabilityDecision, PortUnavailable>> {
        Box::pin(async move {
            let claims = &activation.claims;
            if activation.operation == "restart"
                && (claims.agent_run_id.is_some() || claims.managed_execution_id.is_some())
            {
                let mut reads = (self.0)();
                let definition = tokio::time::timeout(
                    DEFINITION_READ_TIMEOUT,
                    reads.session_definition(&claims.session_id),
                )
                .await
                .map_err(|_| PortUnavailable)?
                .map_err(|_| PortUnavailable)?;
                if definition
                    .is_some_and(|row| holds_capability(&row.capabilities, ACTIVATE_DAEMON))
                {
                    return Ok(CapabilityDecision::Allowed);
                }
            }
            Ok(CapabilityDecision::Refused {
                status: StatusCode::FORBIDDEN,
                body: json!({"detail": MANAGED_ACTIVATION_REFUSED}),
            })
        })
    }
}

#[cfg(all(test, unix))]
mod tests;
