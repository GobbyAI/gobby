//! The CLI-claim witness: the claim decision's proven CLI, checked against the thread's
//! newest live terminal row on the hub.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_sessions::hook_rows::resume::{NEWEST_RESUMABLE, ResumeOwner};
use gobby_workflows::event::SessionSource;
use serde_json::Value;
use uuid::Uuid;

use super::{VerifiedSession, Witness};
use crate::sessions::LIVE_SESSION_STATUSES;
use crate::sessions::cli_claim::{
    ProcessLiveness, ProvenCli, StartupPin, create_time_matches, same_process,
};

/// The thread's newest live terminal row on the hub, by the claim store's live-terminal
/// filter. The context is read as text: a context stored as JSON text then reads as the
/// object it encodes, as the claim store reads it.
const NEWEST_LIVE: &str = "SELECT id, project_id, terminal_context::text AS terminal_context
     FROM sessions
     WHERE machine_id = $1 AND source = $2 AND external_id = $3
       AND session_type = 'terminal' AND status = ANY($4)
     ORDER BY created_at DESC, id
     LIMIT 1";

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

    /// Verify, for a resume-mode start, the hub's newest non-deleted terminal row for the
    /// thread in `project_id` when `proof`'s CLI owns it or its stored owner is provably
    /// dead by `liveness`.
    ///
    /// The newest such row decides, and only then is its project checked: an older row
    /// never stands in for it. The row is locked, then confirmed under the lock to still be
    /// the newest with an owner `proof` may resume. The identity records that owner, which
    /// the resume rebind requires the row to still store.
    pub async fn from_cli_resume(
        pool: &Pool,
        hub_machine: Uuid,
        project_id: Uuid,
        source: SessionSource,
        external_id: &str,
        proof: ProvenCli,
        liveness: &dyn ProcessLiveness,
    ) -> anyhow::Result<Option<Self>> {
        if external_id.trim().is_empty() {
            return Ok(None);
        }
        pool.transaction(None, async |txn: &Transaction<'_>| {
            let Some(row) = newest_resumable_row(txn, hub_machine, source, external_id).await?
            else {
                return Ok(None);
            };
            if row.project_id != project_id {
                return Ok(None);
            }
            let identity = VerifiedSession {
                hub_machine,
                session_id: row.session_id,
                project_id,
                source,
                external_id: external_id.to_owned(),
                witness: Witness::CliClaim,
                resume_owner: None,
            };
            if !identity.lock_matching_row(txn).await? {
                return Ok(None);
            }
            let owner = newest_resumable_row(txn, hub_machine, source, external_id)
                .await?
                .filter(|newest| newest.session_id == identity.session_id)
                .and_then(|newest| {
                    resumable_by(newest.terminal_context.as_deref(), proof, liveness)
                });
            Ok(owner.map(|owner| VerifiedSession {
                resume_owner: Some(owner),
                ..identity
            }))
        })
        .await
    }
}

/// The thread's newest non-deleted terminal row on the hub, by the rebind's own query.
async fn newest_resumable_row(
    txn: &Transaction<'_>,
    hub_machine: Uuid,
    source: SessionSource,
    external_id: &str,
) -> anyhow::Result<Option<LiveRow>> {
    txn.query_opt(
        NEWEST_RESUMABLE,
        &[&hub_machine, &source.as_str(), &external_id],
    )
    .await?
    .map(|row| {
        Ok(LiveRow {
            session_id: row.try_get("id")?,
            project_id: row.try_get("project_id")?,
            terminal_context: row.try_get("terminal_context")?,
        })
    })
    .transpose()
}

/// The stored owner of a row `proof`'s CLI may resume: the CLI itself, by pid and start
/// time, or an owner `liveness` proves dead. A row with no stored owner is not resumable.
fn resumable_by(
    terminal_context: Option<&str>,
    proof: ProvenCli,
    liveness: &dyn ProcessLiveness,
) -> Option<ResumeOwner> {
    let context = terminal_context.and_then(|text| serde_json::from_str::<Value>(text).ok());
    let owner = ResumeOwner::stored_in(context.as_ref())?;
    let own = owner.parent_pid == proof.cli_pid()
        && owner
            .parent_create_time
            .is_some_and(|time| create_time_matches(proof.create_time(), time));
    (own || liveness.is_dead(owner.parent_pid, owner.parent_create_time)).then_some(owner)
}

/// The newest live row's session id, project id and stored terminal context.
struct LiveRow {
    session_id: Uuid,
    project_id: Uuid,
    terminal_context: Option<String>,
}

async fn newest_live_row(
    txn: &Transaction<'_>,
    hub_machine: Uuid,
    source: SessionSource,
    external_id: &str,
) -> anyhow::Result<Option<LiveRow>> {
    txn.query_opt(
        NEWEST_LIVE,
        &[
            &hub_machine,
            &source.as_str(),
            &external_id,
            &&LIVE_SESSION_STATUSES[..],
        ],
    )
    .await?
    .map(|row| {
        Ok(LiveRow {
            session_id: row.try_get("id")?,
            project_id: row.try_get("project_id")?,
            terminal_context: row.try_get("terminal_context")?,
        })
    })
    .transpose()
}

/// The thread's newest live terminal row on `hub_machine`, as a CLI-claim identity.
async fn newest_live(
    txn: &Transaction<'_>,
    hub_machine: Uuid,
    source: SessionSource,
    external_id: &str,
) -> anyhow::Result<Option<VerifiedSession>> {
    Ok(newest_live_row(txn, hub_machine, source, external_id)
        .await?
        .map(|row| VerifiedSession {
            hub_machine,
            session_id: row.session_id,
            project_id: row.project_id,
            source,
            external_id: external_id.to_owned(),
            witness: Witness::CliClaim,
            resume_owner: None,
        }))
}

/// Lock `identity`'s row, then confirm under the lock that it is still the thread's newest
/// live terminal row and that `proof`'s CLI owns it.
async fn confirm(
    txn: &Transaction<'_>,
    identity: &VerifiedSession,
    proof: ProvenCli,
) -> anyhow::Result<bool> {
    if !identity.lock_matching_row(txn).await? {
        return Ok(false);
    }
    let newest = newest_live_row(
        txn,
        identity.hub_machine,
        identity.source,
        &identity.external_id,
    )
    .await?;
    Ok(newest.is_some_and(|row| {
        row.session_id == identity.session_id && owned_by(row.terminal_context.as_deref(), proof)
    }))
}

/// Whether a stored terminal context names `proof`'s CLI as the row's owner: an integer
/// pid and a numeric start time within a second of the proof's.
fn owned_by(terminal_context: Option<&str>, proof: ProvenCli) -> bool {
    let context = match terminal_context.and_then(|text| serde_json::from_str(text).ok()) {
        Some(Value::String(text)) => serde_json::from_str(&text).ok(),
        other => other,
    };
    let field = |name| {
        context
            .as_ref()
            .and_then(|context: &Value| context.get(name))
    };
    let Some(pid) = field("parent_pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
    else {
        return false;
    };
    let cli = StartupPin {
        cli_pid: proof.cli_pid(),
        cli_create_time: proof.create_time(),
    };
    same_process(cli, pid, field("parent_create_time"))
}

#[cfg(test)]
mod tests;
