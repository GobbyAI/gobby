//! Storage boundary for ownership of a staged compact attempt.

use chrono::{DateTime, Utc};
use gobby_core::{
    domain_error::DomainError,
    postgres_pool::{Pool, Transaction, TransactionError},
    session_variables::{SessionVariableError, SessionVariableMutation},
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    handoff_reconcile::{
        NOTIFICATION, StoredTranscript, UNCONFIRMED, UNCONFIRMED_WINDOW, has_compact_boundary,
    },
    handoff_records::{HandoffError, insert_compact_receipt},
    handoff_stage::clear_queued_context_locked,
    handoff_state::{
        CONTINUE, FAILED, GATE, NOT_DELIVERABLE, PENDING, TURN_END, lock_session, lock_variables,
        names_attempt, release_gate, restore_staged_handoff_locked, store_variables, text,
    },
    refs::python_uuid,
    transcript_service::HubTranscripts,
};

#[derive(Clone, Copy)]
pub enum ClaimSite {
    AfterTool,
    Stop,
}

pub struct DeliveryClaim {
    pub session_id: Uuid,
    pub handoff_id: Uuid,
    pub attempt_id: String,
    pub dispatch_owner: Uuid,
    pub dispatch_started_at: DateTime<Utc>,
    pub reclaimed_dispatch_started_at: Option<DateTime<Utc>>,
}

impl DeliveryClaim {
    fn owns(&self, marker: &Value) -> bool {
        names_attempt(Some(marker), &self.attempt_id)
            && marker.get("clear_session").and_then(Value::as_bool) == Some(false)
            && text(Some(marker), "handoff_record_id").and_then(python_uuid)
                == Some(self.handoff_id)
            && text(Some(marker), "dispatch_owner").and_then(python_uuid)
                == Some(self.dispatch_owner)
            && dispatch_started_at(marker) == Some(self.dispatch_started_at)
    }

    pub async fn is_current(&self, pool: &Pool) -> Result<bool, DomainError> {
        pool.read_snapshot(async |tx| -> Result<_, TransactionError> {
            let Some(row) = tx
                .query_opt(
                    "SELECT variables -> $2::text FROM session_variables WHERE session_id = $1",
                    &[&self.session_id, &PENDING],
                )
                .await?
            else {
                return Ok(false);
            };
            let marker: Option<Value> = row.try_get(0)?;
            Ok(marker.as_ref().is_some_and(|marker| self.owns(marker)))
        })
        .await
        .map_err(DomainError::internal)
    }
}

fn dispatch_started_at(marker: &Value) -> Option<DateTime<Utc>> {
    text(Some(marker), "dispatch_started_at")?
        .parse::<DateTime<Utc>>()
        .ok()
}

fn armed_for(gate: Option<&Value>, attempt_id: &str) -> bool {
    names_attempt(gate, attempt_id)
        && gate.is_some_and(|gate| {
            gate["handoff_staged"] == true
                && gate["delivery_pending"] == true
                && gate["clear_session"] == false
        })
}

/// Persist continuation ownership before the command is submitted. Never
/// replace a marker belonging to another attempt or refresh a retried marker.
pub async fn prepare_compact_continuation(
    pool: &Pool,
    claim: &DeliveryClaim,
) -> Result<bool, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        if !lock_session(tx, claim.session_id).await? {
            return Ok(false);
        }
        let Some(mut variables) = lock_variables(tx, claim.session_id).await? else {
            return Ok(false);
        };
        if !variables
            .get(PENDING)
            .is_some_and(|marker| claim.owns(marker))
            || !armed_for(variables.get(GATE), &claim.attempt_id)
            || text(variables.get(FAILED), "attempt_id")
                .is_some_and(|attempt| attempt != claim.attempt_id)
        {
            return Ok(false);
        }
        if let Some(marker) = variables.get(CONTINUE).filter(|marker| !marker.is_null()) {
            return Ok(names_attempt(Some(marker), &claim.attempt_id));
        }
        variables.insert(
            CONTINUE.to_owned(),
            json!({"attempt_id": claim.attempt_id, "created_at": Utc::now()}),
        );
        store_variables(tx, claim.session_id, variables).await?;
        Ok(true)
    })
    .await
    .map_err(DomainError::internal)
}

/// Restore the staged snapshot only while this exact dispatch still owns it.
/// A committed receipt, a newer owner or a different gate wins this race.
pub async fn fail_staged_compact(
    pool: &Pool,
    claim: &DeliveryClaim,
    error_code: &str,
    reason: &str,
) -> Result<bool, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        if !lock_session(tx, claim.session_id).await? {
            return Ok(false);
        }
        let Some(mut variables) = lock_variables(tx, claim.session_id).await? else {
            return Ok(false);
        };
        if !variables
            .get(PENDING)
            .is_some_and(|marker| claim.owns(marker))
            || !armed_for(variables.get(GATE), &claim.attempt_id)
            || text(variables.get(FAILED), "attempt_id")
                .is_some_and(|attempt| attempt != claim.attempt_id)
        {
            return Ok(false);
        }
        if error_code != UNCONFIRMED && names_attempt(variables.get(CONTINUE), &claim.attempt_id) {
            variables.remove(CONTINUE);
        }
        let failure = json!({
            "compacted": false,
            "delivery_failed": true,
            "delivery_pending": false,
            "delivery_abandoned": false,
            "delivery_state": NOT_DELIVERABLE,
            "clear_session": false,
            "attempt_id": claim.attempt_id,
            "error_code": error_code,
            "reason": reason,
        });
        restore_staged_handoff_locked(
            tx,
            claim.session_id,
            variables,
            &claim.attempt_id,
            Some(&failure),
            true,
        )
        .await
    })
    .await
    .map_err(DomainError::internal)
}

pub enum CompactExpiry {
    DueAt(DateTime<Utc>),
    Released,
    Unchanged,
}

pub enum CompactRecovery {
    Dispatch {
        session_id: Uuid,
        attempt_id: String,
    },
    Expiry {
        session_id: Uuid,
        attempt_id: String,
    },
}

/// Scan only this daemon's machine. Workers recheck every marker under lock,
/// since a hook may have claimed or settled an attempt after the scan.
pub async fn compact_recovery_candidates(
    pool: &Pool,
    machine_id: Uuid,
    dispatch_owner: Uuid,
) -> Result<Vec<CompactRecovery>, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let rows = tx
            .query(
                "SELECT s.id,
                    CASE WHEN v.variables -> $2 -> 'clear_session' = 'false'::jsonb
                          AND v.variables -> $2 ->> 'dispatch_owner' IS DISTINCT FROM $3
                         THEN v.variables -> $2 ->> 'attempt_id' END,
                    CASE WHEN v.variables -> $4 ->> 'error_code' = $5
                          AND v.variables -> $4 -> 'delivery_failed' = 'true'::jsonb
                          AND NOT (v.variables ? $2)
                         THEN v.variables -> $4 ->> 'attempt_id' END
             FROM sessions s JOIN session_variables v ON v.session_id = s.id
             WHERE s.machine_id = $1 AND s.session_type = 'terminal'
               AND s.status NOT IN ('expired', 'deleted')
               AND (v.variables ? $2 OR v.variables -> $4 ->> 'error_code' = $5)",
                &[
                    &machine_id,
                    &PENDING,
                    &dispatch_owner.to_string(),
                    &GATE,
                    &UNCONFIRMED,
                ],
            )
            .await?;
        Ok(rows
            .into_iter()
            .filter_map(|row| {
                let session_id: Uuid = row.get(0);
                if let Some(attempt_id) = row.get::<_, Option<String>>(1) {
                    Some(CompactRecovery::Dispatch {
                        session_id,
                        attempt_id,
                    })
                } else {
                    row.get::<_, Option<String>>(2)
                        .map(|attempt_id| CompactRecovery::Expiry {
                            session_id,
                            attempt_id,
                        })
                }
            })
            .collect())
    })
    .await
    .map_err(DomainError::internal)
}

/// Release a delivered Codex attempt after readiness times out. Keep its receipt
/// and staged payload, and leave the operator a path through get_handoff.
pub async fn expire_codex_readiness(
    pool: &Pool,
    claim: &DeliveryClaim,
) -> Result<bool, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        if !lock_session(tx, claim.session_id).await? {
            return Ok(false);
        }
        let Some(mut variables) = lock_variables(tx, claim.session_id).await? else {
            return Ok(false);
        };
        if !variables
            .get(PENDING)
            .is_some_and(|marker| claim.owns(marker))
            || !names_attempt(variables.get(CONTINUE), &claim.attempt_id)
            || !armed_for(variables.get(GATE), &claim.attempt_id)
        {
            return Ok(false);
        }
        let receipt = tx
            .query_opt(
                "SELECT 1 FROM session_handoff_deliveries
             WHERE handoff_id = $1 AND attempt_id = $2 AND boundary_kind = 'compact'",
                &[&claim.handoff_id, &claim.attempt_id],
            )
            .await?;
        if receipt.is_none() {
            return Ok(false);
        }
        let Some(gate) = variables.get_mut(GATE).and_then(Value::as_object_mut) else {
            return Ok(false);
        };
        gate.extend(serde_json::Map::from_iter([
            ("delivery_failed".to_owned(), json!(true)),
            ("delivery_pending".to_owned(), json!(false)),
            ("attempt_pending".to_owned(), json!(false)),
            ("readiness_unconfirmed".to_owned(), json!(true)),
            ("error_code".to_owned(), json!(UNCONFIRMED)),
            (
                "reason".to_owned(),
                json!("Codex compact readiness timed out after delivery"),
            ),
            (
                "retry_guidance".to_owned(),
                json!("Call get_handoff to recover the delivered attempt."),
            ),
        ]));
        variables.remove(TURN_END);
        store_variables(tx, claim.session_id, variables).await?;
        tx.execute(
            "UPDATE sessions SET status = 'idle', updated_at = $2
             WHERE id = $1 AND source = 'codex' AND status = 'awaiting_handoff'",
            &[&claim.session_id, &Utc::now()],
        )
        .await?;
        Ok(true)
    })
    .await
    .map_err(DomainError::internal)
}

/// Releasing a manual Codex compact cannot retire a newly staged attempt or
/// another transition into the same status.
pub async fn release_codex_compact_wait(
    pool: &Pool,
    session_id: Uuid,
    awaiting_since: DateTime<Utc>,
    compacted: bool,
) -> Result<Option<String>, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let awaiting = tx
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND source = 'codex'
               AND status = 'awaiting_handoff' AND updated_at = $2 FOR UPDATE",
                &[&session_id, &awaiting_since],
            )
            .await?;
        if awaiting.is_none() {
            return Ok(None);
        }
        let mut variables = lock_variables(tx, session_id).await?.unwrap_or_default();
        if variables.contains_key(PENDING) {
            return Ok(None);
        }
        let attempt = if compacted {
            let gate = variables.get(GATE);
            text(variables.get(CONTINUE), "attempt_id")
                .or_else(|| {
                    text(
                        gate.filter(|gate| gate["error_code"] == UNCONFIRMED),
                        "attempt_id",
                    )
                })
                .map(str::to_owned)
        } else {
            None
        };
        let now = Utc::now();
        if let Some(attempt_id) = &attempt {
            let mut marker = variables
                .get(CONTINUE)
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            if text(variables.get(CONTINUE), "attempt_id").is_some_and(|owner| owner != attempt_id)
            {
                return Ok(None);
            }
            marker.insert("attempt_id".to_owned(), json!(attempt_id));
            marker.insert("created_at".to_owned(), json!(now));
            variables.insert(CONTINUE.to_owned(), Value::Object(marker));
            store_variables(tx, session_id, variables).await?;
        }
        tx.execute(
            "UPDATE sessions SET status = 'idle', updated_at = $2 WHERE id = $1",
            &[&session_id, &now],
        )
        .await?;
        Ok(attempt)
    })
    .await
    .map_err(DomainError::internal)
}

/// Evidence for resuming an attempt already claimed by a departed daemon.
pub enum RecoveredCompact {
    Receipt(Uuid),
    Boundary,
    PossiblySubmitted,
    Undispatched,
    Superseded,
}

pub async fn inspect_reclaimed_compact(
    pool: &Pool,
    claim: &DeliveryClaim,
    started: DateTime<Utc>,
    transcripts: Option<&HubTranscripts>,
) -> Result<RecoveredCompact, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let row = tx
            .query_opt(
                "SELECT status, machine_id, source, transcript_path, external_id FROM sessions
             WHERE id = $1 AND status NOT IN ('expired', 'deleted') FOR UPDATE",
                &[&claim.session_id],
            )
            .await?;
        let Some(row) = row else {
            return Ok(RecoveredCompact::Superseded);
        };
        let Some(variables) = lock_variables(tx, claim.session_id).await? else {
            return Ok(RecoveredCompact::Superseded);
        };
        if !variables
            .get(PENDING)
            .is_some_and(|marker| claim.owns(marker))
        {
            return Ok(RecoveredCompact::Superseded);
        }
        let received = tx
            .query_opt(
                "SELECT continuation_session_id FROM session_handoff_deliveries
             WHERE handoff_id = $1 AND attempt_id = $2 AND boundary_kind = 'compact'",
                &[&claim.handoff_id, &claim.attempt_id],
            )
            .await?;
        if let Some(received) = received {
            return Ok(RecoveredCompact::Receipt(received.get(0)));
        }
        let continuation = variables
            .get(CONTINUE)
            .filter(|marker| names_attempt(Some(marker), &claim.attempt_id));
        let boundary_since = text(continuation, "created_at")
            .and_then(|created| created.parse::<DateTime<Utc>>().ok())
            .unwrap_or(started);
        if has_compact_boundary(
            variables.get(NOTIFICATION),
            StoredTranscript::from_row(&row, 1),
            boundary_since,
            boundary_since + UNCONFIRMED_WINDOW,
            transcripts,
        )
        .await
        {
            return Ok(RecoveredCompact::Boundary);
        }
        if row.get::<_, String>(0) == "awaiting_handoff" || continuation.is_some() {
            return Ok(RecoveredCompact::PossiblySubmitted);
        }
        Ok(RecoveredCompact::Undispatched)
    })
    .await
    .map_err(DomainError::internal)
}

/// Release an unconfirmed retry gate at the end of its reconciliation window.
/// Keep the authored payload recoverable and preserve any timely proof.
pub async fn expire_unconfirmed_compact(
    pool: &Pool,
    session_id: Uuid,
    attempt_id: &str,
    now: DateTime<Utc>,
    transcripts: Option<&HubTranscripts>,
) -> Result<CompactExpiry, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let session = tx
            .query_opt(
                "SELECT machine_id, source, transcript_path, external_id FROM sessions
             WHERE id = $1 AND status NOT IN ('expired', 'deleted') FOR UPDATE",
                &[&session_id],
            )
            .await?;
        let Some(session) = session else {
            return Ok(CompactExpiry::Unchanged);
        };
        let Some(mut variables) = lock_variables(tx, session_id).await? else {
            return Ok(CompactExpiry::Unchanged);
        };
        let (failed, gate) = (variables.get(FAILED), variables.get(GATE));
        if !names_attempt(failed, attempt_id)
            || text(failed, "delivery_state") != Some(NOT_DELIVERABLE)
            || !names_attempt(gate, attempt_id)
            || text(gate, "error_code") != Some(UNCONFIRMED)
            || !gate.is_some_and(|gate| {
                gate["delivery_failed"] == true && gate["clear_session"] == false
            })
            || variables.contains_key(PENDING)
        {
            return Ok(CompactExpiry::Unchanged);
        }
        let Some(handoff_id) = text(failed, "handoff_record_id").and_then(python_uuid) else {
            return Ok(CompactExpiry::Unchanged);
        };
        let record = tx
            .query_opt(
                "SELECT h.authored_at FROM session_handoffs h
             WHERE h.id = $1 AND h.session_id = $2
               AND NOT EXISTS (SELECT 1 FROM session_handoff_deliveries d WHERE d.handoff_id = h.id)
             FOR UPDATE OF h",
                &[&handoff_id, &session_id],
            )
            .await?;
        let Some(record) = record else {
            return Ok(CompactExpiry::Unchanged);
        };
        let authored: DateTime<Utc> = record.get(0);
        let deadline = authored + UNCONFIRMED_WINDOW;
        if now < deadline {
            return Ok(CompactExpiry::DueAt(deadline));
        }
        if has_compact_boundary(
            variables.get(NOTIFICATION),
            StoredTranscript::from_row(&session, 0),
            authored,
            deadline,
            transcripts,
        )
        .await
        {
            return Ok(CompactExpiry::Unchanged);
        }
        release_gate(&mut variables, attempt_id);
        store_variables(tx, session_id, variables).await?;
        Ok(CompactExpiry::Released)
    })
    .await
    .map_err(DomainError::internal)
}

/// Claim once per daemon process across Stop and AfterTool. Stop may recover the
/// gate when AfterTool never published it. A dead owner's start time is preserved
/// so recovery can distinguish a command already in flight from a fresh dispatch.
pub async fn claim_staged_compact(
    pool: &Pool,
    session_id: Uuid,
    attempt_id: &str,
    dispatch_owner: Uuid,
    site: ClaimSite,
) -> Result<Option<DeliveryClaim>, DomainError> {
    if attempt_id.is_empty() || dispatch_owner.is_nil() {
        return Ok(None);
    }
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let live = tx
            .query_opt(
                "SELECT 1 FROM sessions WHERE id = $1 AND session_type = 'terminal'
               AND status NOT IN ('expired', 'deleted') FOR UPDATE",
                &[&session_id],
            )
            .await?;
        if live.is_none() {
            return Ok(None);
        }
        let Some(mut variables) = lock_variables(tx, session_id).await? else {
            return Ok(None);
        };
        let mut marker = variables.get(PENDING).cloned().unwrap_or_default();
        if !names_attempt(Some(&marker), attempt_id) || marker["clear_session"] != false {
            return Ok(None);
        }
        let Some(handoff_id) = text(Some(&marker), "handoff_record_id").and_then(python_uuid)
        else {
            return Ok(None);
        };
        let record = tx
            .query_opt(
                "SELECT 1 FROM session_handoffs WHERE id = $1 AND session_id = $2",
                &[&handoff_id, &session_id],
            )
            .await?;
        if record.is_none() {
            return Ok(None);
        }
        let started = marker
            .get("dispatch_started_at")
            .filter(|value| !value.is_null());
        if started.is_some()
            && text(Some(&marker), "dispatch_owner").and_then(python_uuid) == Some(dispatch_owner)
        {
            return Ok(None);
        }
        let reclaimed_dispatch_started_at = dispatch_started_at(&marker);
        if started.is_some() && reclaimed_dispatch_started_at.is_none() {
            return Ok(None);
        }
        let gate = variables.get(GATE);
        if gate.is_none_or(Value::is_null) && matches!(site, ClaimSite::Stop) {
            variables.insert(
                GATE.to_owned(),
                json!({
                    "handoff_staged": true,
                    "delivery_pending": true,
                    "attempt_id": attempt_id,
                    "clear_session": false,
                }),
            );
        } else if !armed_for(gate, attempt_id) {
            return Ok(None);
        }
        let dispatch_started_at = Utc::now();
        marker["dispatch_started_at"] = json!(dispatch_started_at);
        marker["dispatch_owner"] = json!(dispatch_owner);
        variables.insert(PENDING.to_owned(), marker);
        store_variables(tx, session_id, variables).await?;
        Ok(Some(DeliveryClaim {
            session_id,
            handoff_id,
            attempt_id: attempt_id.to_owned(),
            dispatch_owner,
            dispatch_started_at,
            reclaimed_dispatch_started_at,
        }))
    })
    .await
    .map_err(DomainError::internal)
}

/// Lock the authored session before its variables, in the same order as restore
/// and consume. Lock the boundary's continuation session too when it differs. The lock admits
/// foreign key checks, which take the same rows in any order (#27260).
async fn lock_receipt_sessions(
    tx: &Transaction<'_>,
    authored: Uuid,
    continuation: Uuid,
) -> Result<bool, TransactionError> {
    let rows = tx
        .query(
            "SELECT id FROM sessions WHERE id IN ($1, $2) ORDER BY id FOR NO KEY UPDATE",
            &[&authored, &continuation],
        )
        .await?;
    Ok(rows.len() == if authored == continuation { 1 } else { 2 })
}

/// Write only for the still-owned attempt, making the receipt mutually exclusive
/// with timeout restoration. Identical receipts succeed idempotently.
pub async fn receipt_staged_compact(
    pool: &Pool,
    claim: &DeliveryClaim,
    continuation_session_id: Uuid,
) -> Result<bool, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, HandoffError> {
        if !lock_receipt_sessions(tx, claim.session_id, continuation_session_id).await? {
            return Ok(false);
        }
        let Some(variables) = lock_variables(tx, claim.session_id).await? else {
            return Ok(false);
        };
        if !variables
            .get(PENDING)
            .is_some_and(|marker| claim.owns(marker))
        {
            return Ok(false);
        }
        let record = tx
            .query_opt(
                "SELECT id FROM session_handoffs WHERE id = $1 AND session_id = $2 FOR UPDATE",
                &[&claim.handoff_id, &claim.session_id],
            )
            .await?;
        if record.is_none() {
            return Ok(false);
        }
        insert_compact_receipt(
            tx,
            claim.handoff_id,
            &claim.attempt_id,
            continuation_session_id,
        )
        .await?;
        Ok(true)
    })
    .await
    .map_err(DomainError::from)
}

/// Apply success cleanup while this exact dispatch still owns the record. A
/// later attempt must retain its turn-end flag and any newly queued context.
pub async fn settle_confirmed_compact(
    pool: &Pool,
    claim: &DeliveryClaim,
) -> Result<(), DomainError> {
    // Ledger writers take the variable lock and then the row, so this takes both in that order.
    let variable_lock = SessionVariableMutation {
        session_id: claim.session_id,
    };
    pool.transaction(
        Some(&variable_lock),
        async |tx| -> Result<_, SessionVariableError> {
            let session = tx
                .query_opt(
                    "SELECT source FROM sessions WHERE id = $1 FOR UPDATE",
                    &[&claim.session_id],
                )
                .await?;
            let Some(session) = session else {
                return Ok(());
            };
            let Some(mut variables) = lock_variables(tx, claim.session_id).await? else {
                return Ok(());
            };
            if !variables
                .get(PENDING)
                .is_some_and(|marker| claim.owns(marker))
            {
                return Ok(());
            }
            let confirmed = tx
                .query_opt(
                    "SELECT 1 FROM session_handoff_deliveries
             WHERE handoff_id = $1 AND attempt_id = $2 AND boundary_kind = 'compact'",
                    &[&claim.handoff_id, &claim.attempt_id],
                )
                .await?;
            if confirmed.is_none() {
                return Ok(());
            }
            if variables
                .remove(TURN_END)
                .is_some_and(|flag| !flag.is_null())
            {
                store_variables(tx, claim.session_id, variables).await?;
            }
            if session.get::<_, String>(0) == "grok" {
                clear_queued_context_locked(tx, claim.session_id).await?;
            }
            Ok(())
        },
    )
    .await
    .map_err(DomainError::internal)
}
