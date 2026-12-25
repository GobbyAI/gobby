//! Handoff marker transitions, ported from Python's `sessions/handoff.py` and
//! `sessions/handoff_retirement.py`.
//!
//! A transition that locks both rows locks the session row first. Each one replaces the whole
//! variables object, as Python's do.

use chrono::{DateTime, NaiveDateTime, Utc};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::handoff_records::{
    FoundWork, HandoffError, HandoffPayload, insert_compact_receipt, insert_record,
};
use crate::model::isoformat;
use crate::refs::python_uuid;

pub(crate) const PENDING: &str = "set_handoff_pending";
pub(crate) const GATE: &str = "context_compact_handoff_result";
pub(crate) const FAILED: &str = "failed_handoff_attempt";
pub(crate) const TURN_END: &str = "_handoff_turn_end_pending";
const PULL: &str = "handoff_pull_pending";
const FOUND_WORK: &str = "set_handoff_found_work";
pub(crate) const CONTINUE: &str = "handoff_compact_continue_pending";
const CLEAR_ATTEMPT: &str = "clear_attempt";
pub(crate) const FOUND_WORK_GATE: &str = "_found_work_gate_armed_at";
const STAGED_MARKERS: [&str; 4] = [PENDING, PULL, TURN_END, FOUND_WORK];
pub(crate) const NOT_DELIVERABLE: &str = "failed_not_deliverable";
const TURN_STATUSES: [&str; 4] = ["active", "idle", "paused", "waiting"];

pub(crate) type Variables = Map<String, Value>;

/// A handoff handed to the session that continues its work.
pub(crate) struct Delivered {
    pub markdown: String,
    pub found_work: Vec<FoundWork>,
    pub gate_armed: bool,
}

/// The stored variables, locked until the transaction ends. None without a row.
pub(crate) async fn lock_variables(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<Option<Variables>, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT variables FROM session_variables WHERE session_id = $1 FOR UPDATE",
            &[&session_id],
        )
        .await?;
    Ok(row.map(|row| match row.get::<_, Option<Value>>(0) {
        Some(Value::Object(variables)) => variables,
        _ => Variables::new(),
    }))
}

pub(crate) async fn store_variables(
    tx: &Transaction<'_>,
    session_id: Uuid,
    variables: Variables,
) -> Result<(), TransactionError> {
    tx.execute(
        "UPDATE session_variables SET variables = $2, updated_at = $3 WHERE session_id = $1",
        &[&session_id, &Value::Object(variables), &Utc::now()],
    )
    .await?;
    Ok(())
}

/// Holds the session row against other writers. Foreign key checks still pass.
pub(crate) async fn lock_session(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<bool, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT 1 FROM sessions WHERE id = $1 FOR NO KEY UPDATE",
            &[&session_id],
        )
        .await?;
    Ok(row.is_some())
}

/// Whether the marker is an object that names this attempt.
pub(crate) fn names_attempt(marker: Option<&Value>, attempt_id: &str) -> bool {
    text(marker, "attempt_id") == Some(attempt_id)
}

pub(crate) fn text<'v>(marker: Option<&'v Value>, field: &str) -> Option<&'v str> {
    marker?.get(field)?.as_str()
}

/// Removes the gate, and the continuation when it belongs to the attempt.
pub(crate) fn release_gate(variables: &mut Variables, attempt_id: &str) {
    variables.remove(GATE);
    if names_attempt(variables.get(CONTINUE), attempt_id) {
        variables.remove(CONTINUE);
    }
}

/// Whether the ladder still holds an entry open.
pub(crate) fn has_open_work(found_work: &[FoundWork]) -> bool {
    found_work.iter().any(|work| work.disposition != "fixed")
}

/// Latches found-work detection. A valid earlier time is kept.
pub(crate) fn arm_found_work_gate(variables: &mut Variables) {
    if !found_work_gate_is_armed(variables) {
        variables.insert(FOUND_WORK_GATE.to_owned(), json!(isoformat(&Utc::now())));
    }
}

pub(crate) fn found_work_gate_is_armed(variables: &Variables) -> bool {
    variables
        .get(FOUND_WORK_GATE)
        .and_then(Value::as_str)
        .is_some_and(|armed| {
            DateTime::parse_from_rfc3339(armed).is_ok()
                || NaiveDateTime::parse_from_str(armed, "%Y-%m-%dT%H:%M:%S%.f").is_ok()
        })
}

/// The failed marker that keeps a withdrawn attempt readable by its owner.
fn failed_marker(pending: &Value, found_work: Option<&Value>) -> Value {
    json!({
        "attempt_id": pending.get("attempt_id"),
        "handoff_record_id": pending.get("handoff_record_id"),
        "delivery_state": NOT_DELIVERABLE,
        "found_work": found_work,
    })
}

/// Stages the authored record, the session's handoff Markdown and the delivery markers
/// together. `turn_end` arms the turn-end bypass, which an idle in-process compact never
/// needs. Nothing is staged while a daemon stop holds the machine's handoff lock.
pub(crate) async fn stage(
    pool: &Pool,
    session_id: Uuid,
    attempt_id: &str,
    payload: &HandoffPayload,
    turn_end: bool,
    staging_closed: impl Fn(Uuid) -> bool,
) -> Result<Uuid, HandoffError> {
    pool.transaction(None, async |tx| -> Result<_, HandoffError> {
        let session = tx
            .query_opt(
                "SELECT handoff_markdown, status, machine_id FROM sessions
                 WHERE id = $1 FOR UPDATE",
                &[&session_id],
            )
            .await?
            .ok_or_else(|| HandoffError::Refused(format!("Session {session_id} not found")))?;
        let prior_markdown: Option<String> = session.get(0);
        let prior_status = session
            .get::<_, Option<String>>(1)
            .filter(|status| TURN_STATUSES.contains(&status.as_str()));
        let machine_id: Uuid = session.get(2);
        let open: bool = tx
            .query_one(
                "SELECT pg_try_advisory_xact_lock_shared(hashtextextended($1, 0))",
                &[&format!("gobby:handoff-shutdown:{machine_id}")],
            )
            .await?
            .get(0);
        if !open || staging_closed(machine_id) {
            return Err(HandoffError::Refused(
                "Daemon shutdown is in progress; retry set_handoff after restart. \
                 Nothing was staged."
                    .to_owned(),
            ));
        }
        let stored = lock_variables(tx, session_id).await?;
        let exists = stored.is_some();
        let mut variables = stored.unwrap_or_default();
        variables.remove(FAILED);

        let names = STAGED_MARKERS
            .into_iter()
            .filter(|name| turn_end || *name != TURN_END);
        let mut prior_markers = Variables::new();
        let mut missing_markers = Vec::new();
        for name in names {
            match variables.get(name) {
                Some(value) => {
                    prior_markers.insert(name.to_owned(), value.clone());
                }
                None => missing_markers.push(name),
            }
        }
        missing_markers.sort_unstable();
        let handoff_id = insert_record(tx, session_id, payload).await?;
        let pending = json!({
            "attempt_id": attempt_id,
            "clear_session": false,
            "created_at": isoformat(&Utc::now()),
            "handoff_record_id": handoff_id,
            "prior_handoff_markdown": prior_markdown,
            "prior_status": prior_status,
            "restore_state": {
                "prior_markers": prior_markers,
                "missing_markers": missing_markers,
            },
        });
        variables.insert(PENDING.to_owned(), pending);
        variables.insert(PULL.to_owned(), Value::Bool(true));
        // Always written, so this attempt cannot inherit an earlier attempt's list.
        variables.insert(FOUND_WORK.to_owned(), json!(payload.found_work));
        if turn_end {
            variables.insert(TURN_END.to_owned(), Value::Bool(true));
        }
        tx.execute(
            "UPDATE sessions SET handoff_markdown = $2, updated_at = $3 WHERE id = $1",
            &[&session_id, &payload.markdown, &Utc::now()],
        )
        .await?;
        if exists {
            store_variables(tx, session_id, variables).await?;
        } else {
            tx.execute(
                "INSERT INTO session_variables (session_id, variables, updated_at)
                 VALUES ($1, $2, $3)",
                &[&session_id, &Value::Object(variables), &Utc::now()],
            )
            .await?;
        }
        Ok(handoff_id)
    })
    .await
}

/// Ends the turn-end bypass of this attempt once its compact settles.
pub async fn clear_turn_end_pending(
    pool: &Pool,
    session_id: Uuid,
    attempt_id: &str,
) -> Result<bool, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let Some(mut variables) = lock_variables(tx, session_id).await? else {
            return Ok(false);
        };
        if !names_attempt(variables.get(PENDING), attempt_id)
            || variables.remove(TURN_END).is_none_or(|flag| flag.is_null())
        {
            return Ok(false);
        }
        store_variables(tx, session_id, variables).await?;
        Ok(true)
    })
    .await
    .map_err(DomainError::internal)
}

/// Withdraws an undelivered attempt from what its pending marker recorded at staging: the
/// earlier Markdown, markers and status come back, and the authored record is kept for its
/// owner. `failure_result` becomes the gate. Newer or delivered attempts are left alone.
pub async fn restore_staged_handoff(
    pool: &Pool,
    session_id: Uuid,
    attempt_id: &str,
    failure_result: Option<Value>,
) -> Result<bool, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        lock_session(tx, session_id).await?;
        let Some(variables) = lock_variables(tx, session_id).await? else {
            return Ok(false);
        };
        restore_staged_handoff_locked(
            tx,
            session_id,
            variables,
            attempt_id,
            failure_result.as_ref(),
            false,
        )
        .await
    })
    .await
    .map_err(DomainError::internal)
}

/// Restore with the session row and its variables already locked, in that order.
pub(crate) async fn restore_staged_handoff_locked(
    tx: &Transaction<'_>,
    session_id: Uuid,
    mut variables: Variables,
    attempt_id: &str,
    failure_result: Option<&Value>,
    preserve_foreign_markers: bool,
) -> Result<bool, TransactionError> {
    if !names_attempt(variables.get(PENDING), attempt_id) {
        return Ok(false);
    }
    let pending = variables.get(PENDING).cloned().unwrap_or_default();
    let Some(handoff_id) = text(Some(&pending), "handoff_record_id").and_then(python_uuid) else {
        return Ok(false);
    };
    if undelivered_markdown(tx, handoff_id, session_id)
        .await?
        .is_none()
    {
        return Ok(false);
    }
    let failed = failed_marker(&pending, variables.get(FOUND_WORK));
    let (mut prior_markers, missing_markers) = restore_state(&pending);
    for name in missing_markers {
        let newer = variables
            .get(&name)
            .is_some_and(|marker| marker.is_object() && !names_attempt(Some(marker), attempt_id));
        if !newer {
            variables.remove(&name);
        }
    }
    if preserve_foreign_markers {
        prior_markers.retain(|name, _| {
            text(variables.get(name), "attempt_id").is_none_or(|owner| owner == attempt_id)
        });
    }
    variables.extend(prior_markers);
    variables.insert(FAILED.to_owned(), failed);
    if let Some(result) = failure_result {
        variables.insert(GATE.to_owned(), result.clone());
    }
    tx.execute(
        "UPDATE sessions SET handoff_markdown = $2, updated_at = $3 WHERE id = $1",
        &[
            &session_id,
            &text(Some(&pending), "prior_handoff_markdown"),
            &Utc::now(),
        ],
    )
    .await?;
    if let Some(status) = text(Some(&pending), "prior_status") {
        end_handoff_wait(tx, session_id, status).await?;
    }
    store_variables(tx, session_id, variables).await?;
    Ok(true)
}

/// What staging replaced and what it added. A snapshot that names anything but a staged
/// marker, or names one twice, counts as no earlier markers.
fn restore_state(pending: &Value) -> (Variables, Vec<String>) {
    let snapshot = pending.get("restore_state");
    let prior = snapshot.and_then(|snapshot| snapshot.get("prior_markers"));
    let missing = snapshot.and_then(|snapshot| snapshot.get("missing_markers"));
    if let (Some(Value::Object(prior)), Some(Value::Array(missing))) = (prior, missing) {
        let staged = |name: &str| STAGED_MARKERS.contains(&name);
        let names: Option<Vec<String>> = missing
            .iter()
            .map(|name| name.as_str().map(str::to_owned))
            .collect();
        if let Some(names) = names
            && prior.keys().all(|name| staged(name))
            && names
                .iter()
                .all(|name| staged(name) && !prior.contains_key(name))
        {
            return (prior.clone(), names);
        }
    }
    (Variables::new(), STAGED_MARKERS.map(str::to_owned).to_vec())
}

/// Moves a session on only while it still waits for this handoff.
async fn end_handoff_wait(
    tx: &Transaction<'_>,
    session_id: Uuid,
    status: &str,
) -> Result<(), TransactionError> {
    tx.execute(
        "UPDATE sessions SET status = $2, updated_at = $3
         WHERE id = $1 AND status = 'awaiting_handoff'",
        &[&session_id, &status, &Utc::now()],
    )
    .await?;
    Ok(())
}

/// The session's authored Markdown while the record has no receipt, with the record locked.
async fn undelivered_markdown(
    tx: &Transaction<'_>,
    handoff_id: Uuid,
    session_id: Uuid,
) -> Result<Option<String>, TransactionError> {
    let row = tx
        .query_opt(
            "SELECT h.rendered_markdown FROM session_handoffs h
             WHERE h.id = $1 AND h.session_id = $2
               AND NOT EXISTS (SELECT 1 FROM session_handoff_deliveries d
                               WHERE d.handoff_id = h.id)
             FOR UPDATE OF h",
            &[&handoff_id, &session_id],
        )
        .await?;
    Ok(row.map(|row| row.get(0)))
}

/// Reads the owner's failed handoff. It stays undeliverable and gets no receipt.
pub(crate) async fn recover_failed(
    pool: &Pool,
    session_id: Uuid,
    attempt_id: &str,
) -> Result<Option<String>, TransactionError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        let variables = lock_variables(tx, session_id).await?.unwrap_or_default();
        let failed = variables.get(FAILED);
        if !names_attempt(failed, attempt_id)
            || text(failed, "delivery_state") != Some(NOT_DELIVERABLE)
        {
            return Ok(None);
        }
        match text(failed, "handoff_record_id").and_then(python_uuid) {
            Some(handoff_id) => undelivered_markdown(tx, handoff_id, session_id).await,
            None => Ok(None),
        }
    })
    .await
}

/// Delivers the session's pending compact handoff once.
pub(crate) async fn consume(
    pool: &Pool,
    session_id: Uuid,
) -> Result<Option<Delivered>, HandoffError> {
    pool.transaction(None, async |tx| -> Result<_, HandoffError> {
        if !lock_session(tx, session_id).await? {
            return Ok(None);
        }
        let Some(mut variables) = lock_variables(tx, session_id).await? else {
            return Ok(None);
        };
        let pending = variables.get(PENDING).cloned().unwrap_or_default();
        let (Some(false), Some(attempt_id), Some(handoff_id)) = (
            pending.get("clear_session").and_then(Value::as_bool),
            text(Some(&pending), "attempt_id").filter(|attempt| !attempt.is_empty()),
            text(Some(&pending), "handoff_record_id").and_then(python_uuid),
        ) else {
            return Ok(None);
        };
        let row = tx
            .query_opt(
                "SELECT rendered_markdown FROM session_handoffs
                 WHERE id = $1 AND session_id = $2",
                &[&handoff_id, &session_id],
            )
            .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        insert_compact_receipt(tx, handoff_id, attempt_id, session_id).await?;
        let found_work = FoundWork::from_marker(variables.get(FOUND_WORK));
        for name in STAGED_MARKERS {
            variables.remove(name);
        }
        let gate_armed = has_open_work(&found_work);
        if gate_armed {
            arm_found_work_gate(&mut variables);
        }
        let gate = variables.get(GATE);
        if names_attempt(gate, attempt_id)
            && gate.and_then(|gate| gate.get("readiness_unconfirmed")) == Some(&Value::Bool(true))
        {
            release_gate(&mut variables, attempt_id);
        }
        store_variables(tx, session_id, variables).await?;
        Ok(Some(Delivered {
            markdown: row.get(0),
            found_work,
            gate_armed,
        }))
    })
    .await
}

/// Disarms obsolete clear-handoff state. Authored records and receipts are kept.
pub async fn retire_legacy_clear_handoff(
    pool: &Pool,
    session_id: Uuid,
) -> Result<bool, DomainError> {
    pool.transaction(None, async |tx| -> Result<_, TransactionError> {
        lock_session(tx, session_id).await?;
        let Some(mut variables) = lock_variables(tx, session_id).await? else {
            return Ok(false);
        };
        let is_true = |value: Option<&Value>| value == Some(&Value::Bool(true));
        let clears =
            |marker: Option<&Value>| is_true(marker.and_then(|marker| marker.get("clear_session")));
        let pending = variables.get(PENDING).cloned();
        let clear_pending = clears(pending.as_ref());
        let clear_gate = clears(variables.get(GATE));
        let clear_marker = variables
            .remove(CLEAR_ATTEMPT)
            .is_some_and(|marker| !marker.is_null());
        let orphan_pull = !pending.as_ref().is_some_and(Value::is_object)
            && (is_true(variables.get(PULL)) || is_true(variables.get(TURN_END)));
        if !clear_pending && !clear_marker && !clear_gate && !orphan_pull {
            return Ok(false);
        }
        if clear_gate {
            variables.remove(GATE);
        }
        if orphan_pull {
            variables.remove(PULL);
            variables.remove(TURN_END);
        }
        if let Some(pending) = pending.filter(|_| clear_pending) {
            let failed = failed_marker(&pending, variables.get(FOUND_WORK));
            variables.insert(FAILED.to_owned(), failed);
            for name in [PENDING, GATE, PULL, TURN_END] {
                variables.remove(name);
            }
            let status = text(Some(&pending), "prior_status")
                .filter(|status| TURN_STATUSES.contains(status))
                .unwrap_or("active");
            end_handoff_wait(tx, session_id, status).await?;
        }
        store_variables(tx, session_id, variables).await?;
        Ok(true)
    })
    .await
    .map_err(DomainError::internal)
}

/// Retire all handoff state at a definitive fresh-session boundary.
pub(crate) async fn retire_session_handoff(
    pool: &Pool,
    session_id: Uuid,
) -> Result<(), DomainError> {
    pool.transaction(None, async |tx| {
        retire_session_handoff_in(tx, session_id).await
    })
    .await
    .map_err(DomainError::internal)
}

pub(crate) async fn retire_session_handoff_in(
    tx: &Transaction<'_>,
    session_id: Uuid,
) -> Result<(), TransactionError> {
    lock_session(tx, session_id).await?;
    let Some(mut variables) = lock_variables(tx, session_id).await? else {
        return Ok(());
    };
    if let Some(pending) = variables.get(PENDING).filter(|marker| marker.is_object()) {
        let failed = failed_marker(pending, variables.get(FOUND_WORK));
        variables.insert(FAILED.to_owned(), failed);
    }
    for key in [
        PENDING,
        GATE,
        PULL,
        TURN_END,
        CLEAR_ATTEMPT,
        "handoff_source",
        "compact_notification_started_at",
        CONTINUE,
    ] {
        variables.remove(key);
    }
    store_variables(tx, session_id, variables).await
}
