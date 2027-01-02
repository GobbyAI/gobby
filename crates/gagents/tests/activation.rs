use std::collections::BTreeSet;
use std::error::Error;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use gobby_agents::activation::{
    ActivationCommit, ActivationError, ActivationOutcome, WorkspaceChange, commit_activation,
};
use gobby_agents::apply_definition::{
    ActivationTask, ApplyDefinitionInput, apply_agent_definition,
};
use gobby_agents::definition_changes::{definition_pin, resolved_body};
use gobby_agents::definitions::{ActivationPolicy, workspace_unavailable_receipt};
use gobby_agents::session_start_activation::{
    VerifiedSessionStartActivation, reconcile_bound_session_start_activation,
};
use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, WorkspaceRebind, WorkspaceUnavailable,
};
use gobby_core::domain_error::DomainError;
use gobby_core::postgres_pool::TransactionError;
use gobby_core::session_variables::{SessionVariableError, SessionVariableMutation};
use gobby_sessions::mutate::update_status_in;
use gobby_templates::{
    AgentDefinitionIdentity, AgentDefinitionPin, AgentRegistryRevision, Definition,
    resolve_definition,
};
use gobby_workflows::event::SessionSource;
use serde_json::{Map, Value, json};

#[path = "activation/apply_definition.rs"]
mod apply_definition;
#[path = "activation/apply_persona.rs"]
mod apply_persona;
#[path = "support/activation_db.rs"]
mod db;
#[path = "support/definition_binding.rs"]
mod definition_binding;
#[path = "activation/reads.rs"]
mod reads;
#[path = "activation/session_start.rs"]
mod session_start;
#[path = "activation/step_instances.rs"]
mod step_instances;
#[path = "activation/step_recovery.rs"]
mod step_recovery;

use db::{
    LIVE_PANE, MACHINE, OTHER, PENDING_PANE, PROJECT, SESSION, batch, labels, owner_ddl,
    put_variables, rows_snapshot, seed_panes, seed_steps, step_sessions, stored_variables, with_db,
};
use definition_binding::{BindingCall, FixtureDefinitionWorkspaceBinding};

/// The records of operator authority, then the runtime's edit ledgers. No definition may write
/// or withdraw them.
const PROTECTED: [&str; 15] = [
    "operator_dirty_path_approvals",
    "operator_claim_hold",
    "project_policy",
    "session_dirty_file_checkouts",
    "session_dirty_files",
    "session_unclaimed_edits",
    "task_edited_file_checkouts",
    "task_edited_checkout_hashes",
    "task_edited_checkout_times",
    "task_live_edit_starts",
    "task_edited_file_times",
    "task_edited_file_checkouts_history",
    "task_edited_file_checkouts_history_started_at",
    "session_edited_files",
    "task_edited_files",
];

/// Every protected record holding `value`.
fn ledgers(value: &str) -> Map<String, Value> {
    PROTECTED
        .iter()
        .map(|name| ((*name).to_owned(), json!({"fixture": value})))
        .collect()
}

/// The protected records among `variables`.
fn stored_ledgers(variables: &Value) -> Map<String, Value> {
    PROTECTED
        .iter()
        .filter_map(|name| Some(((*name).to_owned(), variables.get(name)?.clone())))
        .collect()
}

const AGENT: &str = "synthetic-activation";
const OLD: &str = "synthetic-previous";
const PIN: &str = "synthetic-pin";
const FOLDER: &str = "/fixture/activation";
const RECEIPT: &str = "synthetic-workspace-receipt";

struct Input {
    definition: AgentDefinitionPin,
    changes: Map<String, Value>,
    overlays: Map<String, Value>,
    names: BTreeSet<String>,
}

impl Input {
    fn new(agent: &str) -> Self {
        Self {
            definition: AgentDefinitionPin {
                identity: AgentDefinitionIdentity {
                    id: format!("synthetic-id:{agent}"),
                    name: agent.into(),
                    project_id: Some(PROJECT.to_string()),
                    step_workflow_id: None,
                },
                revision: AgentRegistryRevision {
                    agents: 1,
                    agent_step_workflows: 2,
                },
                definition_hash: PIN.into(),
            },
            changes: object(json!({
                "_agent_type": agent,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": []
            })),
            overlays: Map::new(),
            names: BTreeSet::new(),
        }
    }

    fn commit<'a>(
        &'a self,
        expected: Option<&'a str>,
    ) -> ActivationCommit<'a, FixtureDefinitionWorkspaceBinding> {
        ActivationCommit {
            session_id: SESSION,
            definition: &self.definition,
            changes: &self.changes,
            definition_variable_names: &self.names,
            overlays: &self.overlays,
            expected_agent_type: expected,
            policy: ActivationPolicy {
                configured_base: None,
                relaunch: true,
                same_pin_noop: false,
            },
            workspace: None,
            reset_pane_label: false,
        }
    }

    fn rebind(&self, persistent: bool) -> BindingCall {
        BindingCall::Rebind(DefinitionBindingRequest {
            session_id: SESSION.to_string(),
            machine_id: MACHINE.to_string(),
            project_id: PROJECT.to_string(),
            seq_num: 9,
            definition: Some(self.definition.clone()),
            persistent,
        })
    }
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => unreachable!("fixture requires an object"),
    }
}

fn room() -> WorkspaceRebind<String> {
    WorkspaceRebind {
        dir: FOLDER.into(),
        receipt: RECEIPT.into(),
    }
}

fn with_binding<'a>(
    mut input: ActivationCommit<'a, FixtureDefinitionWorkspaceBinding>,
    binding: &'a FixtureDefinitionWorkspaceBinding,
) -> ActivationCommit<'a, FixtureDefinitionWorkspaceBinding> {
    input.workspace = Some(WorkspaceChange {
        binding,
        persistent: true,
        preserve_injection_on_same_directory: false,
        omit_unset_epic_dir: false,
    });
    input
}

#[test]
fn activation_rebind_names_the_session_machine() -> Result<()> {
    with_db(async |pool| {
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(room())]);
        put_variables(&pool, &json!({"_agent_type": OLD})).await?;
        let input = Input::new(AGENT);
        let outcome =
            commit_activation(&pool, with_binding(input.commit(Some(OLD)), &binding)).await?;
        assert!(matches!(outcome, ActivationOutcome::Applied { .. }));
        let calls = binding.take_calls();
        let [BindingCall::Rebind(request)] = calls.as_slice() else {
            return Err(anyhow!("expected one activation rebind, got {calls:?}"));
        };
        assert_eq!(
            request.machine_id,
            MACHINE.to_string(),
            "activation rebind machine"
        );
        Ok(())
    })
}

#[test]
fn unchanged_definition_bind_names_the_session_machine() -> Result<()> {
    with_db(async |pool| {
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(room())]);
        let body = json!({
            "provider": "inherit",
            "surfaces": ["persona"],
            "prompts": {"persona": "Synthetic machine binding."},
            "workflows": {"rule_selectors": {}},
        });
        let conn = pool.get().await?;
        conn.execute(
            "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES (gen_random_uuid(), $1, true, $2, 'custom')",
            &[&AGENT, &body],
        )
        .await?;
        drop(conn);
        let definition = pool
            .transaction(None, async |tx| {
                resolve_definition(tx, AGENT, Some(PROJECT))
                    .await
                    .map_err(anyhow::Error::from)
            })
            .await?;
        let Definition::Found(definition) = definition else {
            return Err(anyhow!("expected a found definition, got {definition:?}"));
        };
        let hash = definition_pin(&resolved_body(definition.body.normalized(), Some("codex")))?;
        put_variables(
            &pool,
            &json!({"_agent_type": AGENT, "_agent_definition_hash": hash}),
        )
        .await?;
        apply_agent_definition(
            &pool,
            &binding,
            ApplyDefinitionInput {
                session_id: SESSION,
                agent: AGENT,
                variables: None,
                cli_source: None,
                relaunch: false,
                configured_base: None,
                task: ActivationTask::None,
            },
        )
        .await?;
        let calls = binding.take_calls();
        let [BindingCall::BindUnchanged(request)] = calls.as_slice() else {
            return Err(anyhow!("expected one unchanged apply bind, got {calls:?}"));
        };
        assert_eq!(
            request.machine_id,
            MACHINE.to_string(),
            "unchanged apply machine"
        );
        Ok(())
    })
}

#[test]
fn session_start_default_bind_names_the_session_machine() -> Result<()> {
    with_db(async |pool| {
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(room())]);
        put_variables(&pool, &json!({})).await?;
        batch(
            &pool,
            &format!(
                "INSERT INTO config_store (key, value) VALUES ('default_agent', '\"none\"');
                 UPDATE sessions SET session_type = 'terminal', status = 'active' WHERE id = '{SESSION}'"
            ),
        )
        .await?;
        reconcile_bound_session_start_activation(
            &pool,
            &binding,
            VerifiedSessionStartActivation {
                session_id: SESSION,
                project_id: Some(PROJECT),
                machine_id: MACHINE,
                source: SessionSource::Codex,
            },
            "activation",
            "terminal",
        )
        .await?;
        let calls = binding.take_calls();
        let [BindingCall::BindUnchanged(request)] = calls.as_slice() else {
            return Err(anyhow!(
                "expected one default workspace bind, got {calls:?}"
            ));
        };
        assert!(request.definition.is_none());
        assert_eq!(
            request.machine_id,
            MACHINE.to_string(),
            "default workspace machine"
        );
        Ok(())
    })
}

#[test]
fn applied_activation_writes_only_the_delta() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            "INSERT INTO session_variable_defaults (id, name, default_value) VALUES
             (gen_random_uuid(), 'synthetic_default_named', '7'),
             (gen_random_uuid(), 'synthetic_default_other', '8');",
        )
        .await?;
        put_variables(
            &pool,
            &json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": ["old_key"],
                "_agent_definition_explicit_keys": ["old_explicit"],
                "_persona_name": "synthetic-persona",
                "_active_skill_names": ["synthetic-persona-skill"],
                "runtime": "keep",
                "unrelated": [1]
            }),
        )
        .await?;
        let mut input = Input::new(AGENT);
        input.changes.extend(object(json!({
            "_agent_definition_keys": ["new_key"],
            "_active_skill_names": ["synthetic-definition-skill"],
            "synthetic_default_named": 17,
            "runtime": "replace",
            "new_key": true
        })));
        let result = commit_activation(&pool, input.commit(Some(AGENT))).await?;
        assert_eq!(
            result,
            ActivationOutcome::Applied {
                variables: object(json!({
                    "_agent_type": AGENT,
                    "_active_skill_names": ["synthetic-persona-skill"]
                })),
                cleared_panes: vec![]
            }
        );
        assert_eq!(
            stored_variables(&pool).await?,
            json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": ["new_key", "old_key"],
                "_agent_definition_explicit_keys": [],
                "_persona_name": "synthetic-persona",
                "_active_skill_names": ["synthetic-persona-skill"],
                "runtime": "keep",
                "unrelated": [1],
                "new_key": true
            })
        );
        Ok(())
    })
}

#[test]
fn held_activation_writes_nothing() -> Result<()> {
    with_db(async |pool| {
        put_variables(
            &pool,
            &json!({"_agent_type": OLD, "_agent_definition_hash": PIN}),
        )
        .await?;
        seed_steps(&pool).await?;
        seed_panes(&pool).await?;
        let before = rows_snapshot(&pool).await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([]);
        for (target, expected, status) in [
            (AGENT, Some("synthetic-stale"), "superseded"),
            (OLD, Some(OLD), "unchanged"),
            (AGENT, Some(OLD), "role_change_requires_relaunch"),
        ] {
            let input = Input::new(target);
            let mut commit = with_binding(input.commit(expected), &binding);
            commit.policy.relaunch = false;
            commit.policy.same_pin_noop = true;
            commit.reset_pane_label = true;
            let result = commit_activation(&pool, commit).await?;
            assert_eq!(
                result,
                ActivationOutcome::Held {
                    status,
                    current: Some(OLD.into())
                }
            );
            assert_eq!(rows_snapshot(&pool).await?, before, "{status}");
            assert!(binding.take_calls().is_empty(), "{status}");
        }
        Ok(())
    })
}

#[test]
fn identity_change_deletes_the_step_instance() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            &format!(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, provider, prompt)
                 SELECT '{SESSION}', machine_id, '{OTHER}', 'codex', 'fixture'
                 FROM sessions WHERE id = '{SESSION}';"
            ),
        )
        .await?;
        let input = Input::new(AGENT);
        for (target, variable, run, depth, retained) in [
            (OLD, false, "NULL".into(), "NULL", false),
            (AGENT, false, "NULL".into(), "0", true),
            (OLD, true, "NULL".into(), "0", true),
            (OLD, false, format!("'{SESSION}'"), "0", true),
            (OLD, false, "NULL".into(), "1", true),
        ] {
            seed_steps(&pool).await?;
            put_variables(
                &pool,
                &json!({"_agent_type": target, "is_spawned_agent": variable}),
            )
            .await?;
            batch(
                &pool,
                &format!(
                    "UPDATE sessions SET agent_run_id = {run}, agent_depth = {depth}
                     WHERE id = '{SESSION}';"
                ),
            )
            .await?;
            let result = commit_activation(&pool, input.commit(Some(target))).await?;
            assert!(
                matches!(result, ActivationOutcome::Applied { .. }),
                "{result:?}"
            );
            let expected = if retained {
                vec![SESSION, OTHER]
            } else {
                vec![OTHER]
            };
            assert_eq!(step_sessions(&pool).await?, expected);
        }
        Ok(())
    })
}

#[test]
fn workspace_refusal_rolls_back_everything() -> Result<()> {
    with_db(async |pool| {
        put_variables(&pool, &json!({"_agent_type": OLD})).await?;
        seed_steps(&pool).await?;
        seed_panes(&pool).await?;
        let before = rows_snapshot(&pool).await?;
        let input = Input::new(AGENT);
        let refusal = WorkspaceUnavailable {
            reason: "synthetic refusal".into(),
        };
        let binding = FixtureDefinitionWorkspaceBinding::new([Err(refusal.clone())]);
        let mut commit = with_binding(input.commit(Some(OLD)), &binding);
        commit.reset_pane_label = true;
        let result = commit_activation(&pool, commit).await;
        assert!(
            matches!(&result, Err(ActivationError::Workspace(error)) if error == &refusal),
            "{result:?}"
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        assert_eq!(binding.take_calls(), vec![input.rebind(true)]);
        Ok(())
    })
}

fn check_violation(error: &ActivationError) -> bool {
    matches!(
        error,
        ActivationError::Variables(SessionVariableError::Transaction(TransactionError::Server(err)))
            if err.code().is_some_and(|code| code.code() == "23514")
    )
}

#[test]
fn failed_activation_returns_the_workspace_receipt() -> Result<()> {
    with_db(async |pool| {
        put_variables(&pool, &json!({"_agent_type": OLD})).await?;
        seed_steps(&pool).await?;
        seed_panes(&pool).await?;
        let before = rows_snapshot(&pool).await?;
        owner_ddl(
            &pool,
            "CREATE FUNCTION fixture_reject_activation() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN RAISE EXCEPTION 'synthetic activation failure' USING ERRCODE = '23514'; END $$;",
        )
        .await?;
        let input = Input::new(AGENT);
        for (timing, refuses_rollback) in [
            ("INITIALLY IMMEDIATE", false),
            ("DEFERRABLE INITIALLY DEFERRED", false),
            ("INITIALLY IMMEDIATE", true),
        ] {
            owner_ddl(
                &pool,
                &format!(
                    "CREATE CONSTRAINT TRIGGER fixture_activation AFTER INSERT OR UPDATE
                     ON session_variables {timing}
                     FOR EACH ROW EXECUTE FUNCTION fixture_reject_activation();"
                ),
            )
            .await?;
            let mut binding = FixtureDefinitionWorkspaceBinding::new([Ok(room())]);
            binding.rollback_probe = Some((pool.clone(), SESSION));
            let refusal = WorkspaceUnavailable {
                reason: "synthetic rollback refusal".into(),
            };
            binding.rollback_refusal = refuses_rollback.then(|| refusal.clone());
            let mut commit = with_binding(input.commit(Some(OLD)), &binding);
            commit.reset_pane_label = true;
            let result = commit_activation(&pool, commit).await;
            assert!(
                match &result {
                    Err(ActivationError::WorkspaceRollback { cause, rollback }) => {
                        refuses_rollback && rollback == &refusal && check_violation(cause)
                    }
                    Err(error) => !refuses_rollback && check_violation(error),
                    Ok(_) => false,
                },
                "{timing}: {result:?}"
            );
            assert_eq!(
                binding.take_calls(),
                vec![
                    input.rebind(true),
                    BindingCall::Rollback {
                        receipt: RECEIPT.into(),
                        step_lock_free: Some(true)
                    }
                ]
            );
            assert_eq!(rows_snapshot(&pool).await?, before, "{timing}");
            owner_ddl(
                &pool,
                "DROP TRIGGER fixture_activation ON session_variables;",
            )
            .await?;
        }
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(room())]);
        let result =
            commit_activation(&pool, with_binding(input.commit(Some(OLD)), &binding)).await?;
        assert!(
            matches!(result, ActivationOutcome::Applied { .. }),
            "{result:?}"
        );
        assert_eq!(binding.take_calls(), vec![input.rebind(true)]);
        Ok(())
    })
}

fn workspace_vars(agent: Option<&str>, persistent: bool) -> Value {
    json!({
        "_agent_workspace_dir": agent.map(|_| FOLDER),
        "_agent_workspace_epic_dir": null,
        "_agent_workspace_persistent": persistent,
        "_agent_workspace_definition": agent,
        "_agent_workspace_injected": false
    })
}

#[test]
fn workspace_variables_win_over_overlays() -> Result<()> {
    with_db(async |pool| {
        for (target, has_location) in [(AGENT, true), ("default", true), (AGENT, false)] {
            put_variables(&pool, &json!({"_agent_type": OLD})).await?;
            if !has_location {
                batch(
                    &pool,
                    &format!("UPDATE sessions SET seq_num = NULL WHERE id = '{SESSION}'"),
                )
                .await?;
            }
            let mut input = Input::new(target);
            input.overlays = object(json!({
                "_agent_workspace_dir": "foreign",
                "_agent_workspace_epic_dir": "foreign",
                "_agent_workspace_persistent": "foreign",
                "_agent_workspace_definition": "foreign",
                "_agent_workspace_injected": true
            }));
            let binding = FixtureDefinitionWorkspaceBinding::new(has_location.then(|| Ok(room())));
            let result =
                commit_activation(&pool, with_binding(input.commit(Some(OLD)), &binding)).await?;
            assert!(
                matches!(result, ActivationOutcome::Applied { .. }),
                "{result:?}"
            );
            let persistent = target != "default";
            let expected = workspace_vars(has_location.then_some(target), persistent);
            let stored = stored_variables(&pool).await?;
            for (key, value) in object(expected) {
                assert_eq!(stored[&key], value, "{key}");
            }
            assert_eq!(
                binding.take_calls(),
                has_location
                    .then(|| input.rebind(persistent))
                    .into_iter()
                    .collect::<Vec<_>>()
            );
            let input = Input::new(target);
            let result = commit_activation(&pool, input.commit(Some(target))).await?;
            assert!(
                matches!(result, ActivationOutcome::Applied { .. }),
                "{result:?}"
            );
            let mut refreshed = stored.clone();
            refreshed["_agent_definition_explicit_keys"] = json!([]);
            assert_eq!(stored_variables(&pool).await?, refreshed);
            assert!(binding.take_calls().is_empty());
        }
        Ok(())
    })
}

#[test]
fn pane_labels_clear_only_for_placed_open_terminals() -> Result<()> {
    with_db(async |pool| {
        put_variables(&pool, &json!({"_agent_type": OLD})).await?;
        seed_panes(&pool).await?;
        let original = labels(&pool).await?;
        let input = Input::new(AGENT);
        let mut commit = input.commit(Some(OLD));
        commit.reset_pane_label = true;
        let result = commit_activation(&pool, commit).await?;
        assert!(
            matches!(&result, ActivationOutcome::Applied { cleared_panes, .. }
                if cleared_panes == &[LIVE_PANE, PENDING_PANE]),
            "{result:?}"
        );
        assert_eq!(
            labels(&pool).await?,
            vec![None, None, original[2].clone(), None, original[4].clone()]
        );
        batch(
            &pool,
            "UPDATE workspace_panes SET label = 'fresh' WHERE ref IN (1, 2);",
        )
        .await?;
        let before = labels(&pool).await?;
        for (stored, target, reset) in [
            (Some(AGENT), AGENT, true),
            (Some(OLD), AGENT, false),
            (None, "default", true),
        ] {
            put_variables(&pool, &json!({"_agent_type": stored})).await?;
            let input = Input::new(target);
            let mut commit = input.commit(stored);
            commit.reset_pane_label = reset;
            let result = commit_activation(&pool, commit).await?;
            assert!(
                matches!(&result, ActivationOutcome::Applied { cleared_panes, .. }
                    if cleared_panes.is_empty()),
                "{result:?}"
            );
            assert_eq!(labels(&pool).await?, before);
        }
        Ok(())
    })
}

#[test]
fn competing_activations_apply_once() -> Result<()> {
    with_db(async |pool| {
        put_variables(&pool, &json!({"_agent_type": OLD})).await?;
        let first = Input::new(AGENT);
        let second = Input::new("synthetic-competing");
        let mut binding = FixtureDefinitionWorkspaceBinding::new([Ok(room())]);
        binding.pause = true;
        let pending = commit_activation(&pool, with_binding(first.commit(Some(OLD)), &binding));
        let key = format!("agent_step_instance:{SESSION}");
        let contenders = async {
            let entered =
                tokio::time::timeout(Duration::from_secs(3), binding.entered.notified()).await;
            assert!(entered.is_ok(), "first activation never entered rebind");
            let probe = async {
                let client = pool.get().await?;
                let waiting = tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        let row = client.query_one(
                            "SELECT EXISTS (
                                 SELECT 1 FROM pg_locks
                                 WHERE locktype = 'advisory' AND NOT granted AND objsubid = 1
                                   AND database = (SELECT oid FROM pg_database WHERE datname=current_database())
                                   AND ((classid::bigint << 32) | objid::bigint) = hashtext($1)::bigint
                             )",
                            &[&key],
                        ).await?;
                        if row.get::<_, bool>(0) {
                            return Ok::<(), anyhow::Error>(());
                        }
                        tokio::task::yield_now().await;
                    }
                }).await;
                binding.release.notify_one();
                assert!(
                    waiting.is_ok(),
                    "second activation never waited for the step lock"
                );
                waiting??;
                Ok::<(), anyhow::Error>(())
            };
            let (second, probe) =
                tokio::join!(commit_activation(&pool, second.commit(Some(OLD))), probe);
            probe?;
            Ok::<_, anyhow::Error>(second?)
        };
        let (first_result, second_result) = tokio::time::timeout(Duration::from_secs(12), async {
            tokio::join!(pending, contenders)
        })
        .await?;
        let first_result = first_result?;
        assert!(
            matches!(first_result, ActivationOutcome::Applied { .. }),
            "{first_result:?}"
        );
        assert_eq!(
            second_result?,
            ActivationOutcome::Held {
                status: "superseded",
                current: Some(AGENT.into())
            }
        );
        assert_eq!(
            stored_variables(&pool).await?,
            json!({
                "_agent_type": AGENT,
                "_agent_definition_hash": PIN,
                "_agent_definition_keys": [],
                "_agent_definition_drift": null,
                "_agent_workspace_dir": FOLDER,
                "_agent_workspace_epic_dir": null,
                "_agent_workspace_persistent": true,
                "_agent_workspace_definition": AGENT,
                "_agent_workspace_injected": false
            })
        );
        assert_eq!(binding.take_calls(), vec![first.rebind(true)]);
        Ok(())
    })
}

#[test]
fn activation_waits_for_session_variable_mutation_before_locking_session() -> Result<()> {
    with_db(async |pool| {
        let input = Input::new(AGENT);
        let binding = FixtureDefinitionWorkspaceBinding::new([Ok(room())]);
        let status_has_lock = tokio::sync::Notify::new();
        let status = pool.transaction(None, async |tx| {
            let lock = tx
                .acquire_lock(&SessionVariableMutation {
                    session_id: SESSION,
                })
                .await;
            status_has_lock.notify_one();
            lock.map_err(|error| lock_test_stage("acquire status advisory lock", &error))?;
            loop {
                let row = tx
                    .query_one(
                        "SELECT EXISTS (
                             SELECT 1 FROM pg_locks
                             WHERE locktype = 'advisory' AND NOT granted
                               AND pg_backend_pid() = ANY(pg_blocking_pids(pid))
                         )",
                        &[],
                    )
                    .await
                    .map_err(|error| lock_test_stage("observe activation advisory wait", &error))?;
                if row.get::<_, bool>(0) {
                    break;
                }
                tokio::task::yield_now().await;
            }
            // Give the status writer a shorter wait than the deadlock detector.
            tx.execute("SET LOCAL lock_timeout = '200ms'", &[])
                .await
                .map_err(|error| lock_test_stage("set status lock timeout", &error))?;
            update_status_in(tx, SESSION, "paused", None, Arc::new(|_| {}))
                .await
                .context("update session status while activation waits")?;
            Ok::<_, anyhow::Error>(())
        });
        let activation = async {
            status_has_lock.notified().await;
            commit_activation(&pool, with_binding(input.commit(None), &binding)).await
        };
        let (status, activation) = tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(status, activation)
        })
        .await
        .context("wait for the status and activation transactions")?;
        if let Err(error) = &activation
            && let Some(code @ ("40P01" | "55P03")) = lock_test_sqlstate(error)
        {
            panic!("activation must complete after the status writer releases its lock (SQLSTATE {code})");
        }
        let activation = activation.map_err(|error| lock_test_stage("commit activation", &error))?;
        if let Err(error) = &status
            && error.is::<DomainError>()
        {
            panic!("status writer must acquire the session row while activation waits: {error:#}");
        }
        status.map_err(|error| lock_test_stage("status transaction", error.as_ref()))?;
        assert!(matches!(activation, ActivationOutcome::Applied { .. }));
        let row = pool
            .get()
            .await
            .map_err(|error| lock_test_stage("checkout for persisted status read", &error))?
            .query_one("SELECT status FROM sessions WHERE id = $1", &[&SESSION])
            .await
            .map_err(|error| lock_test_stage("read persisted status", &error))?;
        assert_eq!(row.get::<_, String>(0), "paused");
        let variables = stored_variables(&pool)
            .await
            .map_err(|error| lock_test_stage("read persisted activation variables", error.as_ref()))?;
        assert_eq!(variables["_agent_type"], AGENT);
        Ok(())
    })
    .map_err(|error| lock_test_stage("activation database fixture", error.as_ref()))
}

fn lock_test_stage(stage: &str, error: &(dyn Error + 'static)) -> anyhow::Error {
    match lock_test_sqlstate(error) {
        Some(code) => anyhow!("{stage} failed (SQLSTATE {code})"),
        None => anyhow!("{stage} failed: {error}"),
    }
}

fn lock_test_sqlstate<'a>(mut error: &'a (dyn Error + 'static)) -> Option<&'a str> {
    loop {
        if let Some(error) = error.downcast_ref::<tokio_postgres::Error>() {
            return error.code().map(tokio_postgres::error::SqlState::code);
        }
        error = match error.downcast_ref::<ActivationError>() {
            Some(ActivationError::Variables(error)) => error,
            _ => error.source()?,
        };
    }
}

#[test]
fn workspace_refusal_hides_internal_text() {
    let receipt = workspace_unavailable_receipt();
    assert_eq!(
        receipt,
        json!({
            "success": false,
            "error_code": "workspace_unavailable",
            "error": "Agent workspace is unavailable"
        })
    );
    let markers = [
        "/fixture/private-path",
        "synthetic-session-id",
        "SELECT fixture",
    ];
    let error = ActivationError::Workspace(WorkspaceUnavailable {
        reason: markers.join(" "),
    });
    for marker in markers {
        assert!(!receipt.to_string().contains(marker));
        assert!(!error.to_string().contains(marker));
    }
}
