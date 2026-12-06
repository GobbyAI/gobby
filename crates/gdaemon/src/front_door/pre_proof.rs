//! The one deadline on reads a front door makes before a caller's credential is proven.

use std::future::Future;
use std::time::Duration;

/// Total time allowed for one pre-proof read, whatever its frames. Size caps bound memory;
/// this bounds how long a peer under the cap can hold the read open.
pub const PRE_PROOF_DEADLINE: Duration = Duration::from_secs(10);

/// Runs `read` under [`PRE_PROOF_DEADLINE`]. `None` means the deadline passed first.
pub async fn within_pre_proof_deadline<F: Future>(read: F) -> Option<F::Output> {
    tokio::time::timeout(PRE_PROOF_DEADLINE, read).await.ok()
}
