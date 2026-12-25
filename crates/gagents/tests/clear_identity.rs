use anyhow::{Context, Result};
use chrono::DateTime;
use gobby_agents::clear_identity::{
    OperatorIdentityResetError, OperatorIdentityResetScope, reset_operator_identity,
};
use gobby_core::{postgres_pool::TransactionError, session_variables::SessionVariableError};
use serde_json::{Value, json};
use uuid::Uuid;

#[path = "support/activation_db.rs"]
#[allow(
    dead_code,
    reason = "this binary uses only the shared database fixture"
)]
mod activation_db;

use activation_db::{
    MACHINE, OTHER, PROJECT, SESSION, batch, owner_ddl, put_variables, rows_snapshot, seed_steps,
    step_sessions, stored_variables, with_db,
};

const SCOPE: OperatorIdentityResetScope = OperatorIdentityResetScope {
    session_id: SESSION,
    project_id: PROJECT,
    machine_id: MACHINE,
};

#[test]
fn clear_identity_resets_owned_values_and_keeps_runtime_state() -> Result<()> {
    with_db(async |pool| {
        batch(
            &pool,
            &format!(
                "INSERT INTO session_variable_defaults
                (id, project_id, name, source, enabled, deleted_at, default_value)
             VALUES (gen_random_uuid(), NULL, 'fixture-global', 'custom', true, NULL, 'true'),
                    (gen_random_uuid(), NULL, 'fixture-project', 'custom', true, NULL, '1'),
                    (gen_random_uuid(), '{PROJECT}', 'fixture-project', 'project', true, NULL, '2'),
                    (gen_random_uuid(), NULL, 'fixture-implicit', 'custom', true, NULL, '3'),
                    (gen_random_uuid(), NULL, 'fixture-disabled', 'custom', false, NULL, '4'),
                    (gen_random_uuid(), NULL, 'fixture-deleted', 'custom', true, now(), '5'),
                    (gen_random_uuid(), NULL, '_persona_unstored', 'custom', true, NULL, '6');"
            ),
        )
        .await?;
        let before = json!({
            "_agent_type": "synthetic-role",
            "_agent_definition_keys": [
                "fixture-global", "fixture-project", "fixture-implicit", "fixture-owned",
                "fixture-disabled", "fixture-deleted", "project_policy", "task_edited_files",
                "task_claimed", "claimed_tasks", "active_task_id"
            ],
            "_agent_definition_explicit_keys": [
                "fixture-global", "fixture-project", "project_policy", "task_edited_files",
                "task_claimed", "claimed_tasks", "active_task_id"
            ],
            "_agent_definition_overlay": "synthetic", "_agent_workspace_name": "synthetic",
            "_persona_name": "synthetic", "_clear_identity_reset": true,
            "fixture-global": false, "fixture-project": 9, "fixture-implicit": 10,
            "fixture-owned": "old", "fixture-disabled": 11, "fixture-deleted": 12,
            "fixture-unrelated": "keep", "project_policy": {"fixture": true},
            "task_edited_files": {"fixture": ["src/lib.rs"]},
            "task_claimed": true, "claimed_tasks": ["fixture"], "active_task_id": "fixture"
        });
        put_variables(&pool, &before).await?;
        seed_steps(&pool).await?;

        reset_operator_identity(&pool, SCOPE).await?;

        let mut after = json!({
            "_agent_type": "default", "_agent_definition_keys": [],
            "_agent_definition_explicit_keys": null, "_agent_definition_hash": null,
            "_agent_definition_overlay": null, "_agent_workspace_name": null,
            "_persona_name": null, "_persona_unstored": 6, "_active_rule_names": [],
            "_current_user_prompt": null, "_found_work_deferred_tasks": null,
            "_active_skill_names": null, "_skill_format": null, "_agent_blocked_tools": [],
            "_agent_blocked_mcp_tools": [], "_agent_context_injected": false,
            "_standing_directives_injected": false, "_agent_identity_reinject": true,
            "is_spawned_agent": false, "step_workflow_complete": null, "_clear_identity_reset": true,
            "fixture-global": true, "fixture-project": 2, "fixture-implicit": 10,
            "fixture-owned": null, "fixture-disabled": null, "fixture-deleted": null,
            "fixture-unrelated": "keep", "project_policy": {"fixture": true},
            "task_edited_files": {"fixture": ["src/lib.rs"]},
            "task_claimed": true, "claimed_tasks": ["fixture"], "active_task_id": "fixture"
        });
        let actual = stored_variables(&pool).await?;
        // The shared variable writer backfills selection history for this legacy row.
        let epoch = actual["task_selection_history"][0]["epoch"]
            .as_str()
            .context("timestamp for the initial task-selection entry")?;
        DateTime::parse_from_rfc3339(epoch)?;
        after["task_selection_history"] = json!([{"epoch": epoch, "task_id": "fixture"}]);
        assert_eq!(actual, after);
        assert_eq!(step_sessions(&pool).await?, [OTHER]);

        after["_persona_after_clear"] = json!("synthetic");
        put_variables(&pool, &after).await?;
        seed_steps(&pool).await?;

        reset_operator_identity(&pool, SCOPE).await?;

        after["_persona_after_clear"] = Value::Null;
        assert_eq!(stored_variables(&pool).await?, after);
        assert_eq!(step_sessions(&pool).await?, [OTHER]);
        Ok(())
    })
}

#[test]
fn clear_identity_handles_no_variables_or_step() -> Result<()> {
    with_db(async |pool| {
        reset_operator_identity(&pool, SCOPE).await?;

        let row = pool
            .get()
            .await?
            .query_opt(
                "SELECT variables ->> '_agent_type', variables ->> '_clear_identity_reset'
             FROM session_variables WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        assert_eq!(
            row.map(|row| (row.get::<_, String>(0), row.get::<_, String>(1))),
            Some(("default".to_owned(), "true".to_owned())),
        );
        assert!(step_sessions(&pool).await?.is_empty());
        Ok(())
    })
}

#[test]
fn clear_identity_refuses_missing_foreign_or_spawned_sessions() -> Result<()> {
    with_db(async |pool| {
        put_variables(&pool, &json!({"_agent_type": "synthetic-role"})).await?;
        seed_steps(&pool).await?;
        let before = rows_snapshot(&pool).await?;

        for scope in [
            OperatorIdentityResetScope {
                session_id: Uuid::nil(),
                ..SCOPE
            },
            OperatorIdentityResetScope {
                project_id: Uuid::nil(),
                ..SCOPE
            },
            OperatorIdentityResetScope {
                machine_id: Uuid::nil(),
                ..SCOPE
            },
        ] {
            assert!(matches!(
                reset_operator_identity(&pool, scope).await,
                Err(OperatorIdentityResetError::IneligibleSession)
            ));
        }
        for assignment in [
            "agent_depth = 1",
            "agent_depth = 0, spawned_by_agent_id = 'synthetic'",
        ] {
            batch(
                &pool,
                &format!("UPDATE sessions SET {assignment} WHERE id = '{SESSION}'"),
            )
            .await?;
            assert!(matches!(
                reset_operator_identity(&pool, SCOPE).await,
                Err(OperatorIdentityResetError::IneligibleSession)
            ));
        }
        assert_eq!(rows_snapshot(&pool).await?, before);
        Ok(())
    })
}

#[test]
fn clear_identity_rolls_back_step_deletion_when_variable_write_fails() -> Result<()> {
    with_db(async |pool| {
        put_variables(&pool, &json!({"_agent_type": "synthetic-role"})).await?;
        seed_steps(&pool).await?;
        let before = rows_snapshot(&pool).await?;
        owner_ddl(
            &pool,
            "CREATE FUNCTION fixture_reject_identity_reset() RETURNS trigger LANGUAGE plpgsql AS
             $$ BEGIN
                 IF EXISTS (SELECT 1 FROM agent_step_instances WHERE session_id = NEW.session_id)
                 THEN RAISE EXCEPTION 'step must be deleted before reset' USING ERRCODE = '23503';
                 END IF;
                 RAISE EXCEPTION 'synthetic reset write failure' USING ERRCODE = '23514';
             END $$;
             CREATE TRIGGER fixture_clear_identity AFTER INSERT OR UPDATE ON session_variables
                 FOR EACH ROW EXECUTE FUNCTION fixture_reject_identity_reset();",
        )
        .await?;

        let result = reset_operator_identity(&pool, SCOPE).await;

        assert!(
            matches!(
                &result,
                Err(OperatorIdentityResetError::Variables(SessionVariableError::Transaction(TransactionError::Server(error))))
                    if error.code().is_some_and(|code| code.code() == "23514")
            ),
            "expected the post-delete variable write failure, got {result:?}"
        );
        assert_eq!(rows_snapshot(&pool).await?, before);
        Ok(())
    })
}

/// Clears a session storing `name`, which no definition owns. The found-work arm time stays.
fn clear_resets(name: &str, value: Value) -> Result<()> {
    const ARMED_AT: &str = "_found_work_gate_armed_at";
    const ARMED: &str = "2026-01-01T00:00:00+00:00";
    with_db(async |pool| {
        put_variables(
            &pool,
            &json!({(name): value, (ARMED_AT): ARMED, "fixture": "kept"}),
        )
        .await?;

        reset_operator_identity(&pool, SCOPE).await?;

        let stored = stored_variables(&pool).await?;
        assert_eq!(stored[ARMED_AT], ARMED);
        assert_eq!(stored["fixture"], "kept");
        assert_eq!(stored.get(name), Some(&Value::Null));
        Ok(())
    })
}

#[test]
fn clear_identity_resets_the_current_prompt() -> Result<()> {
    clear_resets("_current_user_prompt", json!("fixture prompt"))
}

#[test]
fn clear_identity_resets_the_deferred_found_work() -> Result<()> {
    clear_resets("_found_work_deferred_tasks", json!(["#1"]))
}

/// A definition that names an edit ledger does not make the clear erase the session's evidence.
#[test]
fn clear_identity_keeps_the_edit_ledgers_a_definition_names() -> Result<()> {
    with_db(async |pool| {
        let ledgers = json!({
            "task_edited_checkout_hashes": {"fixture": "kept"},
            "task_edited_checkout_times": {"fixture": "kept"},
            "task_live_edit_starts": {"fixture": "kept"},
            "task_edited_file_times": {"fixture": "kept"},
            "task_edited_file_checkouts_history": {"fixture": "kept"},
            "task_edited_file_checkouts_history_started_at": {"fixture": "kept"},
            "session_edited_files": {"fixture": "kept"},
            "task_edited_files": {"fixture": "kept"},
        });
        let ledgers = ledgers.as_object().unwrap();
        let names: Vec<_> = ledgers.keys().collect();
        let mut before = json!({
            "_agent_definition_keys": names,
            "_agent_definition_explicit_keys": names,
        });
        before.as_object_mut().unwrap().extend(ledgers.clone());
        put_variables(&pool, &before).await?;

        reset_operator_identity(&pool, SCOPE).await?;

        let stored = stored_variables(&pool).await?;
        for (name, value) in ledgers {
            assert_eq!(stored.get(name), Some(value), "{name}");
        }
        Ok(())
    })
}
