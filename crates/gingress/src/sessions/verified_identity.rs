//! Independently verified identities for unbound hook deliveries.

use axum::http::request::Parts;
use gobby_core::{
    admission::{self, Admission, Caller},
    postgres_pool::{Pool, Transaction},
};
use gobby_sessions::hook_rows::resume::ResumeOwner;
use gobby_workflows::event::SessionSource;
use uuid::Uuid;

mod cli_claim;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum Witness {
    AgentToken,
    CliClaim,
}

/// The canonical session identity backed by an independently verified witness.
pub struct VerifiedSession {
    hub_machine: Uuid,
    session_id: Uuid,
    project_id: Uuid,
    source: SessionSource,
    external_id: String,
    witness: Witness,
    resume_owner: Option<ResumeOwner>,
}

impl VerifiedSession {
    /// Verify the session named by the front door's admitted hub-local bearer token.
    pub async fn from_agent_token(
        parts: &Parts,
        pool: &Pool,
        hub_machine: Uuid,
        source: SessionSource,
        external_id: &str,
    ) -> anyhow::Result<Option<Self>> {
        let Admission::Admitted(Caller::Agent(claims)) = admission::of(parts) else {
            return Ok(None);
        };
        if admission::signed_operation(parts).is_some()
            || Uuid::parse_str(&claims.machine_id).ok() != Some(hub_machine)
        {
            return Ok(None);
        }
        let (Ok(session_id), Ok(project_id)) = (
            Uuid::parse_str(&claims.session_id),
            Uuid::parse_str(&claims.project_id),
        ) else {
            return Ok(None);
        };
        let identity = Self {
            hub_machine,
            session_id,
            project_id,
            source,
            external_id: external_id.to_owned(),
            witness: Witness::AgentToken,
            resume_owner: None,
        };
        let matches = pool
            .transaction(None, async |txn: &Transaction<'_>| {
                identity.lock_matching_row(txn).await
            })
            .await?;
        Ok(matches.then_some(identity))
    }

    pub fn hub_machine(&self) -> Uuid {
        self.hub_machine
    }

    pub fn session_id(&self) -> Uuid {
        self.session_id
    }

    pub fn project_id(&self) -> Uuid {
        self.project_id
    }

    pub fn source(&self) -> SessionSource {
        self.source
    }

    pub fn external_id(&self) -> &str {
        &self.external_id
    }

    pub fn witness(&self) -> Witness {
        self.witness
    }

    /// The stored owner a resume proof saw on the row, which a resume rebind requires the
    /// row to still store. Only a resume proof records one.
    pub fn resume_owner(&self) -> Option<ResumeOwner> {
        self.resume_owner
    }

    /// Recheck the canonical row and lock it before taking any receipt lock.
    pub(crate) async fn lock_matching_row(&self, txn: &Transaction<'_>) -> anyhow::Result<bool> {
        Ok(txn
            .query_opt(
                "SELECT 1 FROM sessions
                 WHERE id = $1 AND machine_id = $2 AND project_id = $3
                   AND source = $4 AND external_id = $5
                 FOR UPDATE",
                &[
                    &self.session_id,
                    &self.hub_machine,
                    &self.project_id,
                    &self.source.as_str(),
                    &self.external_id,
                ],
            )
            .await?
            .is_some())
    }
}
