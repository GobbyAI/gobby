//! Dormant issuer for one prepared native AGY chat launch.

use gobby_chat::hosts::launch::{
    AGY_LAUNCH_NONCE_ENV, AgyHookProof, PreparedAgyProbe, ProbeError, issue_agy_hook_proof,
};
use gobby_core::child::ProviderEnvironment;

/// The future HostPorts caller must retain the returned environment for this launch alone and
/// recheck the executable and immutable SRT config pins immediately before starting the child.
pub async fn issue_chat_proof(
    mut prepared: PreparedAgyProbe,
) -> Result<(AgyHookProof, ProviderEnvironment), ProbeError> {
    let nonce = uuid::Uuid::new_v4();
    prepared
        .chat_environment
        .insert(AGY_LAUNCH_NONCE_ENV.into(), nonce.to_string().into());
    let environment = prepared.chat_environment.clone();
    let proof = issue_agy_hook_proof(prepared).await?;
    Ok((proof, environment))
}
