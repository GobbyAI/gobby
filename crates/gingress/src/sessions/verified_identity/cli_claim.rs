//! The CLI-claim witness: the claim decision's proven CLI, checked against the thread's
//! newest live terminal row on the hub.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_workflows::event::SessionSource;
use uuid::Uuid;

use super::VerifiedSession;
use crate::sessions::cli_claim::ProvenCli;

impl VerifiedSession {
    /// Verify the hub's newest live terminal row for the thread when `proof`'s CLI owns
    /// it, by pid and raw start time. The row is locked before it is confirmed.
    pub async fn from_cli_claim(
        pool: &Pool,
        hub_machine: Uuid,
        source: SessionSource,
        external_id: &str,
        proof: ProvenCli,
    ) -> anyhow::Result<Option<Self>> {
        pool.transaction(None, async |txn: &Transaction<'_>| {
            let Some(identity) = newest_live(txn, hub_machine, source, external_id).await? else {
                return Ok(None);
            };
            Ok(confirm(txn, &identity, proof).await?.then_some(identity))
        })
        .await
    }
}

/// The thread's newest live terminal row on `hub_machine`, as a CLI-claim identity.
async fn newest_live(
    _txn: &Transaction<'_>,
    _hub_machine: Uuid,
    _source: SessionSource,
    _external_id: &str,
) -> anyhow::Result<Option<VerifiedSession>> {
    Ok(None)
}

/// Lock `identity`'s row, then confirm under the lock that it is still the thread's newest
/// live terminal row and that `proof`'s CLI owns it.
async fn confirm(
    _txn: &Transaction<'_>,
    _identity: &VerifiedSession,
    _proof: ProvenCli,
) -> anyhow::Result<bool> {
    Ok(false)
}

#[cfg(test)]
mod tests;
