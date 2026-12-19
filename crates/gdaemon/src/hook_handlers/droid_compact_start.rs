//! Dormant owner for an admitted Droid compact SessionStart.

use gobby_core::{
    postgres_pool::Pool,
    session_variables::{SessionVariableMutation, mutate_in},
};
use gobby_ingress::seams::HandlerError;
use gobby_sessions::hook_rows::{
    HookLaunchRotation, HookLaunchRowKind, HookMutationScope, HookRows,
};
use gobby_sessions::mutate::SessionLock;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use serde_json::Value;
use uuid::Uuid;

const COMPACT_MARKER: &str = "handoff_source";

/// The authenticated caller or launch witness resolved the canonical row.
/// Values selected solely by reported IDs do not constitute a witness.
#[derive(Clone, Copy)]
pub struct DroidCompactWitness<'a> {
    pub session_id: Uuid,
    pub previous_external_id: &'a str,
}

/// Values supplied by the admission and transcript owners for one delivery.
pub struct DroidCompactStart<'a> {
    pub scope: HookMutationScope,
    pub witness: Option<DroidCompactWitness<'a>>,
    pub accepted_transcript_path: Option<&'a str>,
}

/// Returns whether the canonical session accepted the compact transition.
/// The composer supplies the transaction pool shared by the launch row owner.
pub async fn droid_compact_start(
    event: &HookEvent,
    input: DroidCompactStart<'_>,
    pool: &Pool,
    rows: &HookRows<'_>,
) -> Result<bool, HandlerError> {
    let Some(witness) = input.witness else {
        return Ok(false);
    };
    let observed = event.session_id.trim();
    if event.event_type != HookEventType::SessionStart
        || event.source != SessionSource::Droid
        || observed.is_empty()
        || witness.previous_external_id.is_empty()
        || witness.previous_external_id == observed
    {
        return Ok(false);
    }

    let session_id = witness.session_id;
    let scope = input.scope;
    let source = SessionSource::Droid.as_str();
    // The rotation moves the row onto the observed thread, so it takes that thread's
    // registration lock (priority 600) before the variable lock (950): gcore refuses a
    // lower-priority lock after a higher one. The rotation's own acquire is then a no-op.
    let registration = SessionLock::Registration {
        external_id: observed,
        source,
        session_type: "terminal",
    };
    let refresh = pool
        .transaction(Some(&registration), async |tx| {
            tx.acquire_lock(&SessionVariableMutation { session_id })
                .await?;
            let Some(refresh) = rows
                .rotate_launch_in(
                    tx,
                    HookLaunchRotation {
                        session_id,
                        scope,
                        source,
                        kind: HookLaunchRowKind::Terminal,
                        previous_external_id: witness.previous_external_id,
                        observed_external_id: observed,
                    },
                )
                .await?
            else {
                return Ok(None);
            };

            let updated = tx
                .execute(
                    "UPDATE sessions
                     SET transcript_path = COALESCE($6, transcript_path),
                         transcript_processed = FALSE, status = 'active',
                         last_activity = CURRENT_TIMESTAMP, updated_at = CURRENT_TIMESTAMP
                     WHERE id = $1 AND machine_id = $2 AND project_id = $3
                       AND source = $4 AND external_id = $5 AND session_type = 'terminal'",
                    &[
                        &session_id,
                        &scope.machine_id,
                        &scope.project_id,
                        &source,
                        &observed,
                        &input.accepted_transcript_path,
                    ],
                )
                .await?;
            anyhow::ensure!(
                updated == 1,
                "the compact session changed during settlement"
            );
            mutate_in(tx, session_id, &[COMPACT_MARKER], false, |variables| {
                let compact =
                    variables.get(COMPACT_MARKER).and_then(Value::as_str) == Some("compact");
                if compact {
                    variables.remove(COMPACT_MARKER);
                }
                ((), compact)
            })
            .await?;
            Ok::<_, anyhow::Error>(Some(refresh))
        })
        .await
        .map_err(|_| HandlerError::Handler {
            message: "Could not settle Droid compact session start".into(),
        })?;
    let Some(refresh) = refresh else {
        return Ok(false);
    };
    rows.apply_cache_refresh(refresh).await;
    Ok(true)
}

#[cfg(test)]
#[path = "droid_compact_start/tests.rs"]
mod tests;
