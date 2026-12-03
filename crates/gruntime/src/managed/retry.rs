//! `_issue_managed_with_retry` (src/gobby/runner_init/servers.py:421-469): issue or rotate a
//! managed principal, retrying transient failures in-request after Python's backoff
//! (`_ROTATION_RETRY_DELAYS_SECONDS`, :423), and a final attempt after the last pause.
//!
//! Python runs the handshake's issuance synchronously in a worker thread, so a client that goes
//! away never cancels it (its rollback included). The inputs are owned so the issuance can run
//! on a task the request's cancellation cannot drop.
//!
//! Stub (plan commit 12): one attempt, inline. Commit 13 adds the retry loop, the transient
//! classification (`_transient_rotation_failure`, :425-429) and the detached task.

use std::sync::Arc;
use std::time::{Duration, SystemTime};

use super::credential::{ManagedCredential, ManagedCredentials};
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

/// `_issue_managed_with_retry`: each attempt is [`ManagedCredentials::issue_or_rotate`].
pub async fn issue_managed_with_retry(
    credentials: Arc<ManagedCredentials>,
    request: ReuseRequest,
    expires_at: SystemTime,
    signing: Option<OwnedGrantSigning>,
) -> Result<ManagedCredential, RotationError> {
    let context = RotationContext {
        signing: signing.as_ref().map(OwnedGrantSigning::borrowed),
        probe: &NoProbe,
    };
    credentials
        .issue_or_rotate(&request, expires_at, &context)
        .await
}
