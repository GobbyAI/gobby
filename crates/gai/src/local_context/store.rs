use gobby_core::postgres_pool::{Transaction, TransactionError};
use serde_json::json;

use crate::LocalStore;

use super::{LocalContextObservation, LocalContextRoute};

/// Replace the entire provider snapshot using the shared Python transaction boundary.
pub(super) async fn replace(
    store: &LocalStore,
    route: &LocalContextRoute,
    observation: Option<&LocalContextObservation>,
) -> Option<()> {
    if observation.is_some_and(|value| !value.matches_route(route)) {
        return None;
    }
    store
        .pool
        .transaction(None, async |transaction| {
            replace_rows(transaction, route, observation)
                .await
                .ok_or(TransactionError::Aborted)
        })
        .await
        .ok()
}

/// `None` rolls the replacement back.
async fn replace_rows(
    transaction: &Transaction<'_>,
    route: &LocalContextRoute,
    observation: Option<&LocalContextObservation>,
) -> Option<()> {
    let provider = route.namespace();
    let lock = format!("gobby:provider-capability:{provider}");
    transaction
        .query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))",
            &[&lock],
        )
        .await
        .ok()?;
    let previous: i64 = transaction.query_one(
        "SELECT GREATEST(\
         COALESCE((SELECT MAX(generation) FROM provider_model_capabilities WHERE provider = $1), 0), \
         COALESCE((SELECT MAX(generation) FROM provider_capability_refresh_state WHERE provider = $1), 0))",
        &[&provider],
    ).await.ok()?.get(0);
    let generation = previous.checked_add(1)?;
    transaction
        .execute(
            "DELETE FROM provider_model_capabilities WHERE provider = $1",
            &[&provider],
        )
        .await
        .ok()?;
    if let Some(observation) = observation {
        let canonical = json!([
            observation.model_id,
            observation.instance_id,
            observation.digest
        ])
        .to_string();
        let provenance = json!({"context_length": {
            "source_key": "local-context", "source_url": route.api_base,
            "observed_at": observation.observed_at, "local_context": observation,
        }})
        .to_string();
        transaction
            .execute(
                "INSERT INTO provider_model_capabilities \
             (provider, canonical_model, display_name, context_length, generation, provenance) \
             VALUES ($1, $2, $3, $4, $5, $6::text::jsonb)",
                &[
                    &provider,
                    &canonical,
                    &observation.model_id,
                    &observation.effective_limit,
                    &generation,
                    &provenance,
                ],
            )
            .await
            .ok()?;
    }
    Some(())
}

pub(super) async fn read(
    store: &LocalStore,
    route: &LocalContextRoute,
) -> Option<LocalContextObservation> {
    let provider = route.namespace();
    let client = store.pool.get().await.ok()?;
    let rows = client
        .query(
            "SELECT (provenance->'context_length'->'local_context')::text \
         FROM provider_model_capabilities WHERE provider = $1",
            &[&provider],
        )
        .await
        .ok()?;
    let mut matching = rows.into_iter().filter_map(|row| {
        let document: Option<String> = row.try_get(0).ok()?;
        let mut observation: LocalContextObservation = serde_json::from_str(&document?).ok()?;
        if !observation.matches_route(route) {
            return None;
        }
        chrono::DateTime::parse_from_rfc3339(&observation.observed_at).ok()?;
        if observation.canonical_limit.is_some_and(|n| n <= 0)
            || observation.instances.iter().any(|instance| {
                instance.canonical_limit.is_some_and(|n| n <= 0)
                    || instance.runtime_limit.is_some_and(|n| n <= 0)
            })
        {
            return None;
        }
        let runtime = observation.runtime_limit;
        let effective = observation.effective_limit;
        observation.calculate();
        (observation.runtime_limit == runtime && observation.effective_limit == effective)
            .then_some(observation)
    });
    let observation = matching.next()?;
    matching.next().is_none().then_some(observation)
}
