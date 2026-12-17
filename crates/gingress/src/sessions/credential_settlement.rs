//! Dormant settlement of verified hook claims.

use gobby_core::{
    admission::VerifiedSocketPeer, route_family::BoxFut, session_credential::SessionCredential,
};

use super::cli_claim::{ClaimDecision, ProvenCli};

/// Persists a proven CLI's ownership and reads its live row for credential issuance.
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

pub fn is_session_start_hook(_source: &str, _hook_type: &str) -> bool {
    false
}

pub fn is_session_end_hook(_source: &str, _hook_type: &str) -> bool {
    false
}

pub async fn settle_claim(
    _port: &dyn CredentialSettlement,
    _source: &str,
    _hook_type: &str,
    _external_id: &str,
    _claim: &ClaimDecision,
) -> anyhow::Result<Option<SessionCredential>> {
    Ok(None)
}

pub async fn settle_shared_host(
    _port: &dyn CredentialSettlement,
    _external_id: &str,
    _peer: &VerifiedSocketPeer,
) -> anyhow::Result<Option<SessionCredential>> {
    Ok(None)
}

#[cfg(test)]
#[path = "credential_settlement/tests.rs"]
mod tests;
