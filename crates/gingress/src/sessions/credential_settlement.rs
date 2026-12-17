//! Dormant settlement of verified hook claims.

use gobby_core::{
    admission::{PeerClaimant, VerifiedSocketPeer},
    route_family::BoxFut,
    session_credential::SessionCredential,
};

use crate::adapters::capabilities::provider_capabilities;

use super::cli_claim::{ClaimDecision, ProvenCli};

/// Persists a proven hook owner's settlement and reads its live row for credential issuance.
pub trait CredentialSettlement: Send + Sync {
    fn settle_cli<'a>(
        &'a self,
        source: &'a str,
        external_id: &'a str,
        owner: &'a ProvenCli,
        start: bool,
    ) -> BoxFut<'a, anyhow::Result<Option<SessionCredential>>>;

    fn settle_worker<'a>(
        &'a self,
        external_id: &'a str,
        owner: &'a VerifiedSocketPeer,
    ) -> BoxFut<'a, anyhow::Result<Option<SessionCredential>>>;
}

pub fn is_session_start_hook(source: &str, hook_type: &str) -> bool {
    provider_capabilities(source)
        .and_then(|provider| provider.get_hook(hook_type))
        .is_some_and(|hook| hook.starts_session || hook.event_type == "session_start")
}

pub fn is_session_end_hook(source: &str, hook_type: &str) -> bool {
    provider_capabilities(source)
        .and_then(|provider| provider.get_hook(hook_type))
        .is_some_and(|hook| hook.event_type == "session_end")
}

pub async fn settle_claim(
    port: &dyn CredentialSettlement,
    source: &str,
    hook_type: &str,
    external_id: &str,
    claim: &ClaimDecision,
) -> anyhow::Result<Option<SessionCredential>> {
    let ClaimDecision::Proven(owner) = claim else {
        return Ok(None);
    };
    port.settle_cli(
        source,
        external_id,
        owner,
        is_session_start_hook(source, hook_type),
    )
    .await
}

pub async fn settle_shared_host(
    port: &dyn CredentialSettlement,
    external_id: &str,
    peer: &VerifiedSocketPeer,
) -> anyhow::Result<Option<SessionCredential>> {
    if matches!(peer.claimant(), Some(PeerClaimant::SharedHost { .. })) {
        port.settle_worker(external_id, peer).await
    } else {
        Ok(None)
    }
}

#[cfg(test)]
#[path = "credential_settlement/tests.rs"]
mod tests;
