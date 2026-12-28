use anyhow::Result;
use chrono::{TimeDelta, Utc};
use gobby_agents::spawn_initial_variables::SpawnVariableReasoning;
use gobby_agents::spawn_prepare::{
    FreshSpawn, SpawnPrepareError, SpawnTaskLease, prepare_fresh_spawn,
};
use gobby_core::{domain_error::DomainErrorClass, postgres_pool::Pool};
use serde_json::{Map, Value, json};
use uuid::Uuid;

#[path = "support/activation_db.rs"]
#[allow(
    dead_code,
    reason = "this binary uses only the shared database fixture"
)]
mod activation_db;

use activation_db::{MACHINE, OTHER, PROJECT, SESSION, with_db};

const CHILD: Uuid = Uuid::from_u128(0x202601);
const RUN: Uuid = Uuid::from_u128(0x202602);
const TASK: Uuid = Uuid::from_u128(0x202603);
const FOREIGN_RUN: Uuid = Uuid::from_u128(0x202604);

fn fixture_spawn(variables: &Map<String, Value>) -> FreshSpawn<'_> {
    FreshSpawn {
        child_id: CHILD,
        run_id: RUN,
        external_id: None,
        parent_session_id: SESSION,
        project_id: PROJECT,
        machine_id: MACHINE,
        provider: "codex",
        agent_name: Some("synthetic-definition"),
        spawned_by_agent_id: Some("synthetic-parent-agent"),
        workflow_name: Some("synthetic-workflow"),
        git_branch: Some("fixture/spawn"),
        workspace_path: Some("/fixture/workspace"),
        owns_workspace: true,
        is_local: true,
        sandbox_enabled: true,
        sandbox_policy_hash: Some("fixture-policy"),
        prompt: "synthetic prompt",
        model: Some("fixture-model"),
        reasoning: SpawnVariableReasoning {
            requested_effort: Some("high"),
            effective_effort: Some("medium"),
            required: true,
            status: "resolved",
        },
        reasoning_message: Some("fixture effort"),
        timeout_seconds: Some(42.5),
        worktree_id: None,
        clone_id: None,
        claimed_session_id: Some(SESSION),
        task_lease: None,
        initial_variables: variables,
        resume_metadata: None,
    }
}

async fn seed_task(pool: &Pool) -> Result<()> {
    pool.get().await?.execute(
        "INSERT INTO tasks (id, project_id, title, seq_num) VALUES ($1, $2, 'Synthetic task', 1)",
        &[&TASK, &PROJECT],
    ).await?;
    Ok(())
}

async fn assert_absent_child(pool: &Pool) -> Result<()> {
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = $1),
                EXISTS(SELECT 1 FROM session_variables WHERE session_id = $1)",
            &[&CHILD],
        )
        .await?;
    assert!(!row.get::<_, bool>(0), "child creation must roll back");
    assert!(!row.get::<_, bool>(1), "variable seeding must roll back");
    Ok(())
}

#[test]
fn commits_child_variables_run_and_matching_task_lease() -> Result<()> {
    with_db(async |pool| {
        seed_task(&pool).await?;
        let seeds = Map::from_iter([("fixture_flag".into(), json!(true))]);
        let metadata = Map::from_iter([("fixture_resume".into(), json!("keep"))]);
        let mut spawn = fixture_spawn(&seeds);
        spawn.resume_metadata = Some(&metadata);
        let now = Utc::now();
        spawn.task_lease = Some(SpawnTaskLease {
            task_id: TASK,
            holder: "spawn-agent:fixture-1",
            now,
        });
        let prepared = prepare_fresh_spawn(&pool, &spawn)
            .await
            .expect("fresh preparation commits");
        assert_eq!(prepared.child.id, CHILD);
        assert_eq!(prepared.child.external_id, CHILD.to_string());
        assert_eq!(prepared.child.agent_depth, Some(1));
        assert_eq!(prepared.run_id, RUN);

        let row = pool.get().await?.query_one(
            "SELECT jsonb_build_object(
                     'external_id', s.external_id, 'parent', s.parent_session_id, 'run', s.agent_run_id,
                     'workflow', s.workflow_name, 'local', s.is_local, 'workspace', s.workspace_path,
                     'generation', s.workspace_generation, 'child_effort', s.reasoning_effort,
                     'seed', v.variables -> 'fixture_flag', 'child', r.child_session_id,
                     'status', r.status, 'model', r.model, 'task', r.task_id, 'prompt', r.prompt,
                     'resume', r.resume_metadata_json, 'lease_run', d.run_id,
                     'holder', d.lease_holder, 'action', d.action_kind,
                     'ttl', extract(epoch FROM d.lease_until - d.updated_at)::int)
               FROM sessions s JOIN session_variables v ON v.session_id = s.id
               JOIN agent_runs r ON r.id = s.agent_run_id
               JOIN task_dispatch_mutex d ON d.task_id = r.task_id WHERE s.id = $1",
            &[&CHILD],
        ).await?;
        assert_eq!(
            row.get::<_, Value>(0),
            json!({
                "external_id": CHILD.to_string(), "parent": SESSION, "run": RUN, "workflow": "synthetic-workflow",
                "local": true, "workspace": "/fixture/workspace", "generation": 1, "child_effort": "medium",
                "seed": true, "child": CHILD, "status": "pending", "model": "fixture-model", "task": TASK,
                "prompt": "synthetic prompt", "resume": {"fixture_resume": "keep", "spawn_lease_run_id": RUN},
                "lease_run": RUN, "holder": "spawn-agent:fixture-1", "action": "spawn_agent", "ttl": 600
            })
        );
        Ok(())
    })
}

#[test]
fn commits_a_spawn_without_a_task_without_creating_a_lease() -> Result<()> {
    with_db(async |pool| {
        let variables = Map::new();
        let mut spawn = fixture_spawn(&variables);
        spawn.external_id = Some("fixture-native-external-id");
        let prepared = prepare_fresh_spawn(&pool, &spawn)
            .await
            .expect("unleased spawn commits");
        assert_eq!(prepared.child.external_id, "fixture-native-external-id");
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT task_id, resume_metadata_json, (SELECT count(*) FROM task_dispatch_mutex),
                    EXISTS(SELECT 1 FROM session_variables WHERE session_id = $2)
               FROM agent_runs WHERE id = $1",
                &[&RUN, &CHILD],
            )
            .await?;
        assert_eq!(row.get::<_, Option<Uuid>>(0), None);
        assert_eq!(row.get::<_, Option<Value>>(1), None);
        assert_eq!(row.get::<_, i64>(2), 0);
        assert!(
            !row.get::<_, bool>(3),
            "an empty seed does not create variables"
        );
        Ok(())
    })
}

#[test]
fn a_held_lease_preserves_the_winner_and_rolls_back_the_spawn() -> Result<()> {
    with_db(async |pool| {
        seed_task(&pool).await?;
        let now = Utc::now();
        let until = now + TimeDelta::minutes(10);
        pool.get().await?.execute(
            "INSERT INTO task_dispatch_mutex (task_id, lease_until, lease_holder, run_id, action_kind)
             VALUES ($1, $2, 'existing-holder', $3, 'spawn_agent')",
            &[&TASK, &until, &FOREIGN_RUN],
        ).await?;
        let seeds = Map::from_iter([("fixture_flag".into(), json!(true))]);
        let mut spawn = fixture_spawn(&seeds);
        spawn.task_lease = Some(SpawnTaskLease {
            task_id: TASK,
            holder: "new-holder",
            now,
        });
        let result = prepare_fresh_spawn(&pool, &spawn).await;
        assert!(
            matches!(result, Err(SpawnPrepareError::LeaseConflict)),
            "{:?}",
            result.err()
        );
        assert_absent_child(&pool).await?;
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT lease_holder, run_id, EXISTS(SELECT 1 FROM agent_runs WHERE id = $2)
               FROM task_dispatch_mutex WHERE task_id = $1",
                &[&TASK, &RUN],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), "existing-holder");
        assert_eq!(row.get::<_, Uuid>(1), FOREIGN_RUN);
        assert!(!row.get::<_, bool>(2), "pending run must roll back");
        Ok(())
    })
}

#[test]
fn existing_run_id_is_refused_and_its_row_is_preserved() -> Result<()> {
    with_db(async |pool| {
        pool.get().await?.execute(
            "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, status, prompt)
             VALUES ($1, $2, $3, 'codex', 'running', 'earlier prompt')",
            &[&RUN, &MACHINE, &SESSION],
        ).await?;
        let seeds = Map::from_iter([("fixture_flag".into(), json!(true))]);
        let result = prepare_fresh_spawn(&pool, &fixture_spawn(&seeds)).await;
        assert!(
            matches!(result, Err(SpawnPrepareError::RunConflict)),
            "{:?}",
            result.err()
        );
        assert_absent_child(&pool).await?;
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT status, prompt, child_session_id FROM agent_runs WHERE id = $1",
                &[&RUN],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), "running");
        assert_eq!(row.get::<_, String>(1), "earlier prompt");
        assert_eq!(row.get::<_, Option<Uuid>>(2), None);
        Ok(())
    })
}

#[test]
fn external_identity_collision_preserves_the_existing_session() -> Result<()> {
    with_db(async |pool| {
        let seeds = Map::from_iter([("fixture_flag".into(), json!(true))]);
        let mut spawn = fixture_spawn(&seeds);
        spawn.external_id = Some("other");
        let result = prepare_fresh_spawn(&pool, &spawn).await;
        assert!(
            matches!(&result, Err(SpawnPrepareError::Child(error)) if error.class() == DomainErrorClass::Conflict),
            "{:?}",
            result.err()
        );
        assert_absent_child(&pool).await?;
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT external_id, agent_run_id, EXISTS(SELECT 1 FROM agent_runs WHERE id = $2),
                    EXISTS(SELECT 1 FROM session_variables WHERE session_id = $1)
               FROM sessions WHERE id = $1",
                &[&OTHER, &RUN],
            )
            .await?;
        assert_eq!(row.get::<_, String>(0), "other");
        assert_eq!(row.get::<_, Option<Uuid>>(1), None);
        assert!(!row.get::<_, bool>(2), "run was never committed");
        assert!(
            !row.get::<_, bool>(3),
            "the existing child was never seeded"
        );
        Ok(())
    })
}
