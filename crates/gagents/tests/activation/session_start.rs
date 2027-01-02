use anyhow::Result;
use gobby_agents::activation::ActivationOutcome;
use gobby_agents::session_start_activation::{
    VerifiedSessionStartActivation, reconcile_bound_session_start_activation,
    reconcile_session_start_activation, reconcile_session_start_activation_until,
};
use gobby_agents::workspaces::definition_binding::{WorkspaceRebind, WorkspaceUnavailable};
use gobby_core::postgres_pool::Pool;
use gobby_workflows::event::SessionSource;
use serde_json::{Value, json};
use uuid::Uuid;

use super::db::{MACHINE, OTHER, PROJECT, SESSION, put_variables, stored_variables, with_db};
use super::definition_binding::{BindingCall, FixtureDefinitionWorkspaceBinding};
use super::{ledgers, stored_ledgers};

const CONFIGURED: &str = "fixture-session-start-configured";
const RETAINED: &str = "fixture-session-start-retained";
const SPAWNED: &str = "fixture-session-start-spawned";

fn admitted() -> VerifiedSessionStartActivation {
    VerifiedSessionStartActivation {
        session_id: SESSION,
        project_id: Some(PROJECT),
        machine_id: MACHINE,
        source: SessionSource::Codex,
    }
}

fn workspace() -> FixtureDefinitionWorkspaceBinding {
    FixtureDefinitionWorkspaceBinding::new([Ok(WorkspaceRebind {
        dir: "/fixture/session-start".into(),
        receipt: "fixture-session-start-receipt".into(),
    })])
}

async fn configure_default(pool: &Pool, name: &str) -> Result<()> {
    pool.get()
        .await?
        .execute(
            "INSERT INTO config_store (key, value) VALUES ('default_agent', $1)",
            &[&json!(name).to_string()],
        )
        .await?;
    Ok(())
}

async fn seed_definition(pool: &Pool, name: &str) -> Result<Uuid> {
    let id = Uuid::new_v4();
    let body = json!({
        "provider": "inherit",
        "surfaces": ["persona"],
        "prompts": {"persona": "Fixture SessionStart persona."},
        "workflows": {"rule_selectors": {"include": ["tag:fixture-session-start"]}},
    });
    pool.get()
        .await?
        .execute(
            "INSERT INTO agent_definitions (id, name, enabled, definition_json, source)
             VALUES ($1, $2, true, $3, 'custom')",
            &[&id, &name, &body],
        )
        .await?;
    Ok(id)
}

async fn assert_applied(pool: &Pool, agent: &str, definition_id: Uuid) -> Result<Value> {
    let binding = workspace();
    let outcome = reconcile_session_start_activation(pool, &binding, admitted()).await?;
    assert!(
        matches!(outcome, Some(ActivationOutcome::Applied { .. })),
        "{outcome:?}"
    );
    let variables = stored_variables(pool).await?;
    assert_eq!(variables["_agent_type"], agent);
    let row = pool
        .get()
        .await?
        .query_one(
            "SELECT definition_id, session_project_id FROM session_agent_definition_bindings
             WHERE session_id = $1",
            &[&SESSION],
        )
        .await?;
    assert_eq!(row.get::<_, Uuid>(0), definition_id);
    assert_eq!(row.get::<_, Option<Uuid>>(1), Some(PROJECT));
    assert!(
        matches!(&binding.take_calls()[..], [BindingCall::Rebind(request)]
        if request.session_id == SESSION.to_string()
            && request.project_id == PROJECT.to_string() && request.seq_num == 9)
    );
    Ok(variables)
}

#[test]
fn session_start_applies_the_configured_definition() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        let definition_id = seed_definition(&pool, CONFIGURED).await?;
        assert_applied(&pool, CONFIGURED, definition_id).await?;
        Ok(())
    })
}

#[test]
fn session_start_retains_the_existing_named_identity() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        seed_definition(&pool, CONFIGURED).await?;
        let definition_id = seed_definition(&pool, RETAINED).await?;
        put_variables(&pool, &json!({"_agent_type": RETAINED})).await?;
        assert_applied(&pool, RETAINED, definition_id).await?;
        Ok(())
    })
}

#[test]
fn session_start_derives_spawned_identity_from_the_bound_run() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        seed_definition(&pool, CONFIGURED).await?;
        let definition_id = seed_definition(&pool, SPAWNED).await?;
        let run = Uuid::new_v4();
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO agent_runs (id, machine_id, parent_session_id, child_session_id,
                                     agent_name, provider, prompt)
             VALUES ($1, $2, $3, $4, $5, 'codex', 'fixture request')",
                &[&run, &MACHINE, &OTHER, &SESSION, &SPAWNED],
            )
            .await?;
        client
            .execute(
                "UPDATE sessions SET agent_run_id = $2, agent_depth = 1 WHERE id = $1",
                &[&SESSION, &run],
            )
            .await?;
        drop(client);
        let variables = assert_applied(&pool, SPAWNED, definition_id).await?;
        assert_eq!(variables["is_spawned_agent"], true);
        Ok(())
    })
}

/// A refused folder alone keeps no limits from the repair before a rule pass: the definition's
/// own lists are stored, and no folder or persistent claim is (agents.py:203-227).
#[test]
fn the_bounded_activation_stores_the_limits_without_a_refused_folder() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        let id = seed_definition(&pool, CONFIGURED).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE agent_definitions SET definition_json = definition_json || $2 WHERE id = $1",
                &[
                    &id,
                    &json!({
                        "persistent_workspace": true,
                        "blocked_tools": ["Fixture"],
                        "blocked_mcp_tools": ["fixture:blocked"],
                    }),
                ],
            )
            .await?;
        let binding = FixtureDefinitionWorkspaceBinding::new([Err(WorkspaceUnavailable {
            reason: "synthetic refusal".into(),
        })]);
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let outcome =
            reconcile_session_start_activation_until(&pool, &binding, admitted(), deadline).await?;
        assert!(
            matches!(outcome, Some(ActivationOutcome::Applied { .. })),
            "{outcome:?}"
        );
        let stored = stored_variables(&pool).await?;
        assert_eq!(stored["_agent_type"], CONFIGURED);
        assert_eq!(stored["_agent_blocked_tools"], json!(["Fixture"]));
        assert_eq!(
            stored["_agent_blocked_mcp_tools"],
            json!(["fixture:blocked"])
        );
        assert_eq!(stored["_agent_workspace_dir"], Value::Null);
        assert_eq!(stored["_agent_workspace_definition"], Value::Null);
        assert_eq!(stored["_agent_workspace_persistent"], false);
        assert!(
            matches!(&binding.take_calls()[..], [BindingCall::Rebind(_)]),
            "the folder is asked for once"
        );
        Ok(())
    })
}

/// The repair before a rule pass sets up no session that ended since it was read.
#[test]
fn the_bounded_activation_holds_a_session_that_ended() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        seed_definition(&pool, CONFIGURED).await?;
        let before = json!({"fixture": true});
        put_variables(&pool, &before).await?;
        for status in ["expired", "deleted"] {
            pool.get()
                .await?
                .execute(
                    "UPDATE sessions SET status = $2 WHERE id = $1",
                    &[&SESSION, &status],
                )
                .await?;
            let binding = workspace();
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
            let outcome =
                reconcile_session_start_activation_until(&pool, &binding, admitted(), deadline)
                    .await?;
            assert_eq!(
                outcome,
                Some(ActivationOutcome::Held {
                    status: "session_context_mismatch",
                    current: None,
                }),
                "{status}"
            );
            assert_eq!(stored_variables(&pool).await?, before, "{status}");
            assert!(binding.take_calls().is_empty(), "{status}");
        }
        Ok(())
    })
}

#[test]
fn session_start_holds_an_unavailable_retained_identity() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        seed_definition(&pool, CONFIGURED).await?;
        let before = json!({"_agent_type": RETAINED});
        put_variables(&pool, &before).await?;
        let binding = workspace();
        assert_eq!(
            reconcile_session_start_activation(&pool, &binding, admitted()).await?,
            Some(ActivationOutcome::Held {
                status: "definition_unavailable",
                current: Some(RETAINED.into()),
            }),
        );
        assert_eq!(stored_variables(&pool).await?, before);
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

#[test]
fn session_start_explicitly_disabled_returns_unbound() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, "none").await?;
        let binding = workspace();
        assert_eq!(
            reconcile_session_start_activation(&pool, &binding, admitted()).await?,
            None
        );
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

async fn activate_bound(
    pool: &Pool,
    binding: &FixtureDefinitionWorkspaceBinding,
) -> Result<Option<ActivationOutcome>> {
    pool.get()
        .await?
        .execute(
            "UPDATE sessions SET session_type = 'terminal', status = 'active' WHERE id = $1",
            &[&SESSION],
        )
        .await?;
    Ok(reconcile_bound_session_start_activation(
        pool,
        binding,
        admitted(),
        "activation",
        "terminal",
    )
    .await?)
}

#[test]
fn bound_session_start_preserves_injection_only_for_the_same_workspace() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        seed_definition(&pool, CONFIGURED).await?;
        for (before_dir, expected_injected) in [
            ("/fixture/session-start", true),
            ("/fixture/previous-workspace", false),
        ] {
            put_variables(
                &pool,
                &json!({
                    "_agent_workspace_dir": before_dir,
                    "_agent_workspace_injected": true,
                }),
            )
            .await?;
            let binding = workspace();
            assert!(matches!(
                activate_bound(&pool, &binding).await?,
                Some(ActivationOutcome::Applied { .. })
            ));
            let variables = stored_variables(&pool).await?;
            assert_eq!(variables["_agent_workspace_dir"], "/fixture/session-start");
            assert_eq!(variables["_agent_workspace_injected"], expected_injected);
            assert!(matches!(
                &binding.take_calls()[..],
                [BindingCall::Rebind(_)]
            ));
        }
        Ok(())
    })
}

/// RED: workspace_bindings.py:103 clears the epic folder at a session start for `default` alone.
/// Documented difference: another definition still clears a folder the session really has, and
/// masks a variable default of that name, because either would be a folder the seat may write.
#[test]
fn session_start_writes_no_epic_folder_where_there_is_none() -> Result<()> {
    const EPIC: &str = "_agent_workspace_epic_dir";
    let epic = |variables: &Value| variables.get(EPIC).cloned();
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        let configured = seed_definition(&pool, CONFIGURED).await?;
        let default = seed_definition(&pool, "default").await?;
        for (before, after) in [
            (json!({}), None),
            (json!({EPIC: null}), Some(Value::Null)),
            (json!({EPIC: "/fixture/old-epic"}), Some(Value::Null)),
        ] {
            put_variables(&pool, &before).await?;
            let stored = assert_applied(&pool, CONFIGURED, configured).await?;
            assert_eq!(epic(&stored), after, "{before}");
        }
        pool.get()
            .await?
            .execute(
                "INSERT INTO session_variable_defaults (id, name, enabled, default_value, source)
                 VALUES (gen_random_uuid(), $1, true, '\"/fixture/default-epic\"', 'installed')",
                &[&EPIC],
            )
            .await?;
        put_variables(&pool, &json!({})).await?;
        let stored = assert_applied(&pool, CONFIGURED, configured).await?;
        assert_eq!(epic(&stored), Some(Value::Null), "a default of that name");
        pool.get()
            .await?
            .execute("DELETE FROM session_variable_defaults", &[])
            .await?;
        put_variables(&pool, &json!({"_clear_identity_reset": true})).await?;
        let stored = assert_applied(&pool, "default", default).await?;
        assert_eq!(epic(&stored), Some(Value::Null), "the default definition");
        Ok(())
    })
}

#[test]
fn bound_session_start_binds_default_workspace_without_enabling_a_definition() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, "none").await?;
        put_variables(&pool, &json!({"keep": true})).await?;
        let binding = workspace();
        assert_eq!(activate_bound(&pool, &binding).await?, None);
        let after = stored_variables(&pool).await?;
        assert_eq!(after["_agent_workspace_dir"], "/fixture/session-start");
        assert_eq!(after["_agent_workspace_definition"], "default");
        assert_eq!(after["_agent_workspace_persistent"], false);
        assert_eq!(after["_agent_workspace_injected"], false);
        assert_eq!(after["keep"], true);
        assert!(after.get("_agent_type").is_none());
        assert!(after.get("_agent_definition_hash").is_none());
        assert!(
            matches!(&binding.take_calls()[..], [BindingCall::BindUnchanged(request)]
            if request.definition.is_none() && !request.persistent)
        );
        Ok(())
    })
}

#[test]
fn bound_session_start_keeps_or_leaves_absent_workspace_when_definition_is_unavailable()
-> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        seed_definition(&pool, CONFIGURED).await?;
        for before in [
            json!({"_agent_type": RETAINED}),
            json!({"_agent_type": RETAINED, "_agent_workspace_dir": "/fixture/existing",
                   "_agent_workspace_injected": true}),
        ] {
            put_variables(&pool, &before).await?;
            let binding = workspace();
            assert_eq!(
                activate_bound(&pool, &binding).await?,
                Some(ActivationOutcome::Held {
                    status: "definition_unavailable",
                    current: Some(RETAINED.into()),
                })
            );
            assert_eq!(stored_variables(&pool).await?, before);
            assert!(binding.take_calls().is_empty());
        }
        Ok(())
    })
}

#[test]
fn session_start_refuses_a_mismatched_local_context() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        seed_definition(&pool, CONFIGURED).await?;
        let binding = workspace();
        let before = json!({"fixture_unchanged": true});
        put_variables(&pool, &before).await?;
        for input in [
            VerifiedSessionStartActivation {
                machine_id: Uuid::nil(),
                ..admitted()
            },
            VerifiedSessionStartActivation {
                project_id: None,
                ..admitted()
            },
            VerifiedSessionStartActivation {
                source: SessionSource::Claude,
                ..admitted()
            },
        ] {
            assert_eq!(
                reconcile_session_start_activation(&pool, &binding, input).await?,
                Some(ActivationOutcome::Held {
                    status: "session_context_mismatch",
                    current: None
                }),
            );
        }
        assert_eq!(stored_variables(&pool).await?, before);
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

/// N2 (RED 5376, PASS guard). The ordinary bound activation stays active-only: on an expired
/// row it is held and writes nothing. Only the separate entry point for a row the start accepted
/// may activate an expired one (plan 5376/5377, K3).
#[test]
fn bound_session_start_holds_an_expired_row_and_writes_nothing() -> Result<()> {
    with_db(async |pool| {
        configure_default(&pool, CONFIGURED).await?;
        seed_definition(&pool, CONFIGURED).await?;
        let before = json!({"fixture_unchanged": true});
        put_variables(&pool, &before).await?;
        pool.get()
            .await?
            .execute(
                "UPDATE sessions SET session_type = 'terminal', status = 'expired' WHERE id = $1",
                &[&SESSION],
            )
            .await?;
        let binding = workspace();
        let outcome = reconcile_bound_session_start_activation(
            &pool,
            &binding,
            admitted(),
            "activation",
            "terminal",
        )
        .await?;
        assert_eq!(
            outcome,
            Some(ActivationOutcome::Held {
                status: "session_context_mismatch",
                current: None,
            })
        );
        assert_eq!(stored_variables(&pool).await?, before);
        assert!(binding.take_calls().is_empty());
        Ok(())
    })
}

/// A session start goes ahead with a definition that declares the edit ledgers, writes its
/// ordinary variable, and leaves the ledgers as they were: stored, or absent.
#[test]
fn session_start_leaves_the_edit_ledgers_a_definition_declares() -> Result<()> {
    for before in [ledgers("kept"), serde_json::Map::new()] {
        with_db(async |pool| {
            configure_default(&pool, CONFIGURED).await?;
            let definition_id = seed_definition(&pool, CONFIGURED).await?;
            let mut declared = ledgers("forged");
            declared.insert("fixture_declared".into(), json!("written"));
            pool.get()
                .await?
                .execute(
                    "UPDATE agent_definitions
                     SET definition_json = jsonb_set(definition_json, '{workflows,variables}', $2)
                     WHERE id = $1",
                    &[&definition_id, &Value::Object(declared)],
                )
                .await?;
            put_variables(&pool, &Value::Object(before.clone())).await?;

            let stored = assert_applied(&pool, CONFIGURED, definition_id).await?;

            assert_eq!(stored["fixture_declared"], "written");
            assert_eq!(stored_ledgers(&stored), before);
            Ok(())
        })?;
    }
    Ok(())
}
