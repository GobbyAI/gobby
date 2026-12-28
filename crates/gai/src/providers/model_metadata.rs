//! Dormant refresh of the provider-independent public model registry.

use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use axum::http::Method;
use gobby_core::casefold::casefold;
use gobby_core::config::exact_key_default;
use gobby_core::postgres_pool::{Pool, RowError, Transaction, TransactionError};
use serde::Serialize;
use serde_json::Value;
use tokio::time::{Instant, timeout, timeout_at};

use super::capabilities::ProviderCatalogReadError;
use super::capabilities::coverage::CoverageAudit;
use crate::host::{AiHost, HostRequest, HostResponse, HostTimeouts, TransportError};

/// The public catalog endpoint used without provider credentials.
pub const REGISTRY_URL: &str = "https://openrouter.ai/api/v1/models";

/// Persisted reasoning facts used when the provider's own catalog is inconclusive.
pub struct ReasoningMetadata {
    pub present: Option<bool>,
    pub mandatory: bool,
    pub efforts: Option<Vec<String>>,
}

/// Look up the exact normalized model first, then the configured provider/model alias.
pub async fn read_reasoning_metadata(
    pool: &Pool,
    provider: &str,
    model: &str,
) -> Result<Option<ReasoningMetadata>, ProviderCatalogReadError> {
    pool.read_snapshot(async |tx| {
        if let Some(exact) = reasoning_row(tx, model).await? {
            return Ok::<_, TransactionError>(Some(exact));
        }
        const KEY: &str = "ai.model_metadata_aliases";
        let raw = tx
            .query_opt(
                "SELECT value FROM config_store WHERE key = $1 AND NOT is_secret",
                &[&KEY],
            )
            .await?
            .map(|row| row.try_get::<_, String>(0))
            .transpose()
            .map_err(RowError::from)?;
        let stored = raw
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Value>(raw).ok());
        let provider_key = casefold(provider.trim());
        let model_key = casefold(model.trim());
        let alias = stored
            .as_ref()
            .or_else(|| exact_key_default(KEY))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find(|entry| {
                entry["provider"]
                    .as_str()
                    .is_some_and(|provider| casefold(provider.trim()) == provider_key)
                    && entry["provider_model_id"]
                        .as_str()
                        .is_some_and(|model| casefold(model.trim()) == model_key)
            })
            .and_then(|entry| entry["openrouter_model_id"].as_str());
        match alias {
            Some(alias) => reasoning_row(tx, alias).await,
            None => Ok(None),
        }
    })
    .await
    .map_err(|_| ProviderCatalogReadError::Unavailable)
}

async fn reasoning_row(
    tx: &Transaction<'_>,
    model: &str,
) -> Result<Option<ReasoningMetadata>, TransactionError> {
    let row = tx.query_opt(
        "SELECT reasoning_present, COALESCE(reasoning_mandatory, false), reasoning_supported_efforts
         FROM model_metadata WHERE model = $1",
        &[&metadata_identity(model)],
    ).await?;
    row.map(|row| {
        let efforts = row.try_get::<_, Option<Value>>(2)?;
        Ok::<_, RowError>(ReasoningMetadata {
            present: row.try_get(0)?,
            mandatory: row.try_get(1)?,
            efforts: efforts.and_then(|efforts| serde_json::from_value(efforts).ok()),
        })
    })
    .transpose()
    .map_err(TransactionError::from)
}

const FETCH_TIMEOUT: Duration = Duration::from_secs(10);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const INSERT: &str = "
    INSERT INTO model_metadata (
        model, context_length, max_completion_tokens, reasoning_present,
        reasoning_supported_efforts, reasoning_default_effort,
        reasoning_default_enabled, reasoning_mandatory
    )
    SELECT model, context_length, max_completion_tokens, reasoning_present,
           reasoning_supported_efforts, reasoning_default_effort,
           reasoning_default_enabled, reasoning_mandatory
    FROM jsonb_to_recordset($1::text::jsonb) AS rows (
        model text, context_length integer, max_completion_tokens integer,
        reasoning_present boolean, reasoning_supported_efforts jsonb,
        reasoning_default_effort text, reasoning_default_enabled boolean,
        reasoning_mandatory boolean
    )";

#[derive(Serialize)]
struct MetadataRow<'a> {
    model: &'a str,
    context_length: i32,
    max_completion_tokens: Option<i32>,
    reasoning_present: bool,
    reasoning_supported_efforts: Option<Vec<String>>,
    reasoning_default_effort: Option<String>,
    reasoning_default_enabled: Option<bool>,
    reasoning_mandatory: Option<bool>,
}

/// Replace the metadata snapshot after a successful nonempty fetch. Returns true
/// after commit even if the optional coverage audit fails.
pub async fn refresh_model_metadata(
    pool: &Pool,
    host: &dyn AiHost,
    auditor: Option<&dyn CoverageAudit>,
) -> bool {
    refresh_model_metadata_with(pool, async |request| host.send(request).await, auditor).await
}

/// Refresh using a sender dedicated to the public registry.
pub async fn refresh_model_metadata_with(
    pool: &Pool,
    send: impl AsyncFnOnce(HostRequest) -> Result<HostResponse, TransportError>,
    auditor: Option<&dyn CoverageAudit>,
) -> bool {
    let Some(payload) = fetch_payload(send).await else {
        tracing::warn!("Model metadata fetch failed; retaining cached metadata");
        return false;
    };
    let rows = parse_rows(&payload);
    if rows.is_empty() {
        tracing::warn!("Model metadata refresh returned no models; retaining cached metadata");
        return false;
    }
    let cutoff = Instant::now() + WRITE_TIMEOUT;
    let replaced = match serde_json::to_string(&rows) {
        Ok(encoded) => replace_rows(pool, &encoded, cutoff).await,
        Err(_) => false,
    };
    if !replaced {
        tracing::warn!("Model metadata replacement failed");
        return false;
    }
    if let Some(auditor) = auditor
        && auditor.audit().await.is_err()
    {
        tracing::error!("Provider model metadata coverage audit failed after registry refresh");
    }
    true
}

async fn fetch_payload(
    send: impl AsyncFnOnce(HostRequest) -> Result<HostResponse, TransportError>,
) -> Option<Value> {
    let response = timeout(
        FETCH_TIMEOUT,
        send(HostRequest {
            method: Method::GET,
            url: REGISTRY_URL.into(),
            headers: Default::default(),
            body: Default::default(),
            timeouts: HostTimeouts {
                connect: FETCH_TIMEOUT,
                read: FETCH_TIMEOUT,
            },
        }),
    )
    .await
    .ok()?
    .ok()?;
    if !response.status.is_success() {
        return None;
    }
    serde_json::from_slice(&response.body).ok()
}

fn parse_rows(payload: &Value) -> Vec<MetadataRow<'_>> {
    let Some(entries) = payload.get("data").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut rows = BTreeMap::<_, MetadataRow<'_>>::new();
    for entry in entries {
        let Some(context_length) = entry
            .get("context_length")
            .and_then(json_integer)
            .filter(|length| *length > 0)
        else {
            continue;
        };
        let Some(model) = entry
            .get("id")
            .and_then(Value::as_str)
            .map(metadata_identity)
        else {
            continue;
        };
        if model.is_empty()
            || rows
                .get(model)
                .is_some_and(|row| row.context_length >= context_length)
        {
            continue;
        }
        let reasoning = entry.get("reasoning").and_then(Value::as_object);
        let reasoning_field = |name| reasoning.and_then(|fields| fields.get(name));
        let reasoning_supported_efforts = reasoning_field("supported_efforts")
            .and_then(Value::as_array)
            .map(|efforts| {
                let mut seen = HashSet::new();
                efforts
                    .iter()
                    .filter_map(normalized_effort)
                    .filter(|effort| seen.insert(effort.clone()))
                    .collect()
            });
        rows.insert(
            model,
            MetadataRow {
                model,
                context_length,
                max_completion_tokens: entry
                    .get("top_provider")
                    .and_then(|top| top.get("max_completion_tokens"))
                    .and_then(json_integer),
                reasoning_present: reasoning.is_some(),
                reasoning_supported_efforts,
                reasoning_default_effort: reasoning_field("default_effort")
                    .and_then(normalized_effort),
                reasoning_default_enabled: reasoning_field("default_enabled")
                    .and_then(Value::as_bool),
                reasoning_mandatory: reasoning_field("mandatory").and_then(Value::as_bool),
            },
        );
    }
    rows.into_values().collect()
}

fn json_integer(value: &Value) -> Option<i32> {
    i32::try_from(value.as_i64()?).ok()
}

fn normalized_effort(value: &Value) -> Option<String> {
    let effort = value.as_str()?.trim();
    (!effort.is_empty()).then(|| effort.to_lowercase())
}

pub(super) fn metadata_identity(model: &str) -> &str {
    const VENDORS: &[&str] = &[
        "anthropic",
        "openai",
        "moonshotai",
        "z-ai",
        "minimax",
        "qwen",
        "google",
    ];
    let model = model.trim();
    let model = model
        .strip_prefix("endpoint:")
        .and_then(|body| body.split_once('/'))
        .map(|(_, model)| model.trim())
        .filter(|model| !model.is_empty())
        .unwrap_or(model);
    if let Some((prefix, rest)) = model.split_once('/')
        && VENDORS
            .iter()
            .any(|vendor| vendor.eq_ignore_ascii_case(prefix))
    {
        return rest;
    }
    model
}

async fn replace_rows(pool: &Pool, encoded: &str, cutoff: Instant) -> bool {
    let replacement = pool.transaction(None, async |tx| {
        set_remaining_timeout(tx, cutoff).await?;
        // Serialize whole replacements even when the previous snapshot is empty.
        tx.execute("LOCK TABLE model_metadata IN SHARE ROW EXCLUSIVE MODE", &[])
            .await?;
        set_remaining_timeout(tx, cutoff).await?;
        tx.execute("DELETE FROM model_metadata", &[]).await?;
        set_remaining_timeout(tx, cutoff).await?;
        tx.execute(INSERT, &[&encoded]).await?;
        set_remaining_timeout(tx, cutoff).await
    });
    matches!(timeout_at(cutoff, replacement).await, Ok(Ok(())))
}

async fn set_remaining_timeout(
    tx: &Transaction<'_>,
    cutoff: Instant,
) -> Result<(), TransactionError> {
    let remaining = cutoff.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(TransactionError::Aborted);
    }
    let millis = remaining.as_millis().max(1).to_string();
    tx.query_one(
        "SELECT set_config('statement_timeout', $1, true)",
        &[&millis],
    )
    .await?;
    Ok(())
}
