//! Retire each hub credential generation once its machine-local run is durably parked.

use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::{FenceCapture, Pool, TransactionError, quote_identifier};
use gobby_core::schema::auth_schema_for;
use uuid::Uuid;

use super::{RunReadError, SPEAKS_FOR_RUN};

struct ParkedBinding {
    run: Uuid,
    execution: Uuid,
    generation: i32,
}

const PARKED: &str = "run.status = 'cancelled' AND run.terminal_reason = 'daemon_stop'
    AND run.resume_metadata_json -> 'reconciliation_pending' = 'true'::jsonb";
const RETRY: &str = "Managed access revocation for a parked run will be retried";

/// The quoted name of the credential schema that belongs to the pool's schema.
pub(in crate::runs) async fn schema(pool: &Pool) -> Result<String, RunReadError> {
    let client = pool.get().await.map_err(TransactionError::from)?;
    let row = client
        .query_one("SELECT current_schema()::text", &[])
        .await
        .map_err(TransactionError::from)?;
    let name: &str = row.get(0);
    Ok(quote_identifier(&auth_schema_for(name)).map_err(DomainError::internal)?)
}

/// Bindings of parked runs whose terminal has exited or lost its host. Processes may outlive
/// a dead host, so an orphaned terminal does not delay the revocation.
pub(super) fn parked_source(auth: &str) -> String {
    format!(
        "FROM {auth}.managed_binding_states($1) binding
         JOIN agent_runs run ON run.id = binding.agent_run_id
         JOIN terminals terminal ON terminal.id = run.terminal_id AND {SPEAKS_FOR_RUN}
          AND terminal.machine_id = run.machine_id AND terminal.state IN ('exited', 'orphaned')
         WHERE binding.owner_kind = 'agent_run' AND run.machine_id = $1 AND {PARKED}"
    )
}

async fn parked_bindings(
    pool: &Pool,
    auth: &str,
    machine: Uuid,
    selected: Option<&[Uuid]>,
    excluded: &[Uuid],
) -> Result<Vec<ParkedBinding>, RunReadError> {
    let source = parked_source(auth);
    let client = pool.get().await.map_err(TransactionError::from)?;
    let rows = client
        .query(
            &format!(
                "SELECT run.id, binding.managed_execution_id, binding.credential_generation {source}
           AND ($2::uuid[] IS NULL OR run.id = ANY($2)) AND NOT run.id = ANY($3)
         ORDER BY run.id, binding.credential_generation"
            ),
            &[&machine, &selected, &excluded],
        )
        .await
        .map_err(TransactionError::from)?;
    Ok(rows
        .into_iter()
        .map(|row| ParkedBinding {
            run: row.get(0),
            execution: row.get(1),
            generation: row.get(2),
        })
        .collect())
}

pub(super) async fn revoke_parked(
    pool: &Pool,
    fence: &FenceCapture,
    machine: Uuid,
    selected: Option<&[Uuid]>,
    excluded: &[Uuid],
) -> Result<(), RunReadError> {
    fence.with_current_binding(pool, || ())?;
    let candidates = async {
        let auth = schema(pool).await?;
        let bindings = parked_bindings(pool, &auth, machine, selected, excluded).await?;
        Ok::<_, RunReadError>((auth, bindings))
    }
    .await;
    let (auth, bindings) = match candidates {
        Ok(candidates) => candidates,
        Err(_) => {
            tracing::warn!(target: "gobby.agents", "{RETRY}");
            return Ok(());
        }
    };
    for binding in bindings {
        fence.with_current_binding(pool, || ())?;
        let retained = pool
            .fenced_transaction(None, async |tx| -> Result<bool, TransactionError> {
                let parked = tx
                    .query_opt(
                        &format!(
                            "SELECT run.terminal_id FROM agent_runs run
                 WHERE run.id = $1 AND run.machine_id = $2 AND {PARKED} FOR SHARE"
                        ),
                        &[&binding.run, &machine],
                    )
                    .await?;
                let Some(terminal) = parked.and_then(|row| row.get::<_, Option<Uuid>>(0)) else {
                    return Ok(false);
                };
                // A new reference to the terminal takes a key lock on its row. Only FOR UPDATE
                // excludes that until the revocation commits, and only a later statement sees
                // a reference that was committed while this one waited.
                tx.query_opt(
                    "SELECT 1 FROM terminals WHERE id = $1 FOR UPDATE",
                    &[&terminal],
                )
                .await?;
                let proof = tx
                    .query_opt(
                        &format!(
                            "SELECT terminal.id FROM terminals terminal, agent_runs run
                 WHERE terminal.id = $1 AND terminal.machine_id = $2 AND run.id = $3
                   AND {SPEAKS_FOR_RUN} AND terminal.state IN ('exited', 'orphaned')"
                        ),
                        &[&terminal, &machine, &binding.run],
                    )
                    .await?;
                if proof.is_none() {
                    return Ok(false);
                }
                fence.with_current_binding(pool, || ())?;
                tx.query_one(
                    &format!("SELECT {auth}.revoke_principal($1, $2)"),
                    &[&binding.execution, &binding.generation],
                )
                .await?;
                let result = tx
                    .query_one(
                        &format!(
                            "SELECT EXISTS (SELECT 1 FROM {auth}.managed_binding_states($1)
                 WHERE managed_execution_id = $2 AND credential_generation = $3)"
                        ),
                        &[&machine, &binding.execution, &binding.generation],
                    )
                    .await?;
                fence.with_current_binding(pool, || ())?;
                Ok(result.get(0))
            })
            .await;
        match retained {
            Ok(false) => {}
            Err(error @ (TransactionError::Stale(_) | TransactionError::Unfenced)) => {
                return Err(error.into());
            }
            Ok(true) | Err(_) => tracing::warn!(target: "gobby.agents", "{RETRY}"),
        }
    }
    Ok(())
}
