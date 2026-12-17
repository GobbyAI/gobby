use anyhow::{Result, anyhow};
use gobby_core::domain_error::DomainErrorClass;
use gobby_core::hub_identity::system_session_id;
use gobby_sessions::fresh_child::{FreshChild, create_fresh_child_in};
use serde_json::{Map, Value, json};
use uuid::Uuid;

mod support;

use support::{MACHINE, PROJECT, SESSION, with_session};

const CHILD: Uuid = Uuid::from_u128(0x32000000000040008000000000000030);
const GRANDCHILD: Uuid = Uuid::from_u128(0x32000000000040008000000000000031);
const RUN: Uuid = Uuid::from_u128(0x32000000000040008000000000000032);
const OTHER_PROJECT: Uuid = Uuid::from_u128(0x32000000000040008000000000000033);
const UNKNOWN: Uuid = Uuid::from_u128(0x32000000000040008000000000000034);

fn child(id: Uuid, parent: Uuid) -> FreshChild<'static> {
    FreshChild {
        id,
        external_id: None,
        machine_id: MACHINE,
        source: "codex",
        project_id: PROJECT,
        parent_session_id: parent,
        agent_run_id: None,
        git_branch: None,
        spawned_by_agent_id: None,
        workflow_name: None,
        is_local: false,
        sandbox_enabled: None,
        sandbox_policy_hash: None,
        workspace_path: None,
        reasoning_effort: None,
    }
}

async fn stored(pool: &gobby_core::postgres_pool::Pool, id: Uuid) -> Result<Value> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT json_build_object(
                 'external_id', external_id, 'parent_session_id', parent_session_id,
                 'agent_run_id', agent_run_id, 'agent_depth', agent_depth,
                 'spawned_by_agent_id', spawned_by_agent_id, 'workflow_name', workflow_name,
                 'is_local', is_local, 'sandbox_enabled', sandbox_enabled,
                 'sandbox_policy_hash', sandbox_policy_hash, 'workspace_path', workspace_path,
                 'workspace_generation', workspace_generation,
                 'reasoning_effort', reasoning_effort, 'session_type', session_type,
                 'status', status, 'seq_num', seq_num, 'project_id', project_id,
                 'transcript_path', transcript_path, 'terminal_context', terminal_context
             )::text FROM sessions WHERE id = $1",
            &[&id],
        )
        .await?;
    Ok(serde_json::from_str(&row.get::<_, String>(0))?)
}

/// Ages the machine's heartbeat past the touch interval and returns it, so a later
/// write to it shows.
async fn age_heartbeat(pool: &gobby_core::postgres_pool::Pool) -> Result<String> {
    pool.get()
        .await?
        .execute(
            "UPDATE machines SET last_seen = now() - INTERVAL '1 day' WHERE id = $1",
            &[&MACHINE],
        )
        .await?;
    heartbeat(pool).await
}

async fn heartbeat(pool: &gobby_core::postgres_pool::Pool) -> Result<String> {
    Ok(pool
        .get()
        .await?
        .query_one(
            "SELECT last_seen::text FROM machines WHERE id = $1",
            &[&MACHINE],
        )
        .await?
        .get(0))
}

async fn all_sessions(pool: &gobby_core::postgres_pool::Pool) -> Result<Vec<String>> {
    Ok(pool
        .get()
        .await?
        .query(
            "SELECT row_to_json(s)::text FROM sessions s ORDER BY id",
            &[],
        )
        .await?
        .iter()
        .map(|row| row.get(0))
        .collect())
}

#[test]
fn fresh_child_stores_the_python_child_row_under_the_callers_id() -> Result<()> {
    with_session("active", async |pool| {
        let created = pool
            .transaction(None, async |tx| -> Result<_> {
                tx.execute("SET CONSTRAINTS sessions_agent_run_id_fkey DEFERRED", &[])
                    .await?;
                let full = FreshChild {
                    agent_run_id: Some(RUN),
                    git_branch: Some("synthetic-branch"),
                    spawned_by_agent_id: Some("synthetic-agent"),
                    workflow_name: Some("synthetic-flow"),
                    is_local: true,
                    sandbox_enabled: Some(true),
                    sandbox_policy_hash: Some("synthetic-hash"),
                    workspace_path: Some("/fixture/workspace"),
                    reasoning_effort: Some("high"),
                    ..child(CHILD, SESSION)
                };
                let row = create_fresh_child_in(tx, &full).await?.into_row();
                tx.execute(
                    "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                             provider, prompt)
                     VALUES ($1, $2, $3, $4, 'codex', 'fixture')",
                    &[&RUN, &MACHINE, &SESSION, &CHILD],
                )
                .await?;
                Ok(row)
            })
            .await?;
        assert_eq!(created.id, CHILD);
        assert_eq!(
            stored(&pool, CHILD).await?,
            json!({
                "external_id": CHILD.to_string(),
                "parent_session_id": SESSION,
                "agent_run_id": RUN,
                "agent_depth": 1,
                "spawned_by_agent_id": "synthetic-agent",
                "workflow_name": "synthetic-flow",
                "is_local": true,
                "sandbox_enabled": true,
                "sandbox_policy_hash": "synthetic-hash",
                "workspace_path": "/fixture/workspace",
                "workspace_generation": 1,
                "reasoning_effort": "high",
                "session_type": "terminal",
                "status": "active",
                "seq_num": 10,
                "project_id": PROJECT,
                "transcript_path": null,
                "terminal_context": null,
            }),
        );

        pool.transaction(None, async |tx| -> Result<_> {
            let native = FreshChild {
                external_id: Some("native-external"),
                ..child(GRANDCHILD, CHILD)
            };
            Ok(create_fresh_child_in(tx, &native).await?.into_row())
        })
        .await?;
        let grandchild = stored(&pool, GRANDCHILD).await?;
        assert_eq!(grandchild["external_id"], "native-external");
        assert_eq!(grandchild["agent_depth"], 2);
        assert_eq!(grandchild["is_local"], false);
        assert_eq!(grandchild["workspace_generation"], 0);
        assert_eq!(grandchild["seq_num"], 11);
        Ok(())
    })
}

#[test]
fn fresh_child_refuses_a_taken_id_or_external_identity_without_writing() -> Result<()> {
    with_session("active", async |pool| {
        pool.get()
            .await?
            .execute(
                "INSERT INTO projects (id, name) VALUES ($1, 'fixture-away')",
                &[&OTHER_PROJECT],
            )
            .await?;
        let aged = age_heartbeat(&pool).await?;
        let before = all_sessions(&pool).await?;
        let elsewhere = FreshChild {
            external_id: Some("fixture-session"),
            project_id: OTHER_PROJECT,
            ..child(CHILD, SESSION)
        };
        // One create per transaction: each takes the session registration lock.
        for (attempt, what) in [
            (child(SESSION, SESSION), "a taken id"),
            (elsewhere, "a taken external identity"),
            (
                child(SESSION, system_session_id(MACHINE)),
                "a taken id under an absent system parent",
            ),
        ] {
            pool.transaction(None, async |tx| -> Result<_> {
                let refused = create_fresh_child_in(tx, &attempt)
                    .await
                    .err()
                    .ok_or_else(|| anyhow!("{what} was accepted"))?;
                assert_eq!(refused.class(), DomainErrorClass::Conflict, "{what}");
                // The refusal left the caller's transaction usable.
                tx.query_one("SELECT 1", &[]).await?;
                Ok(())
            })
            .await?;
        }
        // Nothing was written: the system parent is still absent and the heartbeat
        // is untouched.
        assert_eq!(all_sessions(&pool).await?, before);
        assert_eq!(heartbeat(&pool).await?, aged);
        let created = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(create_fresh_child_in(tx, &child(CHILD, SESSION))
                    .await?
                    .into_row())
            })
            .await?;
        assert_eq!(created.seq_num, Some(10));
        assert_ne!(
            heartbeat(&pool).await?,
            aged,
            "a created child touches the machine"
        );
        Ok(())
    })
}

#[test]
fn fresh_child_refuses_an_unknown_machine_or_parent_without_writing() -> Result<()> {
    with_session("active", async |pool| {
        let aged = age_heartbeat(&pool).await?;
        let before = all_sessions(&pool).await?;
        pool.transaction(None, async |tx| -> Result<_> {
            let machine = FreshChild {
                machine_id: UNKNOWN,
                ..child(CHILD, SESSION)
            };
            let refused = create_fresh_child_in(tx, &machine)
                .await
                .err()
                .ok_or_else(|| anyhow!("an unknown machine was accepted"))?;
            assert_eq!(refused.class(), DomainErrorClass::Missing);
            let refused = create_fresh_child_in(tx, &child(CHILD, UNKNOWN))
                .await
                .err()
                .ok_or_else(|| anyhow!("a missing parent was accepted"))?;
            assert_eq!(refused.class(), DomainErrorClass::Missing);
            tx.query_one("SELECT 1", &[]).await?;
            Ok(())
        })
        .await?;
        assert_eq!(all_sessions(&pool).await?, before);
        assert_eq!(heartbeat(&pool).await?, aged);
        Ok(())
    })
}

#[test]
fn fresh_child_restores_an_absent_system_parent() -> Result<()> {
    with_session("active", async |pool| {
        let system = system_session_id(MACHINE);
        let aged = age_heartbeat(&pool).await?;
        let created = pool
            .transaction(None, async |tx| -> Result<_> {
                Ok(create_fresh_child_in(tx, &child(CHILD, system))
                    .await?
                    .into_row())
            })
            .await?;
        assert_eq!(created.agent_depth, Some(1));
        let restored = pool
            .get()
            .await?
            .query_one(
                "SELECT source, agent_depth, machine_id, parent_session_id IS NULL
                 FROM sessions WHERE id = $1",
                &[&system],
            )
            .await?;
        assert_eq!(restored.get::<_, String>(0), "system");
        assert_eq!(restored.get::<_, Option<i32>>(1), Some(0));
        assert_eq!(restored.get::<_, Uuid>(2), MACHINE);
        assert!(
            restored.get::<_, bool>(3),
            "the system session has no parent"
        );
        assert_ne!(
            heartbeat(&pool).await?,
            aged,
            "a created child touches the machine"
        );
        Ok(())
    })
}

#[test]
fn seed_variables_merge_into_the_fresh_child_only() -> Result<()> {
    with_session("active", async |pool| {
        let parent_before = stored_variables(&pool, SESSION).await?;
        let mut seed = Map::new();
        seed.insert("_agent_type".into(), json!("synthetic"));
        seed.insert("count".into(), json!(1));
        // One create per transaction: each takes the session registration lock.
        for (id, variables) in [(CHILD, seed), (GRANDCHILD, Map::new())] {
            pool.transaction(None, async |tx| -> Result<_> {
                let created = create_fresh_child_in(tx, &child(id, SESSION)).await?;
                created.seed_variables(&variables).await?;
                Ok(())
            })
            .await?;
        }
        assert_eq!(
            stored_variables(&pool, CHILD).await?,
            Some(json!({"_agent_type": "synthetic", "count": 1})),
        );
        assert_eq!(stored_variables(&pool, GRANDCHILD).await?, None);
        assert_eq!(stored_variables(&pool, SESSION).await?, parent_before);
        Ok(())
    })
}

async fn stored_variables(
    pool: &gobby_core::postgres_pool::Pool,
    id: Uuid,
) -> Result<Option<Value>> {
    Ok(pool
        .get()
        .await?
        .query_opt(
            "SELECT variables::text FROM session_variables WHERE session_id = $1",
            &[&id],
        )
        .await?
        .map(|row| serde_json::from_str(&row.get::<_, String>(0)))
        .transpose()?)
}
