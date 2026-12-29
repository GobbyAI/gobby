//! Hub storage for admitted delivery receipts.
//!
//! The native counterpart of `src/gobby/storage/hook_receipts.py` behind the
//! `pipeline::receipt::ReceiptPreparation` owner port, with the carry-forward,
//! skip-empty and session rules of `src/gobby/hooks/receipt_redelivery.py`.

use std::sync::Arc;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use gobby_core::{
    hook_ledger::EpochScope,
    postgres_pool::{Pool, Transaction},
    route_family::BoxFut,
};
use gobby_sessions::hook_rows::{HookMutationScope, start_mark::clear_start};
use gobby_workflows::engine::receipt_effects::StagedEffects;
use serde_json::Value;
use uuid::Uuid;

use crate::adapters::agy::FORCE_CONTINUE_LIMIT;
use crate::handlers::agent::grok_pending::owner::is_mailbox_component;
use crate::pipeline::{
    DispatchError,
    receipt::{AgyTurnBudget, PreparedReceipt, ReceiptPreparation, ReceiptRequest},
};
use crate::seams::HandlerError;
use crate::sessions::verified_identity::VerifiedSession;

/// Wall-clock source for the redelivery grace and transition timestamps.
pub type Clock = Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>;

/// A `prepared` receipt younger than this still has its acknowledgement in flight
/// (`HOOK_RECEIPT_REDELIVERY_GRACE`), so the next delivery does not presume it lost.
const REDELIVERY_GRACE: TimeDelta = TimeDelta::seconds(15);

#[derive(Clone, Copy)]
enum ReceiptAuthority<'a> {
    Verified(&'a VerifiedSession),
    Replay(Uuid, HookMutationScope),
    Mailbox(
        Uuid,
        HookMutationScope,
        &'a (dyn Fn() -> bool + Send + Sync),
    ),
}

#[derive(Debug)]
struct ReplayScopeChanged;

impl std::fmt::Display for ReplayScopeChanged {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("the bound hook session changed before receipt preparation")
    }
}

impl std::error::Error for ReplayScopeChanged {}

impl ReceiptAuthority<'_> {
    fn session(self) -> Uuid {
        match self {
            Self::Verified(identity) => identity.session_id(),
            Self::Replay(session, _) | Self::Mailbox(session, ..) => session,
        }
    }

    async fn lock(self, tx: &Transaction<'_>) -> anyhow::Result<bool> {
        match self {
            Self::Verified(identity) => identity.lock_matching_row(tx).await,
            Self::Replay(session, scope) | Self::Mailbox(session, scope, _) => {
                if tx
                    .query_opt(
                        "SELECT 1 FROM sessions WHERE id = $1 AND machine_id = $2
                     AND project_id = $3 FOR UPDATE",
                        &[&session, &scope.machine_id, &scope.project_id],
                    )
                    .await?
                    .is_none()
                {
                    return Err(ReplayScopeChanged.into());
                }
                Ok(true)
            }
        }
    }
}

/// Prepares delivery receipts in the hub's `hook_receipt_effects` and
/// `hook_force_continue_budgets` tables.
pub struct HubReceiptPreparation {
    pool: Arc<Pool>,
    clock: Clock,
}

impl HubReceiptPreparation {
    pub fn new(pool: Arc<Pool>, clock: Clock) -> Self {
        Self { pool, clock }
    }

    /// Prepare a receipt for an unbound delivery with independently verified authority.
    pub async fn prepare_unbound(
        &self,
        request: ReceiptRequest<'_>,
        identity: Option<&VerifiedSession>,
    ) -> Result<Option<PreparedReceipt>, DispatchError> {
        let Some(identity) = identity else {
            return Ok(None);
        };
        self.prepare_request(request, Some(ReceiptAuthority::Verified(identity)))
            .await
            .map(|(receipt, _)| receipt)
    }

    async fn prepare_request(
        &self,
        request: ReceiptRequest<'_>,
        authority: Option<ReceiptAuthority<'_>>,
    ) -> Result<(Option<PreparedReceipt>, bool), DispatchError> {
        let Some(session_id) = receipt_session_id(request.session_id) else {
            return Ok((None, false));
        };
        if let Some(identity) = authority
            && (request.scope != EpochScope::Local
                || request.envelope_id.is_empty()
                || session_id != identity.session().to_string())
        {
            if matches!(identity, ReceiptAuthority::Replay(..)) {
                return Err(DispatchError::CallerScopeRefused);
            }
            return Ok((None, false));
        }

        self.prepare_receipt(&session_id, request, (self.clock)(), authority)
            .await
            .map_err(store_error)
    }

    /// Move the session's newest undelivered receipt onto `envelope_id` within receipt
    /// preparation and return its stored payload.
    async fn carry_forward(
        txn: &Transaction<'_>,
        session_id: &str,
        envelope_id: &str,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<String>> {
        if envelope_id.starts_with("live-") {
            return Ok(None);
        }
        let at = timestamp(now);
        let grace = timestamp(now - REDELIVERY_GRACE);
        let Some(candidate) = txn
            .query_opt(
                "SELECT receipt_id::text, state FROM hook_receipt_effects
                         WHERE session_id = $1::text::uuid
                           AND NOT starts_with(original_envelope_id, 'live-')
                           AND (state = 'released'
                                OR (state = 'prepared' AND transition_at < $2::text::timestamptz))
                           AND current_envelope_id <> $3
                           AND NOT EXISTS (
                               SELECT 1 FROM hook_receipt_effects AS active
                               WHERE active.session_id = $1::text::uuid
                                 AND active.current_envelope_id = $3
                                 AND active.state IN ('prepared', 'acknowledged')
                           )
                         ORDER BY created_at DESC, receipt_id DESC
                         LIMIT 1 FOR UPDATE SKIP LOCKED",
                &[&session_id, &grace, &envelope_id],
            )
            .await?
        else {
            return Ok(None);
        };
        let receipt_id: String = candidate.try_get(0)?;
        let state: String = candidate.try_get(1)?;
        if state == "prepared" {
            let released = txn
                .query_opt(
                    "UPDATE hook_receipt_effects
                             SET state = 'released', transition_at = $1::text::timestamptz
                             WHERE receipt_id = $2::text::uuid AND state = 'prepared'
                             RETURNING receipt_id",
                    &[&at, &receipt_id],
                )
                .await?;
            if released.is_none() {
                return Ok(None);
            }
        }
        let carried = txn
            .query_opt(
                "UPDATE hook_receipt_effects
                         SET state = 'prepared', current_envelope_id = $1,
                             delivery_generation = delivery_generation + 1,
                             staged_payload = CASE
                                 WHEN jsonb_typeof(staged_payload) = 'object'
                                 THEN staged_payload - 'step_transition_notice_ids'
                                 ELSE staged_payload END,
                             transition_at = $2::text::timestamptz
                         WHERE receipt_id = $3::text::uuid AND state = 'released'
                         RETURNING staged_payload::text",
                &[&envelope_id, &at, &receipt_id],
            )
            .await?;
        Ok(carried.map(|row| row.try_get(0)).transpose()?)
    }

    /// Check receipt authority, carry or prepare a receipt, and update any AGY turn budget
    /// in one transaction under the pool's write fence.
    async fn prepare_receipt(
        &self,
        session_id: &str,
        request: ReceiptRequest<'_>,
        now: DateTime<Utc>,
        authority: Option<ReceiptAuthority<'_>>,
    ) -> anyhow::Result<(Option<PreparedReceipt>, bool)> {
        let envelope_id = request.envelope_id;
        let budget = request.agy_turn_budget.filter(|_| {
            request.scope == EpochScope::Local
                && !envelope_id.is_empty()
                && !matches!(authority, Some(ReceiptAuthority::Replay(..)))
        });
        let at = timestamp(now);
        self.pool
            .transaction(None, async |txn: &Transaction<'_>| -> anyhow::Result<_> {
                // Its variable lock comes ahead of the session row and the receipts.
                if let Some(until) = request.finished_start {
                    clear_start(txn, Uuid::parse_str(session_id)?, until).await?;
                }
                if let Some(identity) = authority
                    && !identity.lock(txn).await?
                {
                    return Ok((None, false));
                }
                if budget.is_some() {
                    // A first start or charge may have no budget row to lock yet.
                    txn.query_one(
                        "SELECT pg_advisory_xact_lock(hashtextextended('agy:turn:' || $1::text, 0))",
                        &[&session_id],
                    )
                    .await?;
                }
                let stored = Self::carry_forward(txn, session_id, envelope_id, now).await?;
                let payload = staged_payload(stored.as_deref(), request.staged_effects)?;
                let payload = payload.as_deref();
                let mut without_mailbox = None;
                let mut mailbox_accepted = false;
                if let Some(ReceiptAuthority::Mailbox(_, _, open)) = authority {
                    let mut effects = stored_effects(payload.unwrap_or("{}"))?;
                    let message_ids = effects
                        .pending_message_ids
                        .as_ref()
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(Value::as_str)
                        .collect::<Vec<_>>();
                    let conflict = txn
                        .query_one(
                            "SELECT EXISTS (SELECT 1 FROM hook_receipt_effects
                         WHERE session_id = $1::text::uuid AND current_envelope_id <> $2
                           AND state IN ('prepared', 'released')
                           AND (staged_payload -> 'pending_message_ids') ?| $3::text[])",
                            &[&session_id, &envelope_id, &message_ids],
                        )
                        .await?
                        .try_get::<_, bool>(0)?;
                    mailbox_accepted = !conflict && !message_ids.is_empty() && open();
                    if !mailbox_accepted {
                        clear_mailbox_effects(&mut effects);
                        without_mailbox = Some(
                            (effects != StagedEffects::default())
                                .then(|| serde_json::to_string(&effects))
                                .transpose()?,
                        );
                    }
                }
                let payload = without_mailbox.as_ref().map_or(payload, Option::as_deref);
                let existing = txn
                    .query_opt(
                        "SELECT receipt_id::text, original_envelope_id, delivery_generation, state,
                                staged_payload -> 'step_transition_notice_ids' IS NOT NULL,
                                (staged_payload -> 'step_transition_notice_ids') IS DISTINCT FROM
                                    ($3::text::jsonb -> 'step_transition_notice_ids')
                         FROM hook_receipt_effects
                         WHERE current_envelope_id = $1 AND session_id = $2::text::uuid
                           AND state IN ('prepared', 'acknowledged')
                         ORDER BY created_at ASC LIMIT 1 FOR UPDATE",
                        &[&envelope_id, &session_id, &payload],
                    )
                    .await?;
                if let Some(existing) = existing {
                    let receipt_id: String = existing.try_get(0)?;
                    let original: String = existing.try_get(1)?;
                    let count = if let Some(budget) = budget
                        && stored.is_some()
                    {
                        apply_turn_budget(
                            txn,
                            session_id,
                            envelope_id,
                            &at,
                            budget,
                            original != envelope_id,
                        )
                        .await?
                    } else {
                        None
                    };
                    let state: String = existing.try_get(3)?;
                    let has_notice_ids: bool = existing.try_get(4)?;
                    let changed_notice_ids: bool = existing.try_get(5)?;
                    // A carrier generation can acknowledge only the notice IDs it represented.
                    let generation = if state == "prepared" && (payload.is_some() || has_notice_ids)
                    {
                        txn.query_one(
                            "UPDATE hook_receipt_effects
                             SET staged_payload = COALESCE($1::text::jsonb,
                                     staged_payload - 'step_transition_notice_ids'),
                                 delivery_generation = delivery_generation + $3::boolean::int,
                                 transition_at = CASE WHEN $3::boolean
                                     THEN $4::text::timestamptz ELSE transition_at END
                             WHERE receipt_id = $2::text::uuid
                             RETURNING delivery_generation",
                            &[&payload, &receipt_id, &changed_notice_ids, &at],
                        )
                        .await?
                        .try_get(0)?
                    } else {
                        existing.try_get(2)?
                    };
                    let prepared = receipt(receipt_id, original, generation, count)?;
                    return Ok((Some(prepared), mailbox_accepted && state == "prepared"));
                }
                if request.skip_empty_receipt && payload.is_none() && budget.is_none() {
                    return Ok((None, false));
                }
                let count = match budget {
                    Some(budget) => {
                        apply_turn_budget(txn, session_id, envelope_id, &at, budget, false).await?
                    }
                    None => None,
                };
                let inserted = txn
                    .query_one(
                        "INSERT INTO hook_receipt_effects
                           (receipt_id, original_envelope_id, current_envelope_id, session_id,
                            delivery_generation, state, staged_payload, transition_at, created_at)
                         VALUES (gen_random_uuid(), $1, $1, $2::text::uuid, 1, 'prepared',
                                 $3::text::jsonb, $4::text::timestamptz, $4::text::timestamptz)
                         RETURNING receipt_id::text",
                        &[&envelope_id, &session_id, &payload.unwrap_or("{}"), &at],
                    )
                    .await?;
                let prepared = receipt(inserted.try_get(0)?, envelope_id.to_owned(), 1, count)?;
                Ok((Some(prepared), mailbox_accepted))
            })
            .await
    }
}

impl ReceiptPreparation for HubReceiptPreparation {
    fn prepare<'a>(
        &'a self,
        request: ReceiptRequest<'a>,
    ) -> BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>> {
        Box::pin(async move {
            self.prepare_request(request, None)
                .await
                .map(|(receipt, _)| receipt)
        })
    }

    fn prepare_replay<'a>(
        &'a self,
        request: ReceiptRequest<'a>,
        (session, scope): (Uuid, HookMutationScope),
    ) -> BoxFut<'a, Result<Option<PreparedReceipt>, DispatchError>> {
        Box::pin(async move {
            self.prepare_request(request, Some(ReceiptAuthority::Replay(session, scope)))
                .await
                .map(|(receipt, _)| receipt)
        })
    }

    fn prepare_mailbox<'a>(
        &'a self,
        request: ReceiptRequest<'a>,
        (session, scope): (Uuid, HookMutationScope),
        open: &'a (dyn Fn() -> bool + Send + Sync),
    ) -> BoxFut<'a, Result<(Option<PreparedReceipt>, bool), DispatchError>> {
        Box::pin(self.prepare_request(
            request,
            Some(ReceiptAuthority::Mailbox(session, scope, open)),
        ))
    }
}

/// Reserve budget only for a new original envelope. The caller holds the session's
/// budget lock until the ordinary receipt or the private marker commits.
async fn apply_turn_budget(
    txn: &Transaction<'_>,
    session_id: &str,
    envelope_id: &str,
    at: &str,
    budget: AgyTurnBudget,
    carried: bool,
) -> anyhow::Result<Option<i32>> {
    let seen = txn
        .query_one(
            "SELECT EXISTS (SELECT 1 FROM hook_receipt_effects
             WHERE session_id = $1::text::uuid AND original_envelope_id = $2)",
            &[&session_id, &envelope_id],
        )
        .await?
        .try_get::<_, bool>(0)?;
    if seen {
        return Ok(None);
    }

    if carried {
        // The older receipt retains its original ID. This row records the new delivery
        // but cannot be selected as a current carrier or as an undelivered receipt.
        txn.execute(
            "INSERT INTO hook_receipt_effects
               (receipt_id, original_envelope_id, current_envelope_id, session_id,
                delivery_generation, state, staged_payload, transition_at, created_at)
             VALUES (gen_random_uuid(), $1, '', $2::text::uuid, 1, 'acknowledged',
                     '{}'::jsonb, $3::text::timestamptz, $3::text::timestamptz)",
            &[&envelope_id, &session_id, &at],
        )
        .await?;
    }

    match budget {
        AgyTurnBudget::Start => {
            txn.execute(
                "DELETE FROM hook_force_continue_budgets WHERE session_id = $1::text::uuid",
                &[&session_id],
            )
            .await?;
            Ok(None)
        }
        AgyTurnBudget::Continue => charge_turn_budget(txn, session_id).await.map(Some),
    }
}

async fn charge_turn_budget(txn: &Transaction<'_>, session_id: &str) -> anyhow::Result<i32> {
    // Include legacy per-execution rows until the first explicit turn start. Lock them
    // against the idle pruner while deciding and recording this charge.
    let rows = txn
        .query(
            "SELECT count FROM hook_force_continue_budgets WHERE session_id = $1::text::uuid
             ORDER BY execution_num FOR UPDATE",
            &[&session_id],
        )
        .await?;
    let used = rows.iter().try_fold(0i64, |total, row| {
        row.try_get::<_, i32>(0)
            .map(|count| total + i64::from(count.max(0)))
    })?;
    let limit = i64::from(FORCE_CONTINUE_LIMIT);
    if used >= limit {
        return Ok(i32::try_from(limit + 1)?);
    }

    txn.execute(
        "INSERT INTO hook_force_continue_budgets (session_id, execution_num, count, updated_at)
         VALUES ($1::text::uuid, 0, 1, now())
         ON CONFLICT (session_id, execution_num)
         DO UPDATE SET count = hook_force_continue_budgets.count + 1, updated_at = now()",
        &[&session_id],
    )
    .await?;
    txn.execute(
        "UPDATE hook_force_continue_budgets SET updated_at = now()
         WHERE session_id = $1::text::uuid AND execution_num <> 0",
        &[&session_id],
    )
    .await?;
    Ok(i32::try_from(used + 1)?)
}

/// A receipt's session is a UUID in canonical form (`receipt_session_id`); a provider
/// label never becomes one.
fn receipt_session_id(session_id: &str) -> Option<String> {
    uuid::Uuid::parse_str(session_id.trim())
        .ok()
        .map(|id| id.hyphenated().to_string())
}

/// The payload to store. A carried receipt's stored effects, without its pending-message
/// keys, merge under the decision's (`_carry_forward_staged_effects`). With nothing carried,
/// empty effects are Python's `staged_payload=None`, which leaves a prepared payload as is.
fn staged_payload(stored: Option<&str>, staged: &StagedEffects) -> anyhow::Result<Option<String>> {
    let mut unrendered;
    let staged = if !staged.step_transition_notices_rendered
        && !staged.step_transition_notice_ids.is_empty()
    {
        // The generic ingress pipeline can prepare receipts before adapter rendering.
        unrendered = staged.clone();
        unrendered.step_transition_notice_ids.clear();
        &unrendered
    } else {
        staged
    };
    let payload = match stored {
        Some(stored) => {
            let mut carried = stored_effects(stored)?;
            clear_mailbox_effects(&mut carried);
            carried.step_transition_notice_ids.clear();
            serde_json::to_string(&carried.merge(staged))?
        }
        None if *staged == StagedEffects::default() => return Ok(None),
        None => serde_json::to_string(staged)?,
    };
    Ok(Some(payload))
}

fn clear_mailbox_effects(effects: &mut StagedEffects) {
    effects.pending_message_ids = None;
    effects.pending_message_session_id = None;
    if let Some(ids) = effects
        .grok_context_ids
        .as_mut()
        .and_then(Value::as_array_mut)
    {
        ids.retain(|id| !id.as_str().is_some_and(is_mailbox_component));
        if ids.is_empty() {
            effects.grok_context_ids = None;
        }
    }
}

/// A stored payload read as `_payload_dict` (`hook_receipts.py:56-80`) reads it: an object
/// as is, a string holding an object parsed once, and anything else as empty effects.
fn stored_effects(stored: &str) -> anyhow::Result<StagedEffects> {
    let value = match serde_json::from_str(stored)? {
        Value::String(text) => serde_json::from_str(&text).unwrap_or(Value::Null),
        value => value,
    };
    Ok(match value {
        Value::Object(_) => serde_json::from_value(value)?,
        _ => StagedEffects::default(),
    })
}

fn receipt(
    receipt_id: String,
    original_envelope_id: String,
    delivery_generation: i32,
    force_continue_count: Option<i32>,
) -> anyhow::Result<PreparedReceipt> {
    Ok(PreparedReceipt {
        receipt_id,
        original_envelope_id,
        delivery_generation: u64::try_from(delivery_generation)?,
        force_continue_count: force_continue_count.map(u32::try_from).transpose()?,
    })
}

fn store_error(error: anyhow::Error) -> DispatchError {
    if error.is::<ReplayScopeChanged>() {
        return DispatchError::CallerScopeRefused;
    }
    DispatchError::Handler(HandlerError::Handler {
        message: format!(
            "hook receipt store: {}",
            gobby_core::postgres::error_class(error.as_ref())
        ),
    })
}

fn timestamp(at: DateTime<Utc>) -> String {
    at.to_rfc3339_opts(SecondsFormat::Micros, true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn receipt_store_handler_message_omits_internal_error_chain() {
        let marker = "synthetic receipt driver detail";
        let source = std::io::Error::other(marker);
        let error = anyhow::Error::new(source).context("receipt transaction failed");
        let DispatchError::Handler(HandlerError::Handler { message }) = store_error(error) else {
            panic!("expected a handler error for a receipt transaction failure");
        };
        assert!(message.starts_with("hook receipt store"));
        assert!(message.contains("I/O Other"));
        assert!(
            !message.contains(marker),
            "handler error exposed its source"
        );
    }

    #[test]
    fn receipt_store_preserves_the_typed_replay_scope_refusal() {
        let error = anyhow::Error::new(ReplayScopeChanged).context("receipt transaction failed");
        assert!(matches!(
            store_error(error),
            DispatchError::CallerScopeRefused
        ));
    }

    #[test]
    fn carried_receipt_drops_notice_ids_without_rerender() -> anyhow::Result<()> {
        let old = json!({
            "step_transition_notice_ids": ["00000000-0000-0000-0000-000000000001"],
            "session_variables": {"fixture": true}
        });
        let carried = staged_payload(Some(&old.to_string()), &StagedEffects::default())?
            .expect("the receipt carries ordinary variable effects");
        let carried: Value = serde_json::from_str(&carried)?;
        assert_eq!(carried, json!({"session_variables": {"fixture": true}}));

        let id = uuid::Uuid::from_u128(2);
        let rendered = json!([id]);
        let mut current: StagedEffects =
            serde_json::from_value(json!({"step_transition_notice_ids": rendered}))?;
        assert_eq!(staged_payload(None, &current)?, None);
        current.retain_rendered_step_notices(&[id]);
        let carried = staged_payload(Some(&old.to_string()), &current)?
            .expect("the current render stages a notice");
        let carried: Value = serde_json::from_str(&carried)?;
        assert_eq!(carried["step_transition_notice_ids"], rendered);
        assert_eq!(carried["session_variables"], old["session_variables"]);
        Ok(())
    }
}
