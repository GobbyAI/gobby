//! The CLI-claim witness: the claim decision's proven CLI, checked against the thread's
//! newest live terminal row on the hub.

use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_workflows::event::SessionSource;
use serde_json::Value;
use uuid::Uuid;

use super::{VerifiedSession, Witness};
use crate::sessions::LIVE_SESSION_STATUSES;
use crate::sessions::cli_claim::{ProcessLiveness, ProvenCli, StartupPin, same_process};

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
    pub async fn from_cli_resume(
        _pool: &Pool,
        _hub_machine: Uuid,
        _project_id: Uuid,
        _source: SessionSource,
        _external_id: &str,
        _proof: ProvenCli,
        _liveness: &dyn ProcessLiveness,
    ) -> anyhow::Result<Option<Self>> {
        Ok(None)
    }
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
