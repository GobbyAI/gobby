use std::path::PathBuf;
use std::time::Duration;

use chrono::Utc;
use gobby_agents::capture::TerminalIncarnation;
use gobby_agents::spawn_write_grants::{
    WriteGrantRequest, WriteGrantRun, WriteGrantSession, resolve_write_grant,
};
use gobby_core::postgres_pool::{RowError, TransactionError};
use gobby_tasks::refs::resolve_mcp_task_reference_in;
use gobby_terminals::workspace_placement::PlacementAttempt;
use serde_json::Value;
use uuid::Uuid;

use crate::hub_launch::composition::LaunchIdentity;

use super::admission::{Attempt, Seat};
use super::preflight::Selection;
use super::request::SpawnArgs;
use super::{SpawnError, SpawnHost, TerminalHealth, settle};

impl SpawnHost {
    pub(super) async fn write_grant(
        &self,
        selection: &Selection,
        args: &SpawnArgs,
    ) -> Result<Result<Option<Value>, String>, SpawnError> {
        let Some(paths) = args
            .extra_write_paths
            .as_deref()
            .filter(|paths| !paths.is_empty())
        else {
            return Ok(Ok(None));
        };
        let actor = &selection.authority.actor;
        let row = self
            .pool
            .read_snapshot(async |tx| {
                tx.query_one(
                    "SELECT s.parent_session_id, r.id, r.machine_id, r.child_session_id, r.resume_metadata_json
                 FROM sessions s LEFT JOIN agent_runs r ON r.id = s.agent_run_id WHERE s.id = $1",
                    &[&actor.id],
                )
                .await
            })
            .await
            .map_err(|_| SpawnError::Failed)?;
        let metadata: Option<Value> = row.try_get(4).map_err(|_| SpawnError::Failed)?;
        let run = match (
            row.try_get::<_, Option<Uuid>>(1),
            row.try_get::<_, Option<Uuid>>(2),
        ) {
            (Ok(Some(id)), Ok(Some(machine_id))) => Some(WriteGrantRun {
                id,
                machine_id,
                child_session_id: row.try_get(3).map_err(|_| SpawnError::Failed)?,
                resume_metadata: metadata.as_ref(),
            }),
            (Ok(None), Ok(None)) => None,
            _ => return Err(SpawnError::Failed),
        };
        let session = WriteGrantSession {
            id: actor.id,
            machine_id: actor.machine,
            parent_session_id: row.try_get(0).map_err(|_| SpawnError::Failed)?,
            agent_run_id: actor.run,
            run,
        };
        Ok(resolve_write_grant(
            WriteGrantRequest {
                paths,
                reason: args.write_paths_reason.as_deref(),
                local_machine_id: self.machine,
                launch_machine_id: selection.machine,
                asserted_at: Utc::now(),
            },
            Some(&session),
            canonical_roots,
        )
        .await)
    }

    /// A later lease can discard a local pending attempt only after the terminal
    /// authority establishes that its exact run and terminal cannot start.
    pub(super) async fn recover_before_retry(
        &self,
        selection: &Selection,
        args: &SpawnArgs,
    ) -> Result<(), SpawnError> {
        let Some(reference) = args.task_id.as_deref().filter(|_| args.claim) else {
            return Ok(());
        };
        if selection.machine != self.machine {
            return Ok(());
        }
        let row = self
            .pool
            .read_snapshot(async |tx| {
                let task =
                    resolve_mcp_task_reference_in(tx, reference, &selection.project.to_string())
                        .await?;
                let Some(task_id) = task.ok().and_then(|id| Uuid::parse_str(&id).ok()) else {
                    return Ok::<_, TransactionError>(None);
                };
                tx.query_opt(
                    "SELECT r.id, r.child_session_id, r.parent_session_id, ter.id,
                        r.resume_metadata_json->'resumed_spawn', ter.spawn_key,
                        COALESCE(r.resume_metadata_json -> 'native_spawn_cleanup' = 'true'::jsonb, false),
                        ter.attempt_generation, ter.host_epoch
                 FROM task_dispatch_mutex d JOIN tasks t ON t.id = d.task_id
                 JOIN agent_runs r ON r.id = d.run_id JOIN terminals ter ON ter.id = r.terminal_id
                 WHERE t.project_id = $1 AND t.id = $2
                 AND r.machine_id = $3 AND r.status = 'pending' AND ter.state = 'pending'
                 AND r.resume_metadata_json->>'caller_session_id' = $4
                 AND r.resume_metadata_json->>'spawn_host_generation' <> $5",
                    &[
                        &selection.project,
                        &task_id,
                        &self.machine,
                        &selection.authority.actor.id.to_string(),
                        &self.generation.to_string(),
                    ],
                )
                .await
            })
            .await
            .map_err(|_| SpawnError::Failed)?;
        let Some(row) = row else {
            return Ok(());
        };
        let read = || -> Result<(Uuid, Uuid, Uuid, Uuid), RowError> {
            Ok((
                row.try_get(0)?,
                row.try_get(1)?,
                row.try_get(2)?,
                row.try_get(3)?,
            ))
        };
        let (run_id, child_session_id, parent_session_id, terminal) =
            read().map_err(|_| SpawnError::Failed)?;
        let observed = TerminalIncarnation {
            terminal_id: terminal,
            attempt_generation: row.try_get(7).map_err(|_| SpawnError::Failed)?,
            host_epoch: row.try_get(8).map_err(|_| SpawnError::Failed)?,
        };
        if !matches!(
            tokio::time::timeout(Duration::from_secs(5), self.io.health(run_id, terminal)).await,
            Ok(TerminalHealth::Dead { .. })
        ) {
            return Ok(());
        }
        let prior = Attempt {
            identity: LaunchIdentity {
                attempt_id: run_id,
                machine_id: self.machine,
                project_id: selection.project,
                run_id,
                child_session_id,
                parent_session_id,
                terminal_id: Some(terminal),
            },
            claimed_task: None,
            docs_task: false,
            actor: selection.authority.actor.id,
            seat: match row
                .try_get::<_, Option<Value>>(4)
                .map_err(|_| SpawnError::Failed)?
            {
                Some(resumed) => Seat::Resumed {
                    previous_run: resumed["previous_run"]
                        .as_str()
                        .and_then(|id| id.parse().ok()),
                },
                None => Seat::Fresh,
            },
            placement: row
                .try_get::<_, Option<String>>(5)
                .map_err(|_| SpawnError::Failed)?
                .and_then(|key| PlacementAttempt::from_key(terminal, &key).ok()),
        };
        let settled = self
            .pool
            .transaction(None, async |tx| {
                settle::failed(
                    tx,
                    &prior,
                    "cancelled",
                    "Prior lease did not launch the agent",
                    true,
                    Some(&observed),
                )
                .await
            })
            .await
            .map_err(|_| SpawnError::Failed)?;
        if settled {
            self.release_settled_placement(&prior).await;
            let clean = row.try_get(6).map_err(|_| SpawnError::Failed)?;
            self.finish_retirement(run_id, clean).await;
        }
        Ok(())
    }
}

pub(super) async fn canonical_roots(paths: Vec<String>) -> Result<Vec<String>, String> {
    tokio::task::spawn_blocking(move || paths.into_iter().map(canonical_root).collect())
        .await
        .map_err(|_| "Could not validate external write roots".to_owned())?
}

fn canonical_root(path: String) -> Result<String, String> {
    let root = PathBuf::from(path)
        .canonicalize()
        .map_err(|_| "Could not resolve an external write root".to_owned())?;
    if !root.is_dir() {
        return Err("External write roots must be directories".to_owned());
    }
    root.into_os_string()
        .into_string()
        .map_err(|_| "Invalid external write root".to_owned())
}
