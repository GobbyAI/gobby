//! Dormant storage owner for the CLI claim decision and the startup pin.

use gobby_core::{postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        LIVE_SESSION_STATUSES,
        cli_claim::{CliClaimStore, StartupPin, StartupPinWriter, TerminalOwner, same_process},
        coordinator::StartupKey,
    },
};
use serde_json::Value;
use tokio_postgres::Row;

/// Reads terminal rows and startup marks for a claim, and writes its take-over and pin.
pub struct HookCliClaimStore<'a> {
    pool: &'a Pool,
}

impl<'a> HookCliClaimStore<'a> {
    pub fn new(pool: &'a Pool) -> Self {
        Self { pool }
    }
}

impl CliClaimStore for HookCliClaimStore<'_> {
    fn live_terminal<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<TerminalOwner>, DispatchError>> {
        Box::pin(async move {
            let row = self
                .pool
                .get()
                .await
                .map_err(unavailable)?
                .query_opt(
                    "SELECT id::text AS id, terminal_context FROM sessions
                     WHERE external_id = $1 AND source = $2 AND machine_id = $3::text::uuid
                       AND session_type = 'terminal' AND status = ANY($4)
                     ORDER BY created_at DESC, id
                     LIMIT 1",
                    &[
                        &key.external_id,
                        &key.source.as_str(),
                        &key.machine_id,
                        &&LIVE_SESSION_STATUSES[..],
                    ],
                )
                .await
                .map_err(unavailable)?;
            row.as_ref().map(terminal_owner).transpose()
        })
    }

    fn startup_pin<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupPin>, DispatchError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(unavailable)?;
            let row = client
                .query_opt(
                    STORED_PIN,
                    &[&key.machine_id, &key.source.as_str(), &key.external_id],
                )
                .await
                .map_err(unavailable)?;
            stored_pin(row).map(Option::flatten)
        })
    }

    fn own_expired_terminal<'a>(
        &'a self,
        key: StartupKey<'a>,
        cli: StartupPin,
    ) -> BoxFut<'a, Result<Option<String>, DispatchError>> {
        Box::pin(async move {
            let client = self.pool.get().await.map_err(unavailable)?;
            let newest = client
                .query_opt(
                    "SELECT id::text AS id, status, terminal_context FROM sessions
                     WHERE external_id = $1 AND source = $2 AND machine_id = $3::text::uuid
                       AND session_type = 'terminal' AND status <> 'deleted'
                     ORDER BY created_at DESC, id
                     LIMIT 1",
                    &[&key.external_id, &key.source.as_str(), &key.machine_id],
                )
                .await
                .map_err(unavailable)?;
            let Some(newest) = newest else {
                return Ok(None);
            };
            let status: String = newest.try_get("status").map_err(unavailable)?;
            if status != "expired" {
                return Ok(None);
            }
            let stores_cli = |owner: &TerminalOwner| {
                owner
                    .owner_pid
                    .is_some_and(|pid| same_process(cli, pid, owner.owner_create_time.as_ref()))
            };
            let expired = terminal_owner(&newest)?;
            if !stores_cli(&expired) {
                return Ok(None);
            }
            // A CLI holds one conversation, so a live row storing it shows it left this
            // one, by a clear or by resuming another thread.
            let held = client
                .query(
                    "SELECT id::text AS id, terminal_context FROM sessions
                     WHERE machine_id = $1::text::uuid AND session_type = 'terminal'
                       AND status = ANY($2)",
                    &[&key.machine_id, &&LIVE_SESSION_STATUSES[..]],
                )
                .await
                .map_err(unavailable)?;
            for row in &held {
                if stores_cli(&terminal_owner(row)?) {
                    return Ok(None);
                }
            }
            Ok(Some(expired.session_id))
        })
    }

    fn take_over<'a>(
        &'a self,
        key: StartupKey<'a>,
        row: &'a TerminalOwner,
        cli: StartupPin,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        Box::pin(async move {
            let Some(owner_pid) = row.owner_pid else {
                return Ok(false);
            };
            let cli_pid = pid_param(cli.cli_pid)?;
            let owner_pid = pid_param(owner_pid)?;
            let swapped = self
                .pool
                .transaction(None, async |txn| {
                    txn.execute(
                        "UPDATE sessions
                         SET terminal_context =
                             (COALESCE(terminal_context, '{}'::jsonb) - 'parent_name')
                             || jsonb_build_object(
                                 'parent_pid', $1::int, 'parent_create_time', $2::float8)
                         WHERE id = $3::text::uuid
                           AND terminal_context -> 'parent_pid' = to_jsonb($4::int)
                           AND (terminal_context -> 'parent_create_time')
                               IS NOT DISTINCT FROM $5::jsonb
                           AND external_id = $6 AND source = $7 AND machine_id = $8::text::uuid
                           AND session_type = 'terminal' AND status = ANY($9)",
                        &[
                            &cli_pid,
                            &cli.cli_create_time,
                            &row.session_id,
                            &owner_pid,
                            &row.owner_create_time,
                            &key.external_id,
                            &key.source.as_str(),
                            &key.machine_id,
                            &&LIVE_SESSION_STATUSES[..],
                        ],
                    )
                    .await
                })
                .await
                .map_err(unavailable)?;
            Ok(swapped > 0)
        })
    }
}

impl StartupPinWriter for HookCliClaimStore<'_> {
    fn pin_startup<'a>(
        &'a self,
        key: StartupKey<'a>,
        pin: StartupPin,
        displaced: Option<StartupPin>,
    ) -> BoxFut<'a, Result<bool, DispatchError>> {
        Box::pin(async move {
            let cli_pid = pid_param(pin.cli_pid)?;
            let dead = match displaced {
                Some(dead) => Some((pid_param(dead.cli_pid)?, dead.cli_create_time)),
                None => None,
            };
            let source = key.source.as_str();
            let row = self
                .pool
                .transaction(None, async |txn| {
                    match &dead {
                        // The first writer wins: only an unpinned mark takes the pin.
                        None => {
                            txn.execute(
                                "UPDATE session_startup_marks
                                 SET cli_pid = $1, cli_create_time = $2
                                 WHERE machine_id = $3 AND source = $4 AND external_id = $5
                                   AND cli_pid IS NULL",
                                &[
                                    &cli_pid,
                                    &pin.cli_create_time,
                                    &key.machine_id,
                                    &source,
                                    &key.external_id,
                                ],
                            )
                            .await?
                        }
                        // Only the exact pin the caller proved dead is replaced, so of two
                        // racing replacements one wins.
                        Some((dead_pid, dead_create_time)) => {
                            txn.execute(
                                "UPDATE session_startup_marks
                                 SET cli_pid = $1, cli_create_time = $2,
                                     created_at = clock_timestamp()
                                 WHERE machine_id = $3 AND source = $4 AND external_id = $5
                                   AND cli_pid = $6 AND cli_create_time = $7",
                                &[
                                    &cli_pid,
                                    &pin.cli_create_time,
                                    &key.machine_id,
                                    &source,
                                    &key.external_id,
                                    dead_pid,
                                    dead_create_time,
                                ],
                            )
                            .await?
                        }
                    };
                    // Read back on the same checkout, so a writer never waits on a second one.
                    txn.query_opt(STORED_PIN, &[&key.machine_id, &source, &key.external_id])
                        .await
                })
                .await
                .map_err(unavailable)?;
            Ok(stored_pin(row)? == Some(Some(pin)))
        })
    }
}

const STORED_PIN: &str = "SELECT cli_pid, cli_create_time FROM session_startup_marks
     WHERE machine_id = $1 AND source = $2 AND external_id = $3";

/// The thread's unconsumed mark, if it has one, and the pin it holds, if any.
fn stored_pin(row: Option<Row>) -> Result<Option<Option<StartupPin>>, DispatchError> {
    let Some(row) = row else {
        return Ok(None);
    };
    let cli_pid: Option<i32> = row.try_get("cli_pid").map_err(unavailable)?;
    let cli_create_time: Option<f64> = row.try_get("cli_create_time").map_err(unavailable)?;
    let pin = match (cli_pid, cli_create_time) {
        (Some(pid), Some(cli_create_time)) => Some(StartupPin {
            cli_pid: u32::try_from(pid).map_err(unavailable)?,
            cli_create_time,
        }),
        _ => None,
    };
    Ok(Some(pin))
}

/// A terminal row's id and the CLI its context stores as owner.
fn terminal_owner(row: &Row) -> Result<TerminalOwner, DispatchError> {
    let session_id: String = row.try_get("id").map_err(unavailable)?;
    let context: Option<Value> = row.try_get("terminal_context").map_err(unavailable)?;
    let context = match context {
        // A context stored as JSON text reads as the object it encodes.
        Some(Value::String(text)) => serde_json::from_str(&text).ok(),
        other => other,
    };
    let field = |name| context.as_ref().and_then(|context| context.get(name));
    Ok(TerminalOwner {
        session_id,
        // Only an integer names a process; a bool, float or string pid names none.
        owner_pid: field("parent_pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok()),
        owner_create_time: field("parent_create_time")
            .filter(|time| !time.is_null())
            .cloned(),
    })
}

fn pid_param(pid: u32) -> Result<i32, DispatchError> {
    i32::try_from(pid).map_err(unavailable)
}

fn unavailable(error: impl std::fmt::Display) -> DispatchError {
    tracing::debug!(%error, "Hook CLI claim storage unavailable");
    DispatchError::SeamUnavailable
}

#[cfg(test)]
mod tests;
