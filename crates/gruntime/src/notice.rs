//! The notice a seat's parent receives when the seat's expired capability could not be renewed
//! (`_report_capability_expiry`, `src/gobby/servers/routes/runtime_handshake.py`).

use std::sync::Arc;

use gobby_core::admission::AgentClaims;
use gobby_core::postgres_pool::{Pool, TransactionError};
use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// Reports an expired capability that could not be renewed to the parent of its agent run.
pub trait CapabilityExpiryNotice: Send + Sync {
    /// Reports `claims`. The report is best effort: a failure is logged and never reaches the
    /// seat, whose refusal stands either way.
    fn report<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, ()>;
}

/// Writes the notice into the hub's inter-session messages, as Python does.
pub struct HubNotice {
    pool: Arc<Pool>,
}

impl HubNotice {
    pub fn new(pool: Arc<Pool>) -> Self {
        Self { pool }
    }

    /// One row per parent, run and token expiry: the id is derived from all three, so the same
    /// expired token reports once.
    async fn write(&self, claims: &AgentClaims, run_id: &str) -> Result<(), NoticeError> {
        let run = Uuid::parse_str(run_id)?;
        let child = Uuid::parse_str(&claims.session_id)?;
        self.pool
            .transaction(None, async |transaction| {
                let Some(row) = transaction
                    .query_opt(
                        "SELECT parent_session_id FROM agent_runs WHERE id = $1",
                        &[&run],
                    )
                    .await?
                else {
                    return Ok(());
                };
                let parent: Uuid = row.try_get(0)?;
                // `json.dumps(metadata, sort_keys=True)`; both ids parsed, so nothing needs
                // escaping. The message id hashes these bytes.
                let payload = format!(
                    "{{\"child_session_id\": \"{}\", \"dedupe_key\": \"{}\", \
                     \"event\": \"capability_expired\", \"run_id\": \"{run_id}\"}}",
                    claims.session_id, claims.exp
                );
                let id = Uuid::new_v5(
                    &Uuid::NAMESPACE_URL,
                    format!("gobby:agent-recovery:{parent}:{payload}").as_bytes(),
                );
                let content = format!(
                    "Managed capability for run {run_id} expired at {} and could not be renewed; \
                     this seat cannot refresh its Gobby access.",
                    claims.exp
                );
                transaction
                    .execute(
                        "INSERT INTO inter_session_messages \
                         (id, from_session, to_session, content, priority, sent_at, \
                          message_type, metadata_json) \
                         VALUES ($1, $2, $3, $4, 'normal', now(), 'agent_recovery', \
                                 $5::text::jsonb) \
                         ON CONFLICT (id) DO NOTHING",
                        &[&id, &child, &parent, &content, &payload],
                    )
                    .await?;
                Ok(())
            })
            .await
    }
}

impl CapabilityExpiryNotice for HubNotice {
    fn report<'a>(&'a self, claims: &'a AgentClaims) -> BoxFut<'a, ()> {
        Box::pin(async move {
            let Some(run_id) = claims.agent_run_id.as_deref() else {
                return;
            };
            if let Err(error) = self.write(claims, run_id).await {
                tracing::error!(
                    target: "gobby.runtime",
                    "gdaemon runtime: failed to report capability expiry for run {run_id}: {error}"
                );
            }
        })
    }
}

/// Why a notice was not written.
#[derive(Debug, thiserror::Error)]
enum NoticeError {
    #[error("the claims name no valid id: {0}")]
    Id(#[from] uuid::Error),
    #[error(transparent)]
    Transaction(#[from] TransactionError),
    #[error("the run's parent could not be read: {0}")]
    Parent(#[from] tokio_postgres::Error),
}
