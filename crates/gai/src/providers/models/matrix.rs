use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use crate::providers::capabilities::{ContextWindow, resolve_context};

// The model and source rows must come from the same publication snapshot.
const READ: &str = "
    WITH models AS (
        SELECT canonical_model, display_name, aliases, available, hidden, is_default,
               max_output_tokens, reasoning, supported_efforts,
               default_effort, latency_class, input_modalities, supports_tools,
               generation, provenance
        FROM provider_model_capabilities WHERE provider = $1
    ), sources AS (
        SELECT source_key, source_url, required, state, attempts,
               last_attempt_at, last_success_at, generation,
               CASE WHEN last_error IS NOT NULL THEN 'Provider capability refresh failed' END
                   AS last_error
        FROM provider_capability_refresh_state WHERE provider = $1
    )
    SELECT GREATEST((SELECT MAX(generation) FROM models),
                    (SELECT MAX(generation) FROM sources)),
           COALESCE((SELECT jsonb_agg(to_jsonb(models) - 'generation'
                            ORDER BY is_default DESC, display_name, canonical_model)
                     FROM models WHERE NOT hidden), '[]'::jsonb)::text,
           COALESCE((SELECT jsonb_agg(to_jsonb(sources) - 'generation' ORDER BY source_key)
                     FROM sources), '[]'::jsonb)::text";

pub(super) async fn read(
    pool: &Pool,
    aliases: &BTreeMap<(String, String), String>,
    provider: &str,
) -> Option<(Vec<Value>, Value)> {
    let client = pool.get().await.ok()?;
    let row = client.query_one(READ, &[&provider]).await.ok()?;
    drop(client);
    let generation: i64 = row.try_get::<_, Option<i64>>(0).ok()??;
    let raw_models: Vec<Value> = serde_json::from_str(row.try_get(1).ok()?).ok()?;
    let mut sources: Vec<Value> = serde_json::from_str(row.try_get(2).ok()?).ok()?;
    let mut models = Vec::with_capacity(raw_models.len());
    for model in raw_models {
        let name = model["canonical_model"].as_str()?;
        let context = match resolve_context(pool, aliases, provider, name).await {
            Some(ContextWindow::Matrix(value)) => fact(&model, "context_length", json!(value)),
            Some(ContextWindow::Registry(value)) => {
                json!({"value": value, "source": "registry"})
            }
            None => json!({"value": null, "source": "unknown"}),
        };
        models.push(json!({
            "canonical_model": model["canonical_model"],
            "display_name": model["display_name"],
            "aliases": model["aliases"],
            "available": model["available"],
            "hidden": model["hidden"],
            "is_default": model["is_default"],
            "context_length": context,
            "max_output_tokens": fact(&model, "max_output_tokens", model["max_output_tokens"].clone()),
            "latency_class": model["latency_class"],
            "reasoning": {
                "status": model["reasoning"],
                "supported_efforts": model["supported_efforts"],
                "default_effort": model["default_effort"],
            },
            "input_modalities": model["input_modalities"],
            "supports_tools": model["supports_tools"],
            "provenance": model["provenance"],
        }));
    }
    for source in &mut sources {
        for key in ["last_attempt_at", "last_success_at"] {
            if let Some(at) = source[key]
                .as_str()
                .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
            {
                let precision = if at.timestamp_subsec_micros() == 0 {
                    SecondsFormat::Secs
                } else {
                    SecondsFormat::Micros
                };
                source[key] = json!(at.with_timezone(&Utc).to_rfc3339_opts(precision, false));
            }
        }
    }
    Some((
        models,
        json!({"generation": generation, "sources": sources}),
    ))
}

fn fact(model: &Value, name: &str, value: Value) -> Value {
    let source = (!value.is_null())
        .then(|| model["provenance"][name]["source_key"].as_str())
        .flatten()
        .unwrap_or("unknown");
    json!({"value": value, "source": source})
}
