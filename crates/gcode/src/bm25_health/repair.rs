//! Targeted BM25 recovery: the port of `repair_bm25_indexes`
//! (src/gobby/code_index/bm25_health.py:72-139).

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use gobby_core::write_fence::sync::{GuardedError, transaction};
use gobby_core::write_fence::{StaleAuthority, WriteFence};
use postgres::Client;

use super::{Bm25Health, unavailable, verify_checked};
use crate::postgres_errors;

/// The advisory lock one repair holds, keyed as Python keys it.
pub const REPAIR_LOCK_NAME: &str = "gobby:code-index-bm25-repair";

/// Python's `lock_poll_seconds` default.
pub const DEFAULT_LOCK_POLL: Duration = Duration::from_millis(250);

/// What one repair runs under.
pub struct RepairOptions<'a> {
    /// The statement timeout and the lock wait (Python's `timeout_seconds`).
    pub timeout: Duration,
    /// The pause between lock attempts (Python's `lock_poll_seconds`).
    pub lock_poll: Duration,
    /// The lease's write fence; each REINDEX runs in its own guarded transaction when set.
    pub fence: Option<&'a WriteFence>,
}

/// Why one REINDEX did not run.
#[derive(Debug)]
pub(super) enum ReindexError {
    /// The fence refused: the whole repair stops, as Python's `StaleDeploymentAuthority` does.
    Stale(StaleAuthority),
    /// PostgreSQL refused the statement; the text Python records for it.
    Failed(String),
}

/// Verify the required BM25 indexes and rebuild only the damaged ones. A PostgreSQL error
/// anywhere yields the unavailable status; only a stale fence is an `Err`.
pub fn repair(
    database_url: &str,
    options: &RepairOptions<'_>,
) -> Result<Bm25Health, StaleAuthority> {
    repair_while(database_url, options, &|| true)
}

/// Repair while the caller still owns the attempt. A running statement retains its
/// database timeout and write fence, and cancellation prevents the next stage.
pub fn repair_while(
    database_url: &str,
    options: &RepairOptions<'_>,
    active: &dyn Fn() -> bool,
) -> Result<Bm25Health, StaleAuthority> {
    if !active() {
        return Ok(cancelled());
    }
    let connection = match options.fence {
        Some(fence) => {
            gobby_core::postgres::connect_readwrite_for_hub(database_url, fence, "bm25-repair")
        }
        None => gobby_core::postgres::connect_readwrite_without_grant(database_url),
    };
    let mut conn = match connection {
        Ok(conn) => conn,
        Err(error) => return Ok(unavailable(&connect_error(&error))),
    };
    match locked_repair(&mut conn, options, active) {
        Ok(outcome) => outcome,
        Err(error) => Ok(unavailable(&postgres_errors::message(&error))),
    }
}

/// The body under the connection: timeout, lock, rebuild, unlock.
fn locked_repair(
    conn: &mut Client,
    options: &RepairOptions<'_>,
    active: &dyn Fn() -> bool,
) -> Result<Result<Bm25Health, StaleAuthority>, postgres::Error> {
    if !active() {
        return Ok(Ok(cancelled()));
    }
    let timeout_ms = options.timeout.as_millis().max(1);
    conn.execute(
        "SELECT set_config('statement_timeout', $1, false)",
        &[&format!("{timeout_ms}ms")],
    )?;
    if !acquire_lock(conn, options.timeout, options.lock_poll, active)? {
        if !active() {
            return Ok(Ok(cancelled()));
        }
        let status = verify_checked(conn)?;
        if status.healthy {
            return Ok(Ok(status));
        }
        return Ok(Ok(with_status_error(
            status,
            &lock_timeout_error(options.timeout),
        )));
    }
    let outcome = rebuild(conn, options.fence, active);
    conn.execute(
        "SELECT pg_advisory_unlock(hashtextextended($1, 0))",
        &[&REPAIR_LOCK_NAME],
    )?;
    outcome
}

/// Verify, REINDEX each damaged index in order, verify again and settle.
fn rebuild(
    conn: &mut Client,
    fence: Option<&WriteFence>,
    active: &dyn Fn() -> bool,
) -> Result<Result<Bm25Health, StaleAuthority>, postgres::Error> {
    if !active() {
        return Ok(Ok(cancelled()));
    }
    let before = verify_checked(conn)?;
    let damaged = before
        .indexes
        .iter()
        .filter(|index| index.state == "damaged")
        .map(|index| index.name.clone())
        .collect::<Vec<_>>();
    let mut rebuild_errors = BTreeMap::new();
    for name in &damaged {
        if !active() {
            return Ok(Ok(cancelled()));
        }
        match reindex(conn, name, fence, active) {
            Ok(()) => {}
            Err(ReindexError::Stale(stale)) => return Ok(Err(stale)),
            Err(ReindexError::Failed(text)) => {
                rebuild_errors.insert(name.clone(), text);
            }
        }
    }
    if !active() {
        return Ok(Ok(cancelled()));
    }
    let after = verify_checked(conn)?;
    Ok(Ok(settle(after, &damaged, &rebuild_errors)))
}

/// Poll the advisory lock until it is taken or the timeout passes (`_acquire_repair_lock`).
fn acquire_lock(
    conn: &mut Client,
    timeout: Duration,
    poll: Duration,
    active: &dyn Fn() -> bool,
) -> Result<bool, postgres::Error> {
    let deadline = Instant::now() + timeout;
    while active() {
        let acquired: bool = conn
            .query_one(
                "SELECT pg_try_advisory_lock(hashtextextended($1, 0))",
                &[&REPAIR_LOCK_NAME],
            )?
            .get(0);
        if acquired {
            return Ok(true);
        }
        let now = Instant::now();
        if now >= deadline {
            return Ok(false);
        }
        std::thread::sleep(poll.min(deadline - now));
    }
    Ok(false)
}

fn cancelled() -> Bm25Health {
    unavailable("BM25 repair cancelled")
}

/// `REINDEX INDEX` for one `schema.index` name, each part quoted as an identifier.
pub(super) fn reindex_statement(name: &str) -> String {
    let quoted = match name.split_once('.') {
        Some((schema, index)) => format!("{}.{}", identifier(schema), identifier(index)),
        None => identifier(name),
    };
    format!("REINDEX INDEX {quoted}")
}

fn identifier(part: &str) -> String {
    format!("\"{}\"", part.replace('"', "\"\""))
}

/// Rebuild one index, in a guarded transaction when the repair carries a fence.
pub(super) fn reindex(
    conn: &mut Client,
    name: &str,
    fence: Option<&WriteFence>,
    active: &dyn Fn() -> bool,
) -> Result<(), ReindexError> {
    let statement = reindex_statement(name);
    match fence {
        None => conn
            .batch_execute(&statement)
            .map_err(|error| ReindexError::Failed(postgres_errors::message(&error))),
        Some(fence) => transaction(conn, fence, |tx| {
            if active() {
                tx.batch_execute(&statement)
            } else {
                Ok(())
            }
        })
        .map_err(|error| match error {
            GuardedError::Stale(stale) => ReindexError::Stale(stale),
            GuardedError::Server(error) => ReindexError::Failed(postgres_errors::message(&error)),
        }),
    }
}

/// Mark what the rebuild changed on the status read after it.
pub(super) fn settle(
    mut after: Bm25Health,
    damaged: &[String],
    rebuild_errors: &BTreeMap<String, String>,
) -> Bm25Health {
    for index in &mut after.indexes {
        index.repaired = damaged.contains(&index.name) && index.state == "healthy";
        if let Some(error) = rebuild_errors.get(&index.name) {
            index.state = "error".to_string();
            index.error = Some(format!("REINDEX failed: {error}"));
        }
    }
    after.healthy = after.indexes.iter().all(|index| index.state == "healthy");
    after
}

/// Append `error` to every index that is not healthy (`_with_status_error`).
pub(super) fn with_status_error(mut status: Bm25Health, error: &str) -> Bm25Health {
    for index in &mut status.indexes {
        if index.state != "healthy" {
            index.error = Some(match index.error.take() {
                Some(existing) if !existing.is_empty() => format!("{existing}; {error}"),
                _ => error.to_string(),
            });
        }
    }
    status
}

/// The text Python appends when the lock wait runs out (`{timeout_seconds:g}`).
pub(super) fn lock_timeout_error(timeout: Duration) -> String {
    format!(
        "timed out waiting for BM25 repair lock after {}s",
        general_format(timeout.as_secs_f64())
    )
}

/// Python's `:g` for a finite value: 6 significant digits, scientific notation when the
/// exponent is below -4 or at least 6, trailing zeros and a bare point dropped.
fn general_format(value: f64) -> String {
    if value == 0.0 {
        return "0".to_string();
    }
    let scientific = format!("{value:.5e}");
    let (mantissa, exponent) = scientific
        .split_once('e')
        .unwrap_or((scientific.as_str(), "0"));
    let exponent: i32 = exponent.parse().unwrap_or(0);
    if !(-4..6).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!(
            "{}e{sign}{:02}",
            trim_fraction(mantissa),
            exponent.unsigned_abs()
        );
    }
    let decimals = usize::try_from(5 - exponent).unwrap_or(0);
    trim_fraction(&format!("{value:.decimals$}")).to_string()
}

fn trim_fraction(text: &str) -> &str {
    if text.contains('.') {
        text.trim_end_matches('0').trim_end_matches('.')
    } else {
        text
    }
}

/// The connect failure's own text: the PostgreSQL error when there is one, else the
/// outermost context, which never carries the URL.
fn connect_error(error: &anyhow::Error) -> String {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<postgres::Error>())
        .map(postgres_errors::message)
        .unwrap_or_else(|| error.to_string())
}
