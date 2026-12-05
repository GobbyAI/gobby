//! The signed managed activation, verified natively (R24; rulings 4fb7f84b, 1a8e0ce8 and
//! 105a24b3). While the runtime-signed family owns the signed-request store, a signed restart is
//! proved here, its nonce spent once, and only then is its capability decided through the narrow
//! [`ActivationCapabilityPort`]. While it does not, and for every bearer request, the worker's
//! `admit_managed_activation` decides unchanged.

use std::path::PathBuf;
use std::sync::Arc;

use futures_util::future::BoxFuture;
use gobby_runtime::signed::{self, SignedRequests};

use super::ports::{
    ActivationCapabilityPort, CapabilityDecision, ManagedActivationPort, ManagedRequest,
    ManagedVerdict, PortUnavailable, VerifiedActivation,
};
use crate::front_door::admission::agent::AgentAuthority;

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
        // Stub (plan commit 28): every request still takes the worker's decision.
        let _ = (&self.capability, &self.proof);
        self.worker.admit(request)
    }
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
        // Stub (plan commit 28): no decision is made.
        let _ = (&self.0, activation);
        Box::pin(async { Err(PortUnavailable) })
    }
}

#[cfg(all(test, unix))]
mod tests;
