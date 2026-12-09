//! The `provider_capacity_snapshots` row for one machine and provider (Python
//! `storage/provider_capacity.py`). The row's `observed_at` is its compare-and-set revision.

use gobby_core::postgres_pool::{Pool, TransactionError};
use serde_json::{Map, Value};

use super::UsageError;
use super::instant::Instant;

const SELECT: &str = "SELECT state, (extract(epoch FROM observed_at) * 1000000)::bigint, \
     windows::text, source_version, details::text \
     FROM provider_capacity_snapshots WHERE machine_id = $1::text::uuid AND provider = $2::text";

/// Insert, or move the row only when its revision is still `$9`; a NULL `$9` never matches,
/// so it inserts only.
const UPSERT: &str = "INSERT INTO provider_capacity_snapshots \
     (machine_id, provider, state, observed_at, windows, reason, source_version, details) \
     VALUES ($1::text::uuid, $2::text, $3::text, \
             timestamptz 'epoch' + $4::bigint * interval '1 microsecond', \
             $5::text::jsonb, $6::text, $7::text, $8::text::jsonb) \
     ON CONFLICT (machine_id, provider) DO UPDATE SET \
         state = excluded.state, observed_at = excluded.observed_at, \
         windows = excluded.windows, reason = excluded.reason, \
         source_version = excluded.source_version, details = excluded.details \
     WHERE provider_capacity_snapshots.observed_at = \
         timestamptz 'epoch' + $9::bigint * interval '1 microsecond'";

/// The persisted fields a capacity read needs.
#[derive(Clone, Debug)]
pub struct CapacityRecord {
    pub observed_at: Instant,
    pub source_version: String,
    pub details: Map<String, Value>,
}

/// One compare-and-set row write.
pub struct RowWrite<'a> {
    pub provider: &'a str,
    pub state: &'a str,
    pub observed_at: Instant,
    pub windows: Value,
    pub reason: Option<&'a str>,
    pub source_version: &'a str,
    pub details: Value,
    pub expected: Option<Instant>,
}

/// Read one row, validated as Python's storage get does.
pub async fn get(
    pool: &Pool,
    machine_id: &str,
    provider: &str,
) -> Result<Option<CapacityRecord>, UsageError> {
    let client = pool.get().await.map_err(TransactionError::from)?;
    let row = client
        .query_opt(SELECT, &[&machine_id, &provider])
        .await
        .map_err(TransactionError::from)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let state: String = row.get(0);
    if !matches!(state.as_str(), "available" | "exhausted") {
        return Err(UsageError::Corrupt(format!(
            "invalid persisted provider capacity state: {state:?}"
        )));
    }
    let windows: Value = parse(&row.get::<_, String>(2), "windows")?;
    let well_formed = windows
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_object));
    if !well_formed {
        return Err(UsageError::Corrupt(
            "provider capacity windows must be a JSON array of objects".to_owned(),
        ));
    }
    let source_version: String = row.get(3);
    if source_version.is_empty() {
        return Err(UsageError::Corrupt(
            "provider capacity source_version must be a non-empty string".to_owned(),
        ));
    }
    let Value::Object(details) = parse(&row.get::<_, String>(4), "details")? else {
        return Err(UsageError::Corrupt(
            "provider capacity details must be a JSON object".to_owned(),
        ));
    };
    Ok(Some(CapacityRecord {
        observed_at: Instant::from_micros(row.get(1)),
        source_version,
        details,
    }))
}

/// Write one row revision; `false` when a concurrent writer moved the revision first.
pub async fn upsert(
    pool: &Pool,
    machine_id: &str,
    write: &RowWrite<'_>,
) -> Result<bool, UsageError> {
    let windows = write.windows.to_string();
    let details = write.details.to_string();
    let observed_at = write.observed_at.micros();
    let expected = write.expected.map(Instant::micros);
    let rows = pool
        .transaction(None, async |tx| {
            tx.execute(
                UPSERT,
                &[
                    &machine_id,
                    &write.provider,
                    &write.state,
                    &observed_at,
                    &windows,
                    &write.reason,
                    &write.source_version,
                    &details,
                    &expected,
                ],
            )
            .await
        })
        .await?;
    Ok(rows == 1)
}

fn parse(text: &str, column: &str) -> Result<Value, UsageError> {
    serde_json::from_str(text).map_err(|_| {
        UsageError::Corrupt(format!("provider capacity {column} contain invalid JSON"))
    })
}
