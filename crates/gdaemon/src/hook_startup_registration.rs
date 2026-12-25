//! Dormant owner for hook startup registration.

use gobby_core::{domain_error::DomainErrorClass, postgres_pool::Pool, route_family::BoxFut};
use gobby_ingress::{
    pipeline::DispatchError,
    sessions::{
        coordinator::{StartupKey, StartupMark, StartupRegistration},
        lookup::BindingRow,
        startup_deferral::StartupMarkWriter,
    },
};
use gobby_sessions::hook_rows::{HookRegistration, HookRows, RegistrationParent};
use gobby_workflows::event::HookEvent;
use serde_json::{Number, Value};
use uuid::Uuid;

struct StoredMark {
    cli_pid: Option<u32>,
    cli_create_time: Option<f64>,
}

/// Persists startup sessions through the Sessions owner.
pub struct HookStartupRegistration<'a> {
    pool: &'a Pool,
    rows: &'a HookRows<'a>,
}

impl<'a> HookStartupRegistration<'a> {
    pub fn new(pool: &'a Pool, rows: &'a HookRows<'a>) -> Self {
        Self { pool, rows }
    }

    /// Whether a live terminal row of another machine holds this external id, the owner
    /// register refuses for. A read that fails counts as no: the refusal then stands.
    async fn foreign_owner(&self, key: StartupKey<'_>, machine_id: Uuid) -> bool {
        self.rows
            .find_by_external_id_any_project(
                key.external_id,
                key.source.as_str(),
                Some("terminal"),
                machine_id,
            )
            .await
            .ok()
            .flatten()
            .is_some_and(|row| {
                row.machine_id != machine_id && row.status.as_deref() != Some("deleted")
            })
    }

    async fn stored_mark(&self, key: StartupKey<'_>) -> Result<Option<StoredMark>, DispatchError> {
        let client = self.pool.get().await.map_err(unavailable)?;
        let row = client
            .query_opt(
                "SELECT cli_pid, cli_create_time FROM session_startup_marks
                 WHERE machine_id = $1 AND source = $2 AND external_id = $3",
                &[&key.machine_id, &key.source.as_str(), &key.external_id],
            )
            .await
            .map_err(unavailable)?;
        row.map(|row| {
            let pid: Option<i32> = row.try_get("cli_pid").map_err(unavailable)?;
            let cli_pid = pid.map(u32::try_from).transpose().map_err(unavailable)?;
            let cli_create_time = row.try_get("cli_create_time").map_err(unavailable)?;
            Ok(StoredMark {
                cli_pid,
                cli_create_time,
            })
        })
        .transpose()
    }
}

impl StartupRegistration for HookStartupRegistration<'_> {
    fn read_mark<'a>(
        &'a self,
        key: StartupKey<'a>,
    ) -> BoxFut<'a, Result<Option<StartupMark>, DispatchError>> {
        Box::pin(async move {
            Ok(self.stored_mark(key).await?.map(|mark| StartupMark {
                cli_pid: mark.cli_pid,
            }))
        })
    }

    fn register<'a>(
        &'a self,
        key: StartupKey<'a>,
        event: &'a HookEvent,
        mark: Option<StartupMark>,
    ) -> BoxFut<'a, Result<BindingRow, DispatchError>> {
        Box::pin(async move {
            let machine_id =
                Uuid::parse_str(key.machine_id).map_err(|_| DispatchError::CallerScopeRefused)?;
            let project_id = event
                .project_id
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .map_err(|_| DispatchError::CallerScopeRefused)?;
            let mut terminal_context = event
                .data
                .get("terminal_context")
                .and_then(Value::as_object)
                .cloned()
                .unwrap_or_default();
            terminal_context.remove("parent_pid");
            terminal_context.remove("parent_create_time");
            terminal_context.remove("parent_name");

            let mut pin = None;
            if let Some(mark) = mark {
                // Ingress exposes only the PID. Read the complete pin from storage.
                let stored = self
                    .stored_mark(key)
                    .await?
                    .filter(|stored| stored.cli_pid == mark.cli_pid)
                    .ok_or(DispatchError::SeamUnavailable)?;
                if let (Some(pid), Some(birth)) = (stored.cli_pid, stored.cli_create_time) {
                    let birth_number =
                        Number::from_f64(birth).ok_or(DispatchError::SeamUnavailable)?;
                    terminal_context.insert("parent_pid".into(), Value::from(pid));
                    terminal_context
                        .insert("parent_create_time".into(), Value::Number(birth_number));
                    pin = Some((u64::from(pid), birth));
                }
            }

            let registered = self
                .rows
                .register_session(HookRegistration {
                    external_id: key.external_id,
                    source: key.source.as_str(),
                    project_id,
                    machine_id: Some(machine_id),
                    parent: RegistrationParent::Infer,
                    transcript_path: event.data.get("transcript_path").and_then(Value::as_str),
                    git_branch: None,
                    project_path: event
                        .data
                        .get("cwd")
                        .and_then(Value::as_str)
                        .or(event.cwd.as_deref()),
                    terminal_context: Some(&terminal_context),
                    workflow_name: None,
                    agent_depth: 0,
                    sandbox_enabled: None,
                })
                .await;
            let id = match registered {
                // Another machine owns this external id, so register refuses it (Python
                // _crud.py:116-137) before any write. The pass runs for no session: the
                // dispatcher's unbound miss, an empty row (register_startup). Python's lookup
                // would bind the foreign row (_discovery.py:31-72); the native path keeps
                // the admitted-machine filter (recorded difference).
                Err(error)
                    if error.class() == DomainErrorClass::Conflict
                        && self.foreign_owner(key, machine_id).await =>
                {
                    tracing::debug!("Hook startup registration refused: another machine owns it");
                    return Ok(unbound());
                }
                registered => registered.map_err(unavailable)?,
            }
            .ok_or(DispatchError::SeamUnavailable)?;
            let row = self
                .rows
                .get(id)
                .await
                .map_err(unavailable)?
                .filter(|row| row.machine_id == machine_id)
                .ok_or(DispatchError::SeamUnavailable)?;
            if let Some((pid, birth)) = pin
                && !row.terminal_context.as_ref().is_some_and(|context| {
                    context.get("parent_pid").and_then(Value::as_u64) == Some(pid)
                        && context.get("parent_create_time").and_then(Value::as_f64) == Some(birth)
                })
            {
                return Err(DispatchError::SeamUnavailable);
            }
            Ok(BindingRow {
                id: row.id.to_string(),
                machine_id: Some(row.machine_id.to_string()),
                project_id: row.project_id.to_string(),
                source: row.source,
                external_id: row.external_id,
                session_type: row.session_type,
                terminal_context: row.terminal_context,
            })
        })
    }

    fn delete_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            let machine_id =
                Uuid::parse_str(key.machine_id).map_err(|_| DispatchError::CallerScopeRefused)?;
            // Keep a concurrently replaced pin until its identity is durable. The write holds
            // the write fence, so a pool that was never armed refuses it.
            self.pool
                .fenced_transaction(None, async |txn| {
                    txn.execute(
                        "DELETE FROM session_startup_marks AS mark
                         WHERE mark.machine_id = $1 AND mark.source = $2 AND mark.external_id = $3
                           AND EXISTS (
                               SELECT 1 FROM sessions AS s
                               WHERE s.machine_id = $4 AND s.source = mark.source
                                 AND s.external_id = mark.external_id AND s.session_type = 'terminal'
                                 AND (mark.cli_pid IS NULL OR (
                                     s.terminal_context -> 'parent_pid' = to_jsonb(mark.cli_pid)
                                     AND s.terminal_context -> 'parent_create_time' =
                                         to_jsonb(mark.cli_create_time)
                                 ))
                           )",
                        &[
                            &key.machine_id,
                            &key.source.as_str(),
                            &key.external_id,
                            &machine_id,
                        ],
                    )
                    .await?;
                    Ok::<(), gobby_core::postgres_pool::TransactionError>(())
                })
                .await
                .map_err(unavailable)
        })
    }
}

impl StartupMarkWriter for HookStartupRegistration<'_> {
    fn record_mark<'a>(&'a self, key: StartupKey<'a>) -> BoxFut<'a, Result<(), DispatchError>> {
        Box::pin(async move {
            // The first write wins: a repeat keeps its creation time and any pin. The write
            // holds the write fence, so a pool that was never armed refuses it.
            self.pool
                .fenced_transaction(None, async |txn| {
                    txn.execute(
                        "INSERT INTO session_startup_marks (machine_id, source, external_id)
                         VALUES ($1, $2, $3) ON CONFLICT DO NOTHING",
                        &[&key.machine_id, &key.source.as_str(), &key.external_id],
                    )
                    .await
                })
                .await
                .map_err(unavailable)?;
            Ok(())
        })
    }
}

/// No row: `register_startup` reads an empty id as no session and binds nothing.
fn unbound() -> BindingRow {
    BindingRow {
        id: String::new(),
        machine_id: None,
        project_id: String::new(),
        source: String::new(),
        external_id: String::new(),
        session_type: String::new(),
        terminal_context: None,
    }
}

fn unavailable(error: impl std::fmt::Display) -> DispatchError {
    tracing::debug!(%error, "Hook startup registration storage unavailable");
    DispatchError::SeamUnavailable
}

#[cfg(test)]
mod tests;
