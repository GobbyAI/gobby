//! Resolve a declared recipient from task-bound runs, then reuse the ordinary
//! handoff's authority, checkout and claim checks. No submitted evidence field
//! supplies a session, task owner or machine.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_variables::SessionVariableTransfer;
use uuid::Uuid;

use super::author::{Author, agent_type, resolve_author};
use super::{AdmissionPolicy, AppendError};
use crate::write::WriteError;
use crate::write::claim_transfer::{
    Authority, CheckoutProbe, ClaimHandOff, PreparedHandOff, TransferError, prepare_hand_off,
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Selection {
    project: Uuid,
    task: String,
    holder: String,
    recipient: String,
    participant_variables: SessionVariableTransfer,
    run: Uuid,
    machine: Uuid,
    agent: String,
    author_hash: String,
    recipient_hash: String,
}

pub(super) async fn select(
    tx: &Transaction<'_>,
    task: Uuid,
    project: Uuid,
    author: &Author,
    agent: String,
    policy: &dyn AdmissionPolicy,
) -> Result<Selection, AppendError> {
    let rows = tx
        .query(
            "SELECT s.id, r.id, s.machine_id
         FROM sessions s
         JOIN sessions holder ON holder.id = $1 AND holder.status = 'active'
         JOIN LATERAL (
            SELECT id, task_id, machine_id FROM agent_runs
            WHERE child_session_id = s.id AND status IN ('queued', 'running', 'pending')
            ORDER BY created_at DESC, id DESC LIMIT 1
         ) r ON r.task_id = $2 AND r.machine_id = s.machine_id
         WHERE s.project_id = $3 AND s.status = 'active'
           AND s.machine_id = holder.machine_id AND s.id <> holder.id
         ORDER BY s.id",
            &[&author.session, &task, &project],
        )
        .await?;
    let mut recipient = None;
    for row in rows {
        let session: Uuid = row.try_get(0)?;
        if agent_type(tx, session).await?.as_deref() != Some(agent.as_str()) {
            continue;
        }
        if recipient.is_some() {
            return Err(AppendError::Refused(
                "multiple active recipients match the claim handoff".into(),
            ));
        }
        let resolved = resolve_author(tx, project, &session.to_string(), policy).await?;
        if resolved.definition != agent {
            return Err(AppendError::Refused(
                "claim handoff recipient changed".into(),
            ));
        }
        recipient = Some((resolved, row.try_get(1)?, row.try_get(2)?));
    }
    let (recipient, run, machine) = recipient.ok_or_else(|| {
        AppendError::Refused("no active task-bound recipient matches the claim handoff".into())
    })?;
    Ok(Selection {
        project,
        task: task.to_string(),
        holder: author.session_id.clone(),
        participant_variables: SessionVariableTransfer::new([author.session, recipient.session]),
        recipient: recipient.session_id,
        run,
        machine,
        agent,
        author_hash: author.definition_hash.clone(),
        recipient_hash: recipient.definition_hash,
    })
}

impl Selection {
    fn authority<'a>(&'a self, machine: &'a str) -> Authority<'a> {
        Authority::Installed {
            session_id: &self.holder,
            local_machine_id: machine,
            project: self.project,
        }
    }

    fn hand_off(&self) -> ClaimHandOff<'_> {
        ClaimHandOff {
            task_id: &self.task,
            holder: &self.holder,
            recipient: &self.recipient,
            reason: "Installed attestation rule selected a claim handoff",
        }
    }

    pub(super) async fn prepare(
        self,
        pool: &Pool,
        checkout: Option<(Uuid, &dyn CheckoutProbe)>,
    ) -> Result<Prepared, AppendError> {
        let (local_machine, probe) = checkout.ok_or_else(|| {
            AppendError::Refused("claim handoff requires a local checkout probe".into())
        })?;
        if local_machine != self.machine {
            return Err(AppendError::Refused(
                "claim handoff belongs to another machine".into(),
            ));
        }
        let machine = local_machine.to_string();
        let handoff = prepare_hand_off(
            pool,
            &self.authority(&machine),
            &self.hand_off(),
            Some(probe),
        )
        .await?;
        Ok(Prepared {
            selection: self,
            handoff,
        })
    }
}

pub(super) struct Prepared {
    selection: Selection,
    handoff: PreparedHandOff,
}

impl Prepared {
    pub(super) fn matches(&self, selection: &Selection) -> bool {
        self.selection == *selection
    }

    pub(super) async fn lock_recipient(&self, tx: &Transaction<'_>) -> Result<(), AppendError> {
        self.handoff
            .lock_recipient(tx, &self.selection.hand_off())
            .await?;
        Ok(())
    }

    /// The task row is held. Fence the selected participants and their installed
    /// roles before the final admission. A later run starts after this decision.
    pub(super) async fn lock_inputs(&self, tx: &Transaction<'_>) -> Result<(), AppendError> {
        let variables = &self.selection.participant_variables;
        // Match explicit handoff's task-row then advisory-lock order. Variable
        // writers hold the advisory key before touching their session's row.
        tx.acquire_lock(variables).await?;
        let sessions = tx
            .query(
                "SELECT id FROM sessions WHERE id = ANY($1)
             ORDER BY id FOR SHARE NOWAIT",
                &[&variables.session_ids()],
            )
            .await?;
        for session in sessions {
            let id: Uuid = session.try_get(0)?;
            crate::write::claims::session_role(tx, id)
                .await
                .map_err(|error| AppendError::Refused(error.to_string()))?;
        }
        tx.query_opt(
            "SELECT id FROM agent_runs WHERE id = $1 FOR SHARE NOWAIT",
            &[&self.selection.run],
        )
        .await?;
        // Shadowing a global rule or definition can insert a row where none existed.
        tx.execute(
            "LOCK TABLE rule_definitions, agent_definitions, agent_step_workflows IN SHARE MODE NOWAIT",
            &[],
        ).await?;
        Ok(())
    }

    pub(super) async fn apply(&self, tx: &Transaction<'_>) -> Result<(), AppendError> {
        let machine = self.selection.machine.to_string();
        self.handoff
            .apply(
                tx,
                &self.selection.authority(&machine),
                &self.selection.hand_off(),
            )
            .await?;
        Ok(())
    }
}

impl From<TransferError> for AppendError {
    fn from(error: TransferError) -> Self {
        match error {
            TransferError::Write(WriteError::Transaction(error)) => Self::Database(error),
            TransferError::Write(error) => Self::Refused(error.to_string()),
            TransferError::Refused(reason) => {
                Self::Refused(format!("claim handoff refused: {reason:?}"))
            }
        }
    }
}
