//! `can_manage_task_claims` (`mcp_proxy/tools/tasks/_authorization.py`) for the commit-link
//! tools: a local root session whose installed definition grants `manage_task_claims` may change
//! the links of a task another session claims.
//!
//! Admission reads the grant only after a claim conflict refused the call, in a transaction of
//! its own. That read stores nothing and authorizes no write: every write transaction reads the
//! grant again and holds it until the link change commits.

use gobby_core::mcp::ToolContext;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use uuid::Uuid;

use super::{ClaimActor, TASK_CLAIM_CONFLICT, Verified, verified};
use crate::commits::CommitError;
use crate::write::claims::{ClaimedTransition, holds_claim_grant};

/// A session whose grant admitted the call over another session's claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ClaimManager {
    project: Uuid,
    pub(super) session: Uuid,
    /// This daemon's machine.
    machine: Uuid,
}

impl ClaimManager {
    /// The caller as a claim manager when `refusal` is a claim conflict and the grant holds;
    /// otherwise `refusal` itself.
    pub(crate) async fn admit(
        pool: &Pool,
        ctx: &ToolContext,
        tool: &str,
        current_machine: &str,
        refusal: CommitError,
    ) -> Result<Self, CommitError> {
        let conflict =
            matches!(&refusal, CommitError::Refused { code, .. } if *code == TASK_CLAIM_CONFLICT);
        let Verified::Session { session, project } = verified(ctx, tool)? else {
            return Err(refusal);
        };
        let (true, Ok(project), Ok(session), Ok(machine)) = (
            conflict,
            Uuid::parse_str(project),
            Uuid::parse_str(session),
            Uuid::parse_str(current_machine),
        ) else {
            return Err(refusal);
        };
        let manager = Self {
            project,
            session,
            machine,
        };
        // A refusal rolls back: a failed grant read leaves the transaction aborted.
        pool.transaction(Some(&ClaimedTransition), async |tx| {
            if manager.holds_grant(tx).await {
                Ok(manager)
            } else {
                Err(refusal)
            }
        })
        .await
    }

    /// Whether the grant holds now; if so it stays held until `tx` ends.
    pub(super) async fn holds_grant(&self, tx: &Transaction<'_>) -> bool {
        holds_claim_grant(tx, self.project, self.session, self.machine).await
    }
}

impl ClaimActor {
    /// Take [`ClaimedTransition`] when the write rests on a grant. It must be the first lock of
    /// the write transaction; any other caller reads no grant and takes nothing.
    pub(crate) async fn lock_transition(
        &self,
        tx: &Transaction<'_>,
    ) -> Result<(), TransactionError> {
        match self {
            Self::Manager(_) => tx.acquire_lock(&ClaimedTransition).await,
            Self::DaemonLane | Self::Operator | Self::Caller(_) => Ok(()),
        }
    }
}
