//! The provider transaction shared with Python and local-context publications.

use gobby_core::postgres_pool::{Pool, Transaction, TransactionError};
use serde_json::{Map, Value, json};

use super::collectors::{CapabilityModel, ReasoningSupport, SourceSpec};

const LOCK_SQL: &str = "SELECT pg_advisory_xact_lock(hashtextextended($1, 0))";
const GENERATION_SQL: &str = "SELECT GREATEST(\
    COALESCE((SELECT MAX(generation) FROM provider_model_capabilities WHERE provider = $1), 0), \
    COALESCE((SELECT MAX(generation) FROM provider_capability_refresh_state WHERE provider = $1), 0))";
const HAS_ROWS: &str = "SELECT EXISTS(SELECT 1 FROM provider_model_capabilities WHERE provider = $1) \
    OR ($2 AND EXISTS(SELECT 1 FROM provider_capability_refresh_state WHERE provider = $1))";
const FIXED_FAILURE: &str = "Provider capability refresh failed";

pub(super) async fn has_rows(pool: &Pool, provider: &str, source_only: bool) -> Option<bool> {
    Some(
        pool.get()
            .await
            .ok()?
            .query_one(HAS_ROWS, &[&provider, &source_only])
            .await
            .ok()?
            .get(0),
    )
}

fn provenance(source: &str, url: Option<&str>, observed_at: &str) -> String {
    let fact = json!({"source_key":source,"source_url":url,"observed_at":observed_at});
    let data: Map<String, Value> = [
        "canonical_model",
        "display_name",
        "aliases",
        "available",
        "hidden",
        "is_default",
        "context_length",
        "max_output_tokens",
        "reasoning",
        "supported_efforts",
        "default_effort",
        "latency_class",
        "input_modalities",
        "supports_tools",
    ]
    .into_iter()
    .map(|name| (name.into(), fact.clone()))
    .collect();
    Value::Object(data).to_string()
}

/// Publish a complete snapshot; source-only seeds are retained across warm boots.
/// The seed's optimistic absence check is repeated under the provider lock.
pub(super) async fn publish(
    pool: &Pool,
    provider: &str,
    models: &[CapabilityModel],
    sources: &[SourceSpec],
    failed_optional_sources: &[&str],
    observed_at: &str,
    seed: bool,
) -> Option<()> {
    pool.transaction(None, async |tx| {
        publish_rows(
            tx,
            provider,
            models,
            sources,
            failed_optional_sources,
            observed_at,
            seed,
        )
        .await
        .ok_or(TransactionError::Aborted)
    })
    .await
    .ok()
}

/// `None` rolls the whole snapshot back.
async fn publish_rows(
    tx: &Transaction<'_>,
    provider: &str,
    models: &[CapabilityModel],
    sources: &[SourceSpec],
    failed_optional_sources: &[&str],
    observed_at: &str,
    seed: bool,
) -> Option<()> {
    let lock = format!("gobby:provider-capability:{provider}");
    tx.query_one(LOCK_SQL, &[&lock]).await.ok()?;
    if seed
        && tx
            .query_one(HAS_ROWS, &[&provider, &models.is_empty()])
            .await
            .ok()?
            .get::<_, bool>(0)
    {
        return Some(());
    }
    let previous: i64 = tx
        .query_one(GENERATION_SQL, &[&provider])
        .await
        .ok()?
        .get(0);
    let generation = previous.checked_add(1)?;
    tx.execute(
        "DELETE FROM provider_model_capabilities WHERE provider = $1",
        &[&provider],
    )
    .await
    .ok()?;
    let first_source = sources.first()?;
    let fact_source = if seed { "bundled" } else { &first_source.key };
    let fact_url = if seed {
        None
    } else {
        first_source.url.as_deref()
    };
    let facts = provenance(fact_source, fact_url, observed_at);
    for model in models {
        let observed_facts = model
            .provenance
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .ok()?;
        let model_facts = observed_facts.as_deref().unwrap_or(&facts);
        let aliases = serde_json::to_string(&model.aliases).ok()?;
        let efforts = model
            .efforts
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .ok()?;
        let modalities = model
            .input_modalities
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .ok()?;
        let reasoning = match model.reasoning {
            Some(ReasoningSupport::Known) => "known",
            Some(ReasoningSupport::Unsupported) => "unsupported",
            Some(ReasoningSupport::Unknown) => "unknown",
            None if model.reasoning_known || model.efforts.is_some() => "known",
            None => "unsupported",
        };
        tx.execute("INSERT INTO provider_model_capabilities \
            (provider, canonical_model, display_name, aliases, context_length, reasoning, supported_efforts, default_effort, generation, provenance, max_output_tokens, latency_class, input_modalities, hidden, is_default) \
            VALUES ($1,$2,$3,$4::text::jsonb,$5,$6,$7::text::jsonb,$8,$9,$10::text::jsonb,$11,$12,$13::text::jsonb,$14,$15)",
            &[&provider,&model.id,&model.display_name,&aliases,&model.context_length,&reasoning,&efforts,&model.default_effort,&generation,&model_facts,&model.max_output_tokens,&model.latency_class,&modalities,&model.hidden,&model.is_default]).await.ok()?;
    }
    let attempts: i32 = if seed { 0 } else { 1 };
    let at = (!seed).then_some(observed_at);
    for source in sources {
        let failed = !source.required && failed_optional_sources.contains(&source.key.as_str());
        let state = if seed {
            "stale"
        } else if failed {
            "error"
        } else {
            "ok"
        };
        let last_success = at.filter(|_| !failed);
        let error = failed.then_some(FIXED_FAILURE);
        tx.execute("INSERT INTO provider_capability_refresh_state \
            (provider, source_key, source_url, required, generation, state, attempts, last_attempt_at, last_success_at, last_error) \
            VALUES ($1,$2,$3,$4,$5,$6,$7,$8::text::timestamptz,$9::text::timestamptz,$10) \
            ON CONFLICT (provider,source_key) DO UPDATE SET source_url=EXCLUDED.source_url, required=EXCLUDED.required, \
            generation=EXCLUDED.generation,state=EXCLUDED.state,attempts=provider_capability_refresh_state.attempts + EXCLUDED.attempts, \
            last_attempt_at=EXCLUDED.last_attempt_at,last_success_at=EXCLUDED.last_success_at,last_error=EXCLUDED.last_error",
            &[&provider,&source.key,&source.url,&source.required,&generation,&state,&attempts,&at,&last_success,&error]).await.ok()?;
    }
    Some(())
}

pub(super) async fn record_failure(
    pool: &Pool,
    provider: &str,
    sources: &[&SourceSpec],
) -> Option<()> {
    pool.transaction(None, async |tx| {
        record_failure_rows(tx, provider, sources)
            .await
            .ok_or(TransactionError::Aborted)
    })
    .await
    .ok()
}

async fn record_failure_rows(
    tx: &Transaction<'_>,
    provider: &str,
    sources: &[&SourceSpec],
) -> Option<()> {
    let lock = format!("gobby:provider-capability:{provider}");
    tx.query_one(LOCK_SQL, &[&lock]).await.ok()?;
    let has_models: bool = tx
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM provider_model_capabilities WHERE provider=$1)",
            &[&provider],
        )
        .await
        .ok()?
        .get(0);
    let generation: i64 = tx
        .query_one(GENERATION_SQL, &[&provider])
        .await
        .ok()?
        .get(0);
    let state = if has_models { "stale" } else { "error" };
    for source in sources {
        tx.execute("INSERT INTO provider_capability_refresh_state \
            (provider,source_key,source_url,required,generation,state,attempts,last_attempt_at,last_error) \
            VALUES ($1,$2,$3,$4,$5,$6,1,CURRENT_TIMESTAMP,$7) \
            ON CONFLICT (provider,source_key) DO UPDATE SET generation=GREATEST(provider_capability_refresh_state.generation,EXCLUDED.generation), \
            state=EXCLUDED.state,attempts=provider_capability_refresh_state.attempts+1,last_attempt_at=EXCLUDED.last_attempt_at,last_error=EXCLUDED.last_error",
            &[&provider,&source.key,&source.url,&source.required,&generation,&state,&FIXED_FAILURE]).await.ok()?;
    }
    Some(())
}
