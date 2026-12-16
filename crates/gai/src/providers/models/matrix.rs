use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::postgres_pool::Pool;
use serde_json::{Value, json};

use crate::providers::capabilities::{ContextWindow, read_catalog_snapshot, resolve_context};

pub(super) async fn read(
    pool: &Pool,
    aliases: &BTreeMap<(String, String), String>,
    provider: &str,
) -> Option<(Vec<Value>, Value)> {
    let snapshot = read_catalog_snapshot::<Value>(pool, provider, false)
        .await
        .ok()??;
    let mut sources = snapshot.sources;
    let mut models = Vec::with_capacity(snapshot.models.len());
    for model in snapshot.models {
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
        json!({"generation": snapshot.generation, "sources": sources}),
    ))
}

fn fact(model: &Value, name: &str, value: Value) -> Value {
    let source = (!value.is_null())
        .then(|| model["provenance"][name]["source_key"].as_str())
        .flatten()
        .unwrap_or("unknown");
    json!({"value": value, "source": source})
}
