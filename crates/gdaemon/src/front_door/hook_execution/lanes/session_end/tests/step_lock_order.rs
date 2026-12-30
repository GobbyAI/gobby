use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use gobby_agents::activation::{
    ActivationCommit, ActivationError, ActivationOutcome, commit_activation,
};
use gobby_agents::definitions::ActivationPolicy;
use gobby_core::postgres_pool::{Pool, Transaction};
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation};
use gobby_sessions::hook_rows::HookMutationScope;
use gobby_templates::{AgentDefinitionIdentity, AgentDefinitionPin, AgentRegistryRevision};
use serde_json::{Map, Value};
use tokio::sync::oneshot;
use uuid::Uuid;

use super::super::tests::with_step_lock_lanes;
use super::{LaneEnd, WakeBinding};
use crate::agent_workspaces::AgentWorkspaceBinding;

const BUDGET: Duration = Duration::from_secs(15);
const NEXT_AGENT: &str = "fixture-step-lock";

fn owner(session: Uuid, scope: HookMutationScope) -> WakeBinding<'static> {
    WakeBinding {
        session,
        scope,
        source: "claude",
        external_id: "end-lane-live",
    }
}

async fn backend(tx: &Transaction<'_>) -> Result<i32> {
    Ok(tx.query_one("SELECT pg_backend_pid()", &[]).await?.get(0))
}

async fn waiter(tx: &Transaction<'_>, blockers: &[i32], excluded: &[i32]) -> Result<i32> {
    tokio::time::timeout(BUDGET, async {
        loop {
            if let Some(row) = tx
                .query_opt(
                    "SELECT pid FROM pg_locks
                     WHERE NOT granted AND pid <> ALL($2::integer[])
                     AND pg_blocking_pids(pid) && $1::integer[]
                     ORDER BY pid LIMIT 1",
                    &[&blockers, &excluded],
                )
                .await?
            {
                return Ok(row.get(0));
            }
            // test-quality: allow SLEEP_IN_TEST -- bounded poll for catalog-confirmed lock waits
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .context("waiting for the fixture backend to block")?
}

async fn seed_step(pool: &Pool, session: Uuid) -> Result<()> {
    pool.transaction(None, async |tx| {
        tx.execute(
            "INSERT INTO agent_step_instances (id, session_id, agent_name, snapshot_json)
             VALUES (gen_random_uuid(), $1, 'end-lock-fixture', '{}'::jsonb)",
            &[&session],
        )
        .await?;
        Ok(())
    })
    .await
}

async fn step_count(pool: &Pool, session: Uuid) -> Result<i64> {
    pool.read_snapshot(async |tx| {
        Ok(tx
            .query_one(
                "SELECT count(*) FROM agent_step_instances WHERE session_id = $1",
                &[&session],
            )
            .await?
            .get(0))
    })
    .await
}

// Use the native activation transaction with a synthetic definition and no workspace binding.
async fn activate(pool: &Pool, session: Uuid, prior: Option<&str>, name: &str) -> Result<()> {
    let definition = AgentDefinitionPin {
        identity: AgentDefinitionIdentity {
            id: format!("synthetic-id:{name}"),
            name: name.into(),
            project_id: None,
            step_workflow_id: None,
        },
        revision: AgentRegistryRevision {
            agents: 1,
            agent_step_workflows: 1,
        },
        definition_hash: format!("synthetic-digest:{name}"),
    };
    let changes = Map::from_iter([
        ("_agent_type".into(), Value::String(name.into())),
        (
            "_agent_definition_hash".into(),
            Value::String(definition.definition_hash.clone()),
        ),
    ]);
    let outcome = commit_activation(
        pool,
        ActivationCommit::<AgentWorkspaceBinding> {
            session_id: session,
            definition: &definition,
            changes: &changes,
            definition_variable_names: &BTreeSet::new(),
            overlays: &Map::new(),
            expected_agent_type: prior,
            policy: ActivationPolicy {
                configured_base: None,
                relaunch: true,
                same_pin_noop: false,
            },
            workspace: None,
            reset_pane_label: false,
        },
    )
    .await
    .map_err(|error| match error {
        ActivationError::Variables(SessionVariableError::Transaction(error)) => error.into(),
        other => anyhow::Error::new(other),
    })?;
    match outcome {
        ActivationOutcome::Applied { variables, .. } => {
            ensure!(
                variables["_agent_type"] == name,
                "activation committed its definition"
            );
            Ok(())
        }
        ActivationOutcome::Held { status, .. } => anyhow::bail!("activation held: {status}"),
    }
}

fn sqlstate(error: &anyhow::Error) -> Option<&str> {
    error.chain().find_map(|cause| {
        cause
            .downcast_ref::<tokio_postgres::Error>()
            .and_then(tokio_postgres::Error::code)
            .map(tokio_postgres::error::SqlState::code)
    })
}

fn completed(cleanup: Result<()>, activation: Result<()>) {
    let cleanup_code = cleanup.as_ref().err().and_then(sqlstate);
    let activation_code = activation.as_ref().err().and_then(sqlstate);
    assert!(
        cleanup.is_ok() && activation.is_ok(),
        "cleanup and activation must finish (cleanup SQLSTATE {cleanup_code:?}, activation SQLSTATE {activation_code:?})"
    );
}

async fn activation_first(pool: &Pool, lane: &LaneEnd, owner: WakeBinding<'_>) -> Result<()> {
    let session = owner.session;
    let (ready_tx, ready_rx) = oneshot::channel();
    let (cleanup_tx, cleanup_rx) = oneshot::channel();
    let variables = SessionVariableMutation {
        session_id: session,
    };
    let gate = pool.transaction(Some(&variables), async |tx| -> Result<()> {
        let gate_pid = backend(tx).await?;
        ready_tx
            .send(())
            .map_err(|_| anyhow::anyhow!("no fixture monitor"))?;
        let activation_pid = waiter(tx, &[gate_pid], &[]).await?;
        cleanup_tx
            .send(())
            .map_err(|_| anyhow::anyhow!("cleanup never waited to start"))?;
        waiter(tx, &[activation_pid], &[]).await?;
        Ok(())
    });
    let cleanup = async {
        cleanup_rx.await?;
        lane.delete_step_instances(owner).await
    };
    let activation = async {
        ready_rx.await?;
        activate(pool, session, None, NEXT_AGENT).await
    };
    let (gate, activation, cleanup) = tokio::time::timeout(BUDGET * 2, async {
        tokio::join!(gate, activation, cleanup)
    })
    .await?;
    gate?;
    completed(cleanup, activation);
    Ok(())
}

async fn cleanup_first(pool: &Pool, lane: &LaneEnd, owner: WakeBinding<'_>) -> Result<()> {
    let session = owner.session;
    let (start_tx, start_rx) = oneshot::channel();
    let (activation_tx, activation_rx) = oneshot::channel();
    let gate = pool.transaction(None, async |tx| -> Result<()> {
        let gate_pid = backend(tx).await?;
        tx.query_one(
            "SELECT id FROM sessions WHERE id = $1 FOR UPDATE",
            &[&session],
        )
        .await?;
        start_tx
            .send(())
            .ok()
            .context("cleanup must still wait to start")?;
        let cleanup_pid = waiter(tx, &[gate_pid], &[]).await?;
        activation_tx
            .send(())
            .ok()
            .context("activation must still wait to start")?;
        let activation_pid = waiter(tx, &[gate_pid, cleanup_pid], &[cleanup_pid]).await?;
        ensure!(
            activation_pid != cleanup_pid,
            "distinct cleanup and activation backends"
        );
        Ok(())
    });
    let cleanup = async {
        start_rx.await?;
        lane.delete_step_instances(owner).await
    };
    let activation = async {
        activation_rx.await?;
        activate(pool, session, None, NEXT_AGENT).await
    };
    let (gate, cleanup, activation) = tokio::time::timeout(BUDGET * 2, async {
        tokio::join!(gate, cleanup, activation)
    })
    .await?;
    gate?;
    completed(cleanup, activation);
    Ok(())
}

#[test]
fn session_end_and_activation_finish_when_activation_starts_first() -> Result<()> {
    with_step_lock_lanes(async |pool, lane, session, scope| {
        seed_step(&pool, session).await?;
        activation_first(&pool, &lane, owner(session, scope)).await?;
        assert_eq!(step_count(&pool, session).await?, 0);
        Ok(())
    })
}

#[test]
fn session_end_and_activation_finish_when_cleanup_starts_first() -> Result<()> {
    with_step_lock_lanes(async |pool, lane, session, scope| {
        seed_step(&pool, session).await?;
        cleanup_first(&pool, &lane, owner(session, scope)).await?;
        assert_eq!(step_count(&pool, session).await?, 0);
        Ok(())
    })
}

#[test]
fn activation_and_session_end_each_clear_steps_in_the_same_scope() -> Result<()> {
    with_step_lock_lanes(async |pool, lane, session, scope| {
        let prior = "fixture-prior-agent";
        activate(&pool, session, None, prior).await?;
        seed_step(&pool, session).await?;
        activate(&pool, session, Some(prior), NEXT_AGENT).await?;
        assert_eq!(step_count(&pool, session).await?, 0);
        seed_step(&pool, session).await?;
        lane.delete_step_instances(owner(session, scope)).await?;
        assert_eq!(step_count(&pool, session).await?, 0);
        Ok(())
    })
}

#[test]
fn session_end_keeps_step_instances_when_scope_is_refused() -> Result<()> {
    with_step_lock_lanes(async |pool, lane, session, scope| {
        seed_step(&pool, session).await?;
        let mut wrong = owner(session, scope);
        wrong.scope.project_id = Uuid::nil();
        let error = lane
            .delete_step_instances(wrong)
            .await
            .expect_err("scope must be checked");
        assert_eq!(
            error.to_string(),
            "the session is outside the admitted scope"
        );
        assert_eq!(step_count(&pool, session).await?, 1);
        Ok(())
    })
}
