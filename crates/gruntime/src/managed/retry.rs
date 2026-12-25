//! `_issue_managed_with_retry` (src/gobby/runner_init/servers.py:433-482): issue or rotate a
//! managed principal, retrying transient failures in-request after Python's backoff
//! (`_ROTATION_RETRY_DELAYS_SECONDS`, :423), and a final attempt after the last pause.
//!
//! Python runs the handshake's issuance synchronously in a worker thread, so a client that goes
//! away never cancels it (its rollback included). The issuance here runs on its own task, which
//! the request only awaits: dropping the request leaves the task, and its compensation, running.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use gobby_core::postgres_pool::FenceCapture;

use super::bootstrap::require_private_files;
use super::credential::{CredentialError, ManagedCredential, ManagedCredentials};
use super::rotation::{GrantSigning, NoProbe, ReuseRequest, RotationContext, RotationError};

/// `_ROTATION_RETRY_DELAYS_SECONDS` (runner_init/servers.py:423), Python's constants.
pub const ROTATION_RETRY_DELAYS: [Duration; 3] = [
    Duration::from_millis(250),
    Duration::from_millis(500),
    Duration::from_millis(1000),
];

/// [`GrantSigning`] owned, so an issuance can outlive the request that started it. The secret and
/// the key sign, so the type has no `Debug`.
#[derive(Clone)]
pub struct OwnedGrantSigning {
    pub deployment_token: String,
    pub fencing_epoch: i64,
    pub signing_secret: String,
    pub signing_key: Option<Vec<u8>>,
}

impl OwnedGrantSigning {
    pub fn borrowed(&self) -> GrantSigning<'_> {
        GrantSigning {
            deployment_token: &self.deployment_token,
            fencing_epoch: self.fencing_epoch,
            signing_secret: &self.signing_secret,
            signing_key: self.signing_key.as_deref(),
        }
    }
}

/// `_issue_managed_with_retry`: each attempt is [`ManagedCredentials::issue_or_rotate`]; an
/// attempt that fails transiently ([`RotationError::is_transient`]) is retried after each of
/// [`ROTATION_RETRY_DELAYS`], then once more, and any other failure is returned as raised.
///
/// The attempts run on a spawned task the returned future only awaits, so a caller that is
/// dropped never cancels an issuance or rotation half way through.
pub async fn issue_managed_with_retry(
    credentials: Arc<ManagedCredentials>,
    request: ReuseRequest,
    expires_at: SystemTime,
    signing: Option<OwnedGrantSigning>,
) -> Result<ManagedCredential, RotationError> {
    require_private_files()?;
    detached(async move {
        let context = RotationContext {
            signing: signing.as_ref().map(OwnedGrantSigning::borrowed),
            probe: &NoProbe,
        };
        retried(&credentials, &request, expires_at, &context).await
    })
    .await
}

/// Runs an issuance on its own task, which the returned future only awaits. The task keeps the
/// write fence its request was admitted under.
pub(super) async fn detached<T: Send + 'static>(
    issuance: impl Future<Output = Result<T, RotationError>> + Send + 'static,
) -> Result<T, RotationError> {
    match tokio::spawn(FenceCapture::carry(issuance)).await {
        Ok(outcome) => outcome,
        Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
        // Only a runtime shutting down cancels the task; nothing is left to answer.
        Err(_) => Err(RotationError::Credential(CredentialError::Issuance)),
    }
}

async fn retried(
    credentials: &ManagedCredentials,
    request: &ReuseRequest,
    expires_at: SystemTime,
    context: &RotationContext<'_>,
) -> Result<ManagedCredential, RotationError> {
    for delay in ROTATION_RETRY_DELAYS {
        match credentials
            .issue_or_rotate(request, expires_at, context)
            .await
        {
            Err(error) if error.is_transient() => {
                tracing::warn!(
                    target: "gobby.runtime",
                    "managed credential rotation transient failure for {}; retrying in {delay:?}: {error}",
                    request.managed_execution_id
                );
                tokio::time::sleep(delay).await;
            }
            outcome => return outcome,
        }
    }
    credentials
        .issue_or_rotate(request, expires_at, context)
        .await
}

#[cfg(test)]
mod tests {
    use gobby_core::postgres_pool::PoolError;

    use super::super::credential::{
        CredentialError, Failure, HubOutage, is_pool_unavailable, issue_refusal,
    };
    use super::super::rotation::{RotationError, rotation_failure};

    /// Python's cause chain (postgres_pool.py:141): a pool outage wrapped in
    /// `CredentialIssuanceError` (managed_credentials.py:222, :682) is transient, and the same
    /// wrapper over any other failure is not.
    #[test]
    fn wrapped_pool_outage_is_transient() {
        let issue = |error: PoolError| RotationError::Credential(issue_refusal(error.into()));
        let rotate = |error: PoolError| rotation_failure(error.into());
        for wrapped in [
            issue(PoolError::AcquireTimeout),
            rotate(PoolError::AcquireTimeout),
            RotationError::Credential(Failure::Outage.into_issuance()),
        ] {
            assert!(wrapped.is_transient(), "{wrapped:?}");
        }
        for permanent in [
            issue(PoolError::Closed),
            rotate(PoolError::Closed),
            RotationError::Credential(issue_refusal(Failure::Issuance)),
            rotation_failure(Failure::Hub(None)),
        ] {
            assert!(!permanent.is_transient(), "{permanent:?}");
        }
        assert!(matches!(
            issue_refusal(Failure::Hub(Some(
                tokio_postgres::error::SqlState::UNIQUE_VIOLATION
            ))),
            CredentialError::Authorization
        ));
    }

    /// The walk follows the whole source chain, as Python's follows `__cause__`.
    #[test]
    fn outage_is_found_through_the_source_chain() {
        #[derive(Debug, thiserror::Error)]
        #[error("outer")]
        struct Outer(#[source] CredentialError);

        let wrapped = Outer(CredentialError::IssuanceOutage(HubOutage));
        assert!(is_pool_unavailable(&wrapped));
        let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(PoolError::AcquireTimeout);
        assert!(is_pool_unavailable(&*boxed));
        assert!(!is_pool_unavailable(&Outer(CredentialError::Issuance)));
        assert!(!is_pool_unavailable(&PoolError::Closed));
    }
}
