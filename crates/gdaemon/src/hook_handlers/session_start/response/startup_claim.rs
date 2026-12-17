use gobby_core::postgres_pool::Pool;
use gobby_ingress::seams::HandlerError;

use super::super::admission::{StartMode, StartRow};
use super::{ContextMode, StartupClaim};

#[derive(Clone, Copy)]
pub enum ClaimOwner<'a> {
    Unproven,
    New(&'a str),
    Preflight(&'a StartupClaim),
}

pub struct ContextEvidence {
    pub pending_context_reset: bool,
    pub agent_context_injected: bool,
    pub startup_claim_committed: bool,
    pub help_deferred_activation: bool,
    pub message_count: i64,
    pub turn_count: i64,
}

pub async fn decide_context(
    mode: &StartMode,
    evidence: &ContextEvidence,
    claim: impl AsyncFnOnce() -> Result<ContextMode, HandlerError>,
) -> ContextMode {
    let lost_context = matches!(mode, StartMode::Clear | StartMode::Compact)
        || (*mode == StartMode::Resume && evidence.pending_context_reset);
    if !lost_context
        && (evidence.agent_context_injected
            || evidence.startup_claim_committed
            || (!evidence.help_deferred_activation
                && (evidence.message_count > 0 || evidence.turn_count > 0)))
    {
        return ContextMode::Live;
    }
    match claim().await {
        Ok(ContextMode::Live) if lost_context => ContextMode::Full { commit: None },
        Ok(mode) => mode,
        Err(error) => {
            tracing::warn!(?error, "could not claim SessionStart context");
            ContextMode::Full { commit: None }
        }
    }
}

pub async fn claim_context(
    pool: &Pool,
    row: &StartRow,
    owner: ClaimOwner<'_>,
) -> Result<ContextMode, HandlerError> {
    if matches!(owner, ClaimOwner::Unproven) {
        return Ok(ContextMode::Live);
    }
    let provider = row.source.as_str();
    pool.transaction(None, async |tx| {
        let current = tx
            .query_opt(
                "SELECT startup_claim_generation, startup_claim_owner, startup_claim_state
                 FROM sessions WHERE id = $1 AND machine_id = $2 AND project_id = $3
                   AND external_id = $4 AND source = $5
                 FOR NO KEY UPDATE",
                &[&row.id, &row.machine_id, &row.project_id, &row.external_id, &provider],
            )
            .await?;
        let Some(current) = current else {
            return Ok(ContextMode::Live);
        };
        let generation: i32 = current.get(0);
        let recorded_owner: Option<String> = current.get(1);
        let state: &str = current.get(2);
        let mode = match owner {
            ClaimOwner::New(token) if !token.is_empty() && matches!(state, "idle" | "invalidated") => {
                let next = tx.query_one(
                    "UPDATE sessions SET startup_claim_generation = startup_claim_generation + 1,
                         startup_claim_owner = $2, startup_claim_state = 'claimed', updated_at = now()
                     WHERE id = $1 RETURNING startup_claim_generation",
                    &[&row.id, &token],
                ).await?;
                ContextMode::Full {
                    commit: Some(StartupClaim { generation: next.get(0), owner: token.to_owned() }),
                }
            }
            ClaimOwner::New(token) if !token.is_empty() && state == "claimed" && recorded_owner.as_deref() == Some(token) => {
                ContextMode::Full { commit: Some(StartupClaim { generation, owner: token.to_owned() }) }
            }
            ClaimOwner::Preflight(proof) if !proof.owner.is_empty() && state == "claimed"
                && generation == proof.generation && recorded_owner.as_deref() == Some(proof.owner.as_str()) => {
                ContextMode::Full { commit: None }
            }
            _ => ContextMode::Live,
        };
        Ok::<_, anyhow::Error>(mode)
    }).await.map_err(claim_error)
}

pub async fn commit_context(
    pool: &Pool,
    row: &StartRow,
    claim: &StartupClaim,
) -> Result<bool, HandlerError> {
    let provider = row.source.as_str();
    pool.transaction(None, async |tx| {
        let changed = tx
            .execute(
                "UPDATE sessions SET startup_claim_state = 'committed', context_injected = TRUE,
                 updated_at = now()
             WHERE id = $1 AND machine_id = $2 AND project_id = $3 AND external_id = $4
               AND source = $5 AND startup_claim_state = 'claimed'
               AND startup_claim_generation = $6 AND startup_claim_owner = $7",
                &[
                    &row.id,
                    &row.machine_id,
                    &row.project_id,
                    &row.external_id,
                    &provider,
                    &claim.generation,
                    &claim.owner,
                ],
            )
            .await?;
        Ok::<_, anyhow::Error>(changed == 1)
    })
    .await
    .map_err(claim_error)
}

fn claim_error(error: anyhow::Error) -> HandlerError {
    HandlerError::SeamUnavailable {
        message: format!("SessionStart context claim storage: {error}"),
    }
}
