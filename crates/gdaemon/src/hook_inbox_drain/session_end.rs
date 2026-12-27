//! Recover committed end work without manufacturing a second hook.

use std::io;
use std::path::Path;

use gobby_core::postgres_pool::TransactionError;
use gobby_core::session_variables::SessionVariableMutation;
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Core, DispatchOutcome, ReplayBinding, ordinary, periodic};
use crate::hook_session_end::durable::superseded_keys;

pub struct PendingEnd {
    pub(crate) session: Uuid,
    pub(crate) machine: Uuid,
    pub(crate) project: Uuid,
    pub(crate) run: Option<Uuid>,
    pub(crate) source: String,
    pub(crate) external: String,
    pub(crate) key: String,
}

impl Core {
    pub(super) async fn marked_end(
        &self,
        key: &str,
        binding: ReplayBinding,
        live: bool,
        attempt: Option<&periodic::PeriodicAttempt>,
    ) -> anyhow::Result<Option<DispatchOutcome>> {
        let Some(session) = binding.session else {
            return Ok(None);
        };
        let row = self.pool.get().await?.query_opt(
            "SELECT agent_run_id, source, external_id, pending_session_end FROM sessions
             WHERE id = $1 AND machine_id = $2 AND project_id = $3 AND pending_session_end IS NOT NULL",
            &[&session.id, &binding.hub_machine, &session.project_id],
        ).await?;
        let Some(row) = row else { return Ok(None) };
        let mark: Value = row.try_get(3)?;
        let matches = mark["spool_key"].as_str() == Some(key);
        let superseded = superseded_keys(Some(&mark)).contains(&Value::String(key.to_owned()));
        if !matches && !superseded {
            return Ok(None);
        }
        if live {
            return Ok(Some(DispatchOutcome::Duplicate));
        }
        self.check_periodic(attempt)?;
        if superseded {
            return Ok(Some(DispatchOutcome::Archived("superseded_hook")));
        }
        Ok(Some(
            self.dispatch
                .recover_end(PendingEnd {
                    session: session.id,
                    machine: binding.hub_machine,
                    project: session.project_id,
                    run: row.try_get(0)?,
                    source: row.try_get(1)?,
                    external: row.try_get(2)?,
                    key: key.to_owned(),
                })
                .await,
        ))
    }

    pub(super) async fn recover_orphaned_ends(
        &self,
        attempt: Option<&periodic::PeriodicAttempt>,
        machine: Uuid,
    ) -> Result<(), super::HookError> {
        let rows = self
            .pool
            .get()
            .await
            .map_err(ordinary)?
            .query(
                "SELECT id, project_id, agent_run_id, source, external_id, pending_session_end
             FROM sessions WHERE machine_id = $1 AND pending_session_end IS NOT NULL ORDER BY id",
                &[&machine],
            )
            .await
            .map_err(ordinary)?;
        for row in rows {
            self.check_periodic(attempt).map_err(ordinary)?;
            let session = row.try_get(0).map_err(ordinary)?;
            let project = row.try_get(1).map_err(ordinary)?;
            let mark: Value = row.try_get(5).map_err(ordinary)?;
            let mut retired = superseded_keys(Some(&mark));
            if let Some(key) = mark["spool_key"].as_str()
                && self.end_envelope_absent(key).await.map_err(ordinary)?
            {
                let pending = PendingEnd {
                    session,
                    machine,
                    project,
                    run: row.try_get(2).map_err(ordinary)?,
                    source: row.try_get(3).map_err(ordinary)?,
                    external: row.try_get(4).map_err(ordinary)?,
                    key: key.to_owned(),
                };
                if matches!(
                    self.dispatch.recover_end(pending).await,
                    DispatchOutcome::Archived(_)
                ) {
                    let replacement =
                        (!retired.is_empty()).then(|| json!({ "superseded_keys": retired }));
                    self.remove_retired_end(session, machine, project, &mark, replacement)
                        .await
                        .map_err(ordinary)?;
                    continue;
                }
            }
            if retired.is_empty() {
                continue;
            }
            let original = retired.clone();
            retired.clear();
            for key in &original {
                if let Some(name) = key.as_str()
                    && self.end_envelope_absent(name).await.map_err(ordinary)?
                {
                    continue;
                }
                retired.push(key.clone());
            }
            if retired != original {
                let mut replacement = mark.clone();
                if retired.is_empty() {
                    if let Some(fields) = replacement.as_object_mut() {
                        fields.remove("superseded_keys");
                    }
                } else {
                    replacement["superseded_keys"] = Value::Array(retired);
                }
                let replacement = (replacement
                    .as_object()
                    .is_some_and(|fields| !fields.is_empty()))
                .then_some(replacement);
                self.remove_retired_end(session, machine, project, &mark, replacement)
                    .await
                    .map_err(ordinary)?;
            }
        }
        Ok(())
    }

    async fn end_envelope_absent(&self, key: &str) -> anyhow::Result<bool> {
        if self.ledger.is_active(key, None).await? {
            return Ok(false);
        }
        let inbox = self.inbox.clone();
        let key = key.to_owned();
        Ok(tokio::task::spawn_blocking(move || absent(&inbox, &key)).await??)
    }

    async fn remove_retired_end(
        &self,
        session: Uuid,
        machine: Uuid,
        project: Uuid,
        mark: &Value,
        replacement: Option<Value>,
    ) -> Result<(), TransactionError> {
        self.pool.fenced_transaction(Some(&SessionVariableMutation { session_id: session }), async |tx| {
            tx.execute(
                "UPDATE sessions SET pending_session_end = $5
                 WHERE id = $1 AND machine_id = $2 AND project_id = $3 AND pending_session_end = $4",
                &[&session, &machine, &project, &mark, &replacement],
            ).await?;
            Ok(())
        }).await
    }
}

fn absent(inbox: &Path, key: &str) -> io::Result<bool> {
    if !key
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Ok(false);
    }
    let name = format!("{key}.json");
    if !super::spool_gone(&inbox.join(&name))()? {
        return Ok(false);
    }
    let claimed = format!("{name}.");
    for entry in crate::hook_spool::directory(inbox)? {
        let entry = entry?;
        let entry = entry.file_name();
        let entry = entry.to_string_lossy();
        if entry.starts_with(&claimed) && entry.ends_with(super::PYTHON_CLAIM_SUFFIX) {
            return Ok(false);
        }
    }
    let suffix = format!(".{name}");
    for entry in crate::hook_spool::directory(&inbox.join(".drain-claims"))? {
        if entry?.file_name().to_string_lossy().ends_with(&suffix) {
            return Ok(false);
        }
    }
    Ok(true)
}
