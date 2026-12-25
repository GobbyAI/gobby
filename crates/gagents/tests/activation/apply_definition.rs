use anyhow::{Result, bail};
use gobby_agents::apply_definition::{
    ActivationTask, ApplyDefinitionAnswer, ApplyDefinitionInput, apply_agent_definition,
};
use gobby_agents::definition_changes::{definition_pin, resolved_body};
use gobby_agents::step_recovery::{StepRecovery, StepRecoveryError};
use gobby_agents::workspaces::definition_binding::{WorkspaceRebind, WorkspaceUnavailable};
use gobby_core::postgres_pool::Pool;
use gobby_templates::{Definition, resolve_definition};
use serde_json::{Value, json};
use std::fmt::{Debug, Write as _};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};
use uuid::Uuid;

use super::db::{
    LIVE_PANE, OTHER, PENDING_PANE, PROJECT, SESSION, batch, put_variables, rows_snapshot,
    seed_panes, stored_variables, with_db,
};
use super::definition_binding::{BindingCall, FixtureDefinitionWorkspaceBinding};
use super::{EDIT_LEDGERS, ledgers, object, stored_ledgers};

const AGENT: &str = "fixture-apply-agent";
const FIRST_STEP: &str = "fixture-begin";
const FOLDER: &str = "/fixture/apply-agent";
const MOVED_FOLDER: &str = "/fixture/apply-agent-moved";
const BAD_SKILL: &str = "fixture-malformed-skill";

fn body() -> Value {
    json!({
        "provider": "inherit",
        "surfaces": ["persona"],
        "prompts": {"persona": "Fixture persona."},
        "workflows": {"rule_selectors": {"include": ["tag:fixture-apply"]}},
    })
}

fn input(agent: &str) -> ApplyDefinitionInput<'_> {
    ApplyDefinitionInput {
        session_id: SESSION,
        agent,
        variables: None,
        cli_source: None,
        relaunch: false,
        configured_base: None,
        task: ActivationTask::None,
    }
}

async fn apply(
    pool: &Pool,
    binding: &FixtureDefinitionWorkspaceBinding,
    input: ApplyDefinitionInput<'_>,
) -> Result<ApplyDefinitionAnswer> {
    apply_agent_definition(pool, binding, input)
        .await
        .map_err(Into::into)
}

async fn seed_definition(pool: &Pool, name: &str, enabled: bool, body: &Value) -> Result<Uuid> {
    let id = Uuid::new_v4();
    pool.get()
        .await?
        .execute(
            "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES ($1, $2, $3, $4, 'custom')",
            &[&id, &name, &enabled, body],
        )
        .await?;
    Ok(id)
}

async fn seed_workflow(pool: &Pool, definition_id: Uuid) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO agent_step_workflows (id, agent_definition_id, steps_json)
             VALUES (gen_random_uuid(), $1, $2)",
            &[&definition_id, &json!([{"name": FIRST_STEP}])],
        )
        .await?;
    Ok(())
}

async fn pin(pool: &Pool, source: &str) -> Result<String> {
    let definition = pool
        .transaction(None, async |tx| {
            resolve_definition(tx, AGENT, Some(PROJECT))
                .await
                .map_err(anyhow::Error::from)
        })
        .await?;
    let Definition::Found(definition) = definition else {
        bail!("missing or invalid fixture definition {AGENT}");
    };
    let body = resolved_body(definition.body.normalized(), Some(source));
    definition_pin(&body).map_err(Into::into)
}

fn workspace(folder: &str) -> WorkspaceRebind<String> {
    WorkspaceRebind {
        dir: folder.into(),
        receipt: "fixture-apply-workspace-receipt".into(),
    }
}

fn unchanged() -> Value {
    json!({"success": true, "status": "unchanged", "agent": AGENT})
}

fn refusal(code: &str, error: &str) -> Value {
    json!({"success": false, "error_code": code, "error": error})
}

#[test]
fn definition_refusals_follow_precedence_and_list_sorted_choices() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, "fixture-apply-z", true, &body()).await?;
        seed_definition(&pool, "fixture-apply-a", true, &body()).await?;
        let mut invalid = body();
        invalid["workflows"] = json!(5);
        seed_definition(&pool, "fixture-apply-invalid", false, &invalid).await?;

        let mut pipeline = body();
        pipeline["workflows"]["pipeline"] = json!("fixture-apply-pipeline");
        let mut spawn_only = pipeline.clone();
        spawn_only["surfaces"] = json!(["spawn"]);
        spawn_only["prompts"] = json!({"agent": "Fixture agent."});
        let mut disabled = spawn_only.clone();
        disabled["enabled"] = json!(false);
        seed_definition(&pool, "fixture-apply-row-disabled", false, &spawn_only).await?;
        seed_definition(&pool, "fixture-apply-body-disabled", true, &disabled).await?;
        seed_definition(&pool, "fixture-apply-spawn-only", true, &spawn_only).await?;
        seed_definition(&pool, "fixture-apply-with-pipeline", true, &pipeline).await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([]);

        for (name, code, error, invalid_name) in [
            (
                "fixture-apply-missing",
                "unknown_agent_definition",
                "Agent definition 'fixture-apply-missing' not found",
                None,
            ),
            (
                "fixture-apply-invalid",
                "unknown_agent_definition",
                "Agent definition 'fixture-apply-invalid' not found",
                Some("fixture-apply-invalid"),
            ),
            (
                "fixture-apply-row-disabled",
                "agent_definition_disabled",
                "Agent definition 'fixture-apply-row-disabled' is disabled",
                None,
            ),
            (
                "fixture-apply-body-disabled",
                "agent_definition_disabled",
                "Agent definition 'fixture-apply-body-disabled' is disabled",
                None,
            ),
            (
                "fixture-apply-spawn-only",
                "persona_surface_missing",
                "Agent 'fixture-apply-spawn-only' lacks the persona surface",
                None,
            ),
            (
                "fixture-apply-with-pipeline",
                "pipeline_requires_spawn",
                "Agent 'fixture-apply-with-pipeline' requires a pipeline spawn",
                None,
            ),
        ] {
            let result = apply(&pool, &binding, input(name)).await?;
            let mut expected = refusal(code, error);
            expected["choices"] = json!(["fixture-apply-a", "fixture-apply-z"]);
            assert_eq!(result.answer, expected, "definition refusal for {name}");
            assert_eq!(result.invalid_definition.as_deref(), invalid_name);
        }
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

#[test]
fn each_spawned_sign_refuses_before_definition_resolution() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            &format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt)
                 SELECT '{SESSION}', machine_id, '{OTHER}', 'codex', 'fixture'
                 FROM sessions WHERE id = '{SESSION}'"
            ),
        )
        .await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([]);
        for (spawned, run, depth) in [(true, None, 0), (false, Some(SESSION), 0), (false, None, 1)]
        {
            put_variables(&pool, &json!({"is_spawned_agent": spawned})).await?;
            pool.get()
                .await?
                .execute(
                    "UPDATE sessions SET agent_run_id = $1, agent_depth = $2 WHERE id = $3",
                    &[&run, &depth, &SESSION],
                )
                .await?;
            let result = apply(&pool, &binding, input(AGENT)).await?;
            assert_eq!(
                result.answer,
                refusal(
                    "spawned_session_definition_fixed",
                    "Spawned session definition is fixed"
                ),
                "spawned refusal for variable={spawned}, run={run:?}, depth={depth}"
            );
        }
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

#[test]
fn refused_task_follows_unchanged_and_precedes_collision() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, AGENT, true, &body()).await?;
        let hash = pin(&pool, "codex").await?;
        put_variables(
            &pool,
            &json!({"_agent_type": AGENT, "_agent_definition_hash": hash}),
        )
        .await?;
        let caller = object(json!({"_agent_type": "fixture-spoof"}));
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER))]);
        let request = || ApplyDefinitionInput {
            task: ActivationTask::Refused,
            variables: Some(&caller),
            ..input(AGENT)
        };
        let result = apply(&pool, &binding, request()).await?;
        assert_eq!(
            result.answer,
            unchanged(),
            "unchanged wins over a refused task"
        );
        assert!(matches!(
            &binding.take_calls()[..],
            [BindingCall::BindUnchanged(_)]
        ));

        put_variables(
            &pool,
            &json!({"_agent_type": AGENT, "_agent_definition_hash": "old"}),
        )
        .await?;
        let before = rows_snapshot(&pool).await?;
        let result = apply(&pool, &binding, request()).await?;
        assert_eq!(
            result.answer,
            refusal(
                "task_unresolved",
                "The activation task could not be resolved"
            ),
            "task refusal wins over variable collision"
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

#[test]
fn caller_collisions_refuse_without_writes() -> Result<()> {
    with_db(async |pool| {
        let mut definition = body();
        definition["workflows"]["variables"] = json!({"fixture_owned": true});
        seed_definition(&pool, AGENT, true, &definition).await?;
        put_variables(&pool, &json!({"fixture_kept": 1})).await?;
        let before = rows_snapshot(&pool).await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([]);
        let caller = object(json!({
            "_agent_type": "fixture-spoof",
            "enforce_fixture": true,
            "fixture_owned": false,
            "operator_claim_hold": true,
            "assigned_task_id": "#2",
        }));
        let result = apply(
            &pool,
            &binding,
            ApplyDefinitionInput {
                variables: Some(&caller),
                task: ActivationTask::Resolved { reference: "#1" },
                ..input(AGENT)
            },
        )
        .await?;
        assert_eq!(
            result.answer,
            refusal(
                "variable_collision",
                "Caller variables collide with reserved or definition-owned keys: _agent_type, assigned_task_id, enforce_fixture, fixture_owned, operator_claim_hold",
            ),
            "report all colliding caller keys"
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

#[test]
fn applied_answer_reports_counts_overlays_and_step_instance() -> Result<()> {
    with_db(async |pool| {
        let mut definition = body();
        definition["blocked_tools"] = json!(["fixture-native-tool"]);
        definition["blocked_mcp_tools"] = json!(["fixture-mcp:fixture-tool"]);
        let definition_id = seed_definition(&pool, AGENT, true, &definition).await?;
        seed_workflow(&pool, definition_id).await?;
        batch(
            &pool,
            r#"INSERT INTO rule_definitions (id, name, source, tags, definition_json)
               VALUES (gen_random_uuid(), 'fixture-apply-rule', 'custom', '["fixture-apply"]', '{}');
               INSERT INTO skills (id, name, description, content, enabled)
               VALUES (gen_random_uuid(), 'fixture-apply-skill', 'Fixture description', 'Fixture content', false);"#,
        )
        .await?;
        seed_panes(&pool).await?;
        put_variables(
            &pool,
            &json!({
                "_clear_identity_reset": true,
                "_persona_name": "fixture-previous-persona",
                "_agent_context_injected": true,
                "_agent_identity_reinject": false,
                "assigned_task_id": "#1",
            }),
        )
        .await?;
        let caller = object(json!({"fixture_caller": {"count": 7}}));
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER))]);
        let expected_pin = pin(&pool, "claude").await?;
        let result = apply(
            &pool,
            &binding,
            ApplyDefinitionInput {
                variables: Some(&caller),
                cli_source: Some("claude"),
                task: ActivationTask::Resolved { reference: "#2" },
                ..input(AGENT)
            },
        )
        .await?;
        assert_eq!(
            result.answer,
            json!({
                "success": true,
                "status": "applied",
                "agent": AGENT,
                "definition_hash": expected_pin,
                "rules_count": 1,
                "skills_count": 1,
                "blocked_tools_count": 2,
                "step_workflow": {"agent_name": AGENT, "current_step": FIRST_STEP},
            }),
            "applied answer includes counts, the provider-resolved pin and step state"
        );
        assert_eq!(result.cleared_panes, [LIVE_PANE, PENDING_PANE]);
        assert!(result.invalid_definition.is_none());
        assert!(result.step_read_error.is_none());
        assert!(matches!(
            result.step_recovery,
            Some(Ok(StepRecovery::Recovered { .. }))
        ));
        let stored = stored_variables(&pool).await?;
        for (key, value) in object(json!({
            "_agent_type": AGENT,
            "_agent_definition_hash": expected_pin,
            "_clear_identity_reset": false,
            "_persona_name": null,
            "_agent_context_injected": false,
            "_agent_identity_reinject": true,
            "assigned_task_id": "#2",
            "fixture_caller": {"count": 7},
        })) {
            assert_eq!(stored.get(&key), Some(&value), "stored overlay {key}");
        }
        let row = pool
            .get()
            .await?
            .query_one(
                "SELECT agent_name, current_step FROM agent_step_instances WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        assert_eq!(row.get::<_, String>("agent_name"), AGENT);
        assert_eq!(row.get::<_, String>("current_step"), FIRST_STEP);
        Ok(())
    })
}

#[test]
fn recovery_failure_keeps_success_with_step_pending() -> Result<()> {
    with_db(async |pool| {
        let definition_id = seed_definition(&pool, AGENT, true, &body()).await?;
        seed_workflow(&pool, definition_id).await?;
        put_variables(
            &pool,
            &json!({"_agent_type": AGENT, "_agent_definition_hash": "old"}),
        )
        .await?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO agent_step_instances
                    (id, session_id, agent_name, enabled, current_step, snapshot_json)
                 VALUES (gen_random_uuid(), $1, $2, false, $3, '{}')",
                &[&SESSION, &AGENT, &FIRST_STEP],
            )
            .await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER))]);
        let result = apply(&pool, &binding, input(AGENT)).await?;
        assert_eq!(
            result.answer["success"], true,
            "recovery failure preserves activation"
        );
        assert_eq!(result.answer["status"], "applied");
        assert_eq!(result.answer.get("step_workflow"), Some(&Value::Null));
        assert_eq!(result.answer["step_workflow_pending"], true);
        assert!(matches!(
            result.step_recovery,
            Some(Err(StepRecoveryError::CorruptInstance))
        ));
        assert!(result.step_read_error.is_none());
        Ok(())
    })
}

async fn stored_definition_binding(pool: &Pool) -> Result<Option<(Uuid, Option<Uuid>, Uuid)>> {
    let row = pool
        .get()
        .await?
        .query_opt(
            "SELECT session_id, session_project_id, definition_id
             FROM session_agent_definition_bindings WHERE session_id = $1",
            &[&SESSION],
        )
        .await?;
    Ok(row.map(|row| (row.get(0), row.get(1), row.get(2))))
}

#[test]
fn explicit_apply_no_step_definition_records_session_binding() -> Result<()> {
    with_db(async |pool| {
        let definition_id = seed_definition(&pool, AGENT, true, &body()).await?;
        let workspace_binding =
            FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER)), Ok(workspace(FOLDER))]);
        let result = apply(&pool, &workspace_binding, input(AGENT)).await?;
        assert_eq!(result.answer["success"], true);
        assert_eq!(result.answer["status"], "applied");
        assert_eq!(
            stored_definition_binding(&pool).await?,
            Some((SESSION, Some(PROJECT), definition_id)),
        );
        assert_eq!(
            apply(&pool, &workspace_binding, input(AGENT)).await?.answer,
            unchanged(),
        );
        assert_eq!(
            stored_definition_binding(&pool).await?,
            Some((SESSION, Some(PROJECT), definition_id)),
        );
        Ok(())
    })
}

#[test]
fn verified_same_pin_apply_records_missing_session_binding() -> Result<()> {
    with_db(async |pool| {
        let definition_id = seed_definition(&pool, AGENT, true, &body()).await?;
        let hash = pin(&pool, "codex").await?;
        put_variables(
            &pool,
            &json!({"_agent_type": AGENT, "_agent_definition_hash": hash}),
        )
        .await?;
        let workspace_binding = FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER))]);
        assert_eq!(
            apply(&pool, &workspace_binding, input(AGENT)).await?.answer,
            unchanged(),
        );
        assert_eq!(
            stored_definition_binding(&pool).await?,
            Some((SESSION, Some(PROJECT), definition_id)),
        );
        Ok(())
    })
}

#[test]
fn registry_contention_refuses_activation_without_changing_prior_binding() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, AGENT, true, &body()).await?;
        let prior_id = seed_definition(&pool, "fixture-apply-prior", true, &body()).await?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO session_agent_definition_bindings
                     (session_id, session_project_id, definition_id) VALUES ($1, $2, $3)",
                &[&SESSION, &PROJECT, &prior_id],
            )
            .await?;
        let before = rows_snapshot(&pool).await?;
        for lock in [
            "LOCK TABLE public.agent_definitions IN ROW EXCLUSIVE MODE",
            "LOCK TABLE public.agent_step_workflows IN ROW EXCLUSIVE MODE",
        ] {
            let workspace_binding = FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER))]);
            let result: Result<_> = pool
                .transaction(None, async |tx| {
                    tx.execute(lock, &[]).await?;
                    tokio::time::timeout(
                        Duration::from_secs(5),
                        apply(&pool, &workspace_binding, input(AGENT)),
                    )
                    .await?
                })
                .await;
            assert_eq!(
                result?.answer,
                refusal("definition_busy", "Agent definitions are busy"),
                "{lock}",
            );
            assert_eq!(
                stored_definition_binding(&pool).await?,
                Some((SESSION, Some(PROJECT), prior_id)),
            );
            assert_eq!(rows_snapshot(&pool).await?, before);
            assert!(workspace_binding.take_calls().is_empty());
        }
        Ok(())
    })
}

#[test]
fn fresh_apply_uses_the_locked_session_sequence_for_workspace() -> Result<()> {
    with_db(async |pool| {
        let definition_id = seed_definition(&pool, AGENT, true, &body()).await?;
        let workspace_binding = FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER))]);
        let sequence_updated = tokio::sync::Notify::new();
        let new_sequence = 27_i32;
        let update = pool.transaction(None, async |tx| {
            tx.execute(
                "UPDATE sessions SET seq_num = $2 WHERE id = $1",
                &[&SESSION, &new_sequence],
            )
            .await?;
            sequence_updated.notify_one();
            loop {
                let waiting = tx
                    .query_one(
                        "SELECT EXISTS (
                             SELECT 1 FROM pg_locks
                             WHERE NOT granted AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
                         )",
                        &[],
                    )
                    .await?;
                if waiting.get::<_, bool>(0) {
                    return Ok::<_, anyhow::Error>(());
                }
                tokio::task::yield_now().await;
            }
        });
        let activation = async {
            sequence_updated.notified().await;
            apply(&pool, &workspace_binding, input(AGENT)).await
        };
        let (update, activation) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(update, activation)
        })
        .await?;
        update?;
        assert_eq!(activation?.answer["status"], "applied");
        let calls = workspace_binding.take_calls();
        let [BindingCall::Rebind(request)] = calls.as_slice() else {
            bail!("expected one fresh workspace rebind, got {calls:?}");
        };
        assert_eq!(request.project_id, PROJECT.to_string());
        assert_eq!(request.seq_num, new_sequence);
        assert_eq!(
            stored_definition_binding(&pool).await?,
            Some((SESSION, Some(PROJECT), definition_id)),
        );
        Ok(())
    })
}

#[test]
fn unchanged_bind_writes_only_on_change() -> Result<()> {
    with_db(async |pool| {
        let mut definition = body();
        definition["persistent_workspace"] = json!(true);
        seed_definition(&pool, AGENT, true, &definition).await?;
        let hash = pin(&pool, "codex").await?;
        put_variables(
            &pool,
            &json!({"_agent_type": AGENT, "_agent_definition_hash": hash}),
        )
        .await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([
            Ok(workspace(FOLDER)),
            Ok(workspace(FOLDER)),
            Ok(workspace(MOVED_FOLDER)),
        ]);
        let result = apply(&pool, &binding, input(AGENT)).await?;
        assert_eq!(
            result.answer,
            unchanged(),
            "same agent and pin answer unchanged"
        );
        let mut stored = stored_variables(&pool).await?;
        assert_eq!(stored["_agent_workspace_dir"], FOLDER);
        assert_eq!(stored["_agent_workspace_persistent"], true);
        assert_eq!(stored["_agent_workspace_definition"], AGENT);
        assert_eq!(stored["_agent_workspace_injected"], false);

        stored["_agent_workspace_injected"] = json!(true);
        put_variables(&pool, &stored).await?;
        let before = rows_snapshot(&pool).await?;
        assert_eq!(
            apply(&pool, &binding, input(AGENT)).await?.answer,
            unchanged()
        );
        assert_eq!(
            rows_snapshot(&pool).await?,
            before,
            "same folder leaves the row untouched"
        );

        assert_eq!(
            apply(&pool, &binding, input(AGENT)).await?.answer,
            unchanged()
        );
        stored["_agent_workspace_dir"] = json!(MOVED_FOLDER);
        stored["_agent_workspace_injected"] = json!(false);
        assert_eq!(stored_variables(&pool).await?, stored);
        let calls = binding.take_calls();
        assert_eq!(calls.len(), 3);
        for call in calls {
            let BindingCall::BindUnchanged(request) = call else {
                bail!("unexpected binding call {call:?}");
            };
            assert_eq!(request.session_id, SESSION.to_string());
            assert_eq!(request.project_id, PROJECT.to_string());
            assert_eq!(request.seq_num, 9);
            assert!(request.persistent);
            assert_eq!(request.definition.unwrap().identity.name, AGENT);
        }
        Ok(())
    })
}

#[test]
fn unchanged_bind_refusal_hides_reason_and_writes_nothing() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, AGENT, true, &body()).await?;
        let prior_id = seed_definition(&pool, "fixture-apply-prior", true, &body()).await?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO session_agent_definition_bindings
                     (session_id, session_project_id, definition_id) VALUES ($1, $2, $3)",
                &[&SESSION, &PROJECT, &prior_id],
            )
            .await?;
        let hash = pin(&pool, "codex").await?;
        put_variables(
            &pool,
            &json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": hash,
                "_agent_workspace_dir": "/fixture/kept-folder",
            }),
        )
        .await?;
        let before = rows_snapshot(&pool).await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([Err(WorkspaceUnavailable {
            reason: "fixture private workspace ownership detail".into(),
        })]);
        let refused = apply(&pool, &binding, input("fixture-apply-missing")).await?;
        assert_eq!(refused.answer["error_code"], "unknown_agent_definition");
        assert_eq!(
            stored_definition_binding(&pool).await?,
            Some((SESSION, Some(PROJECT), prior_id)),
        );
        let result = apply(&pool, &binding, input(AGENT)).await?;
        assert_eq!(
            result.answer,
            refusal("workspace_unavailable", "Agent workspace is unavailable"),
            "unchanged bind refusal uses the public workspace error"
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        assert_eq!(
            stored_definition_binding(&pool).await?,
            Some((SESSION, Some(PROJECT), prior_id)),
            "workspace failure rolls back the binding update",
        );
        assert!(matches!(
            &binding.take_calls()[..],
            [BindingCall::BindUnchanged(_)]
        ));
        Ok(())
    })
}

#[test]
fn definition_underscore_name_makes_its_default_overwrite_stored_value() -> Result<()> {
    with_db(async |pool| {
        let mut definition = body();
        definition["workflows"]["variables"] = json!({"_fixture_apply_underscore": "body"});
        seed_definition(&pool, AGENT, true, &definition).await?;
        batch(
            &pool,
            r#"INSERT INTO session_variable_defaults (id, name, default_value, enabled)
               VALUES (gen_random_uuid(), '_fixture_apply_underscore', '"fixture default"', true)"#,
        )
        .await?;
        put_variables(&pool, &json!({"_fixture_apply_underscore": "stored"})).await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER))]);
        let result = apply(&pool, &binding, input(AGENT)).await?;
        assert_eq!(
            stored_variables(&pool).await?["_fixture_apply_underscore"],
            "fixture default",
            "definition-owned underscore key reapplies its selected default"
        );
        assert_eq!(result.answer["status"], "applied");
        Ok(())
    })
}

#[test]
fn terminal_backend_and_malformed_skill_have_public_refusals() -> Result<()> {
    with_db(async |pool| {
        let mut retired = body();
        retired["terminal_backend"] = json!("fixture-retired");
        seed_definition(&pool, "fixture-apply-retired", true, &retired).await?;
        seed_definition(&pool, AGENT, true, &body()).await?;
        pool.get()
            .await?
            .execute(
                "INSERT INTO skills (id, name, description, content, metadata)
                 VALUES (gen_random_uuid(), $1, 'Fixture description', 'Fixture content', 'true')",
                &[&BAD_SKILL],
            )
            .await?;
        let before = rows_snapshot(&pool).await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([]);
        let result = apply(&pool, &binding, input("fixture-apply-retired")).await?;
        let mut expected = refusal(
            "agent_definition_invalid",
            "Agent definition 'fixture-apply-retired' is not valid",
        );
        expected["choices"] = json!([AGENT]);
        assert_eq!(
            result.answer, expected,
            "terminal backend refusal includes choices"
        );
        let result = apply(&pool, &binding, input(AGENT)).await?;
        assert_eq!(
            result.answer,
            refusal("skill_metadata_invalid", "A skill has malformed metadata"),
            "malformed skill refusal excludes its private name"
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

#[test]
fn definition_refuses_the_pending_step_transition_notice_as_a_caller_variable() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, AGENT, true, &body()).await?;
        let before = rows_snapshot(&pool).await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([]);
        let caller = object(json!({"_pending_step_transition_notice": "fixture-notice"}));
        let result = apply(
            &pool,
            &binding,
            ApplyDefinitionInput {
                variables: Some(&caller),
                task: ActivationTask::Resolved { reference: "#1" },
                ..input(AGENT)
            },
        )
        .await?;
        assert_eq!(
            result.answer,
            refusal(
                "variable_collision",
                "Caller variables collide with reserved or definition-owned keys: _pending_step_transition_notice",
            )
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

#[test]
fn definition_refuses_the_edit_ledgers_as_caller_variables() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, AGENT, true, &body()).await?;
        let before = rows_snapshot(&pool).await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([]);
        let caller = object(json!({
            "task_edited_checkout_hashes": {},
            "task_edited_checkout_times": {},
            "task_live_edit_starts": {},
            "task_edited_file_times": {},
            "task_edited_file_checkouts_history": {},
            "task_edited_file_checkouts_history_started_at": {},
            "session_edited_files": {},
            "task_edited_files": {},
        }));
        let result = apply(
            &pool,
            &binding,
            ApplyDefinitionInput {
                variables: Some(&caller),
                task: ActivationTask::Resolved { reference: "#1" },
                ..input(AGENT)
            },
        )
        .await?;
        assert_eq!(
            result.answer,
            refusal(
                "variable_collision",
                "Caller variables collide with reserved or definition-owned keys: session_edited_files, task_edited_checkout_hashes, task_edited_checkout_times, task_edited_file_checkouts_history, task_edited_file_checkouts_history_started_at, task_edited_file_times, task_edited_files, task_live_edit_starts",
            )
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

/// The text of every event this crate logs.
#[derive(Clone, Default)]
struct Logged(Arc<Mutex<Vec<String>>>);

struct Line(String);

impl Visit for Line {
    fn record_debug(&mut self, field: &Field, value: &dyn Debug) {
        write!(self.0, "{field}={value:?} ").expect("write to a string");
    }
}

impl Subscriber for Logged {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.target().starts_with("gobby_agents")
    }

    fn event(&self, event: &Event<'_>) {
        let mut line = Line(String::new());
        event.record(&mut line);
        self.0.lock().unwrap().push(line.0);
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// Applies a definition that declares every edit ledger to a session storing `before`. Returns
/// the ledgers stored afterwards and what was logged.
fn apply_ledger_declaring_definition(
    before: &Value,
) -> Result<(serde_json::Map<String, Value>, Vec<String>)> {
    let logged = Logged::default();
    let mut after = serde_json::Map::new();
    tracing::subscriber::with_default(logged.clone(), || {
        with_db(async |pool| {
            let mut declared = ledgers("forged");
            declared.insert("fixture_declared".into(), json!("written"));
            let mut definition = body();
            definition["workflows"]["variables"] = Value::Object(declared);
            seed_definition(&pool, AGENT, true, &definition).await?;
            put_variables(&pool, before).await?;
            let binding = FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER))]);

            let result = apply(&pool, &binding, input(AGENT)).await?;

            assert_eq!(result.answer["status"], "applied", "{}", result.answer);
            let stored = stored_variables(&pool).await?;
            assert_eq!(stored["_agent_type"], AGENT);
            assert_eq!(stored["fixture_declared"], "written");
            after = stored_ledgers(&stored);
            Ok(())
        })
    })?;
    let lines = logged.0.lock().unwrap().clone();
    Ok((after, lines))
}

#[test]
fn definition_that_declares_the_edit_ledgers_leaves_the_stored_ones() -> Result<()> {
    let kept = ledgers("kept");
    let (after, logged) = apply_ledger_declaring_definition(&Value::Object(kept.clone()))?;
    assert_eq!(after, kept);

    // One line names the definition and what it skipped, and holds no value.
    let skipped: Vec<_> = logged
        .iter()
        .filter(|line| line.contains("session_edited_files"))
        .collect();
    let [line] = skipped[..] else {
        bail!("expected one line for the skipped names, got {logged:?}");
    };
    assert!(line.contains(AGENT), "{line}");
    for name in EDIT_LEDGERS {
        assert!(line.contains(name), "{name}: {line}");
    }
    for line in &logged {
        assert!(!line.contains("forged") && !line.contains("kept"), "{line}");
    }
    Ok(())
}

#[test]
fn definition_that_declares_the_edit_ledgers_creates_none() -> Result<()> {
    let (after, _) = apply_ledger_declaring_definition(&json!({}))?;
    assert_eq!(after, serde_json::Map::new());
    Ok(())
}

/// The old definition owned the ledgers, as it does through their bundled defaults, and the new
/// one does not. An ordinary owned variable is still withdrawn.
#[test]
fn identity_change_keeps_the_edit_ledgers_the_old_definition_owned() -> Result<()> {
    with_db(async |pool| {
        seed_definition(&pool, AGENT, true, &body()).await?;
        let kept = ledgers("kept");
        let mut before = kept.clone();
        let mut owned = EDIT_LEDGERS.to_vec();
        owned.push("fixture_withdrawn");
        before.insert("fixture_withdrawn".into(), json!("old"));
        before.insert("_agent_type".into(), json!("fixture-previous-agent"));
        before.insert("_agent_definition_keys".into(), json!(owned));
        put_variables(&pool, &Value::Object(before)).await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(workspace(FOLDER))]);

        let result = apply(
            &pool,
            &binding,
            ApplyDefinitionInput {
                relaunch: true,
                ..input(AGENT)
            },
        )
        .await?;

        assert_eq!(result.answer["status"], "applied", "{}", result.answer);
        let stored = stored_variables(&pool).await?;
        assert_eq!(stored["_agent_type"], AGENT);
        assert_eq!(stored.get("fixture_withdrawn"), Some(&Value::Null));
        assert_eq!(stored_ledgers(&stored), kept);
        Ok(())
    })
}
