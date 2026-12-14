mod support;

use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};

use anyhow::Result;
use chrono::{DateTime, Utc};
use gobby_core::postgres_pool::Pool;
use gobby_sessions::step_instances::{
    BindingCheck, active_step_instance, release_lost_binding, save_step_variables,
};
use gobby_sessions::variables::StepInstanceMutation;
use serde_json::{Map, Value, json};
use tracing::{
    Event, Level, Metadata, Subscriber,
    span::{Attributes, Id, Record},
};
use uuid::Uuid;

use support::{PROJECT, SESSION, with_session};

/// A body that is valid under the name its row gives it.
const VALID_DEFINITION: &str =
    r#"{"prompts": {"agent": "synthetic"}, "workflows": {"rule_selectors": {}}}"#;

const INSTANCE: Uuid = Uuid::from_u128(601);
const BOUND: Uuid = Uuid::from_u128(602);
const SELECTED: Uuid = Uuid::from_u128(603);
const OTHER_SESSION: Uuid = Uuid::from_u128(604);

fn step_list(binding: &str, working: &str) -> Value {
    json!([
        {"name": binding, "on_mcp_success": [
            {"server": "gobby-tasks", "tool": "claim_task", "variable": "assigned_task_id"}
        ]},
        {"name": working}
    ])
}

async fn seed(pool: &Pool, assigned: Value, defaults: Value, working: &str) -> Result<Value> {
    let client = pool.get().await?;
    let snapshot = json!({"steps": step_list("old-bind", "old-work"), "variables": {}});
    let variables = json!({"assigned_task_id": assigned, "reset": "edited", "keep": "instance"});
    client
        .execute(
            "INSERT INTO agent_step_instances
         (id, session_id, agent_name, current_step, snapshot_json, variables,
          step_action_count, total_action_count, context_injected, step_entered_at, updated_at)
         VALUES ($1, $2, 'fixture-binding', $3, $4, $5, 3, 7, true,
                 '2000-01-01T00:00:00Z', '2000-01-01T00:00:00Z')",
            &[&INSTANCE, &SESSION, &working, &snapshot, &variables],
        )
        .await?;
    client
        .execute(
            "INSERT INTO agent_definitions (id, project_id, name, definition_json)
         VALUES (gen_random_uuid(), $1, 'fixture-binding', $2::text::jsonb)",
            &[&PROJECT, &VALID_DEFINITION],
        )
        .await?;
    client
        .execute(
            "INSERT INTO agent_step_workflows (id, agent_definition_id, steps_json, variables_json)
         SELECT gen_random_uuid(), id, $2, $3 FROM agent_definitions
         WHERE project_id = $1 AND name = 'fixture-binding'",
            &[&PROJECT, &step_list("bind", "working"), &defaults],
        )
        .await?;
    Ok(snapshot)
}

async fn rewind(pool: &Pool, variables: Value, check: BindingCheck) -> Result<bool> {
    let variables = variables.as_object().unwrap();
    let lock = StepInstanceMutation::new(SESSION);
    Ok(pool
        .transaction(Some(&lock), async |txn| {
            release_lost_binding(txn, SESSION, variables, check).await
        })
        .await?)
}

#[test]
fn authoritative_rewinds_a_stale_projected_claim_and_restores_installed_defaults() -> Result<()> {
    with_session("active", async |pool| {
        let snapshot = seed(
            &pool,
            json!(BOUND),
            json!({"assigned_task_id": null, "reset": "default", "new_default": true}),
            "working",
        )
        .await?;
        let projected_claims = json!({"claimed_tasks": {(BOUND.to_string()): "#40"}});
        assert!(!rewind(&pool, projected_claims.clone(), BindingCheck::Projected).await?);
        assert!(rewind(&pool, projected_claims, BindingCheck::Authoritative).await?);

        let client = pool.get().await?;
        let row = client
            .query_one(
                "SELECT id, agent_name, snapshot_json, variables, current_step, step_action_count,
                    total_action_count, context_injected, step_entered_at, updated_at
             FROM agent_step_instances WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        assert_eq!(row.try_get::<_, Uuid>("id")?, INSTANCE);
        assert_eq!(row.try_get::<_, String>("agent_name")?, "fixture-binding");
        assert_eq!(row.try_get::<_, Value>("snapshot_json")?, snapshot);
        assert_eq!(row.try_get::<_, String>("current_step")?, "bind");
        assert_eq!(row.try_get::<_, i32>("step_action_count")?, 0);
        assert_eq!(row.try_get::<_, i32>("total_action_count")?, 7);
        assert!(row.try_get::<_, bool>("context_injected")?);
        assert_eq!(
            row.try_get::<_, Value>("variables")?,
            json!({
                "assigned_task_id": null, "reset": "default", "new_default": true, "keep": "instance"
            })
        );
        let original_timestamp = "2000-01-01T00:00:00Z".parse::<DateTime<Utc>>()?;
        assert!(row.try_get::<_, DateTime<Utc>>("step_entered_at")? > original_timestamp);
        assert!(row.try_get::<_, DateTime<Utc>>("updated_at")? > original_timestamp);
        Ok(())
    })
}

#[test]
fn projected_rewind_requires_live_ownership_to_switch_a_held_binding() -> Result<()> {
    with_session("active", async |pool| {
        seed(
            &pool,
            json!(BOUND),
            json!({"assigned_task_id": null}),
            "working",
        )
        .await?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
             VALUES ($1, $3, 'Bound fixture', 40, $4), ($2, $3, 'Selected fixture', 41, NULL)",
                &[&BOUND, &SELECTED, &PROJECT, &SESSION],
            )
            .await?;
        let variables = json!({
            "active_task_id": SELECTED,
            "claimed_tasks": {(BOUND.to_string()): "#40", (SELECTED.to_string()): "#41"}
        });
        assert!(!rewind(&pool, variables.clone(), BindingCheck::Projected).await?);
        client
            .execute(
                "UPDATE tasks SET claimed_by_session_id = $1 WHERE id = $2",
                &[&SESSION, &SELECTED],
            )
            .await?;
        assert!(rewind(&pool, variables, BindingCheck::Projected).await?);
        Ok(())
    })
}

#[test]
fn bound_task_ownership_controls_rewind_without_projected_claims() -> Result<()> {
    with_session("active", async |pool| {
        seed(
            &pool,
            json!(BOUND),
            json!({"assigned_task_id": null}),
            "working",
        )
        .await?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO sessions (id, external_id, machine_id, source, project_id, seq_num)
             SELECT $1, 'fixture-other-session', machine_id, source, project_id, 10
             FROM sessions WHERE id = $2",
                &[&OTHER_SESSION, &SESSION],
            )
            .await?;
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
             VALUES ($1, $2, 'Bound fixture', 40, $3)",
                &[&BOUND, &PROJECT, &SESSION],
            )
            .await?;
        let snapshot_row = "SELECT to_jsonb(i) FROM agent_step_instances i WHERE session_id = $1";
        let before: Value = client
            .query_one(snapshot_row, &[&SESSION])
            .await?
            .try_get(0)?;
        let owned_authoritative = rewind(&pool, json!({}), BindingCheck::Authoritative).await?;
        let owned_projected = rewind(&pool, json!({}), BindingCheck::Projected).await?;
        let after: Value = client
            .query_one(snapshot_row, &[&SESSION])
            .await?
            .try_get(0)?;
        assert_eq!(after, before);

        let mut outcomes = vec![
            ("open and owned, authoritative", owned_authoritative),
            (
                "open and owned, projected without claimed_tasks",
                owned_projected,
            ),
        ];
        for (label, owner, closed) in [
            ("closed and still naming this session", SESSION, true),
            ("open and claimed by another session", OTHER_SESSION, false),
        ] {
            client
                .execute(
                    "UPDATE tasks SET claimed_by_session_id = $1,
                                  closed_at = CASE WHEN $2 THEN now() END,
                                  closed_reason = CASE WHEN $2 THEN 'fixture' END
                 WHERE id = $3",
                    &[&owner, &closed, &BOUND],
                )
                .await?;
            client
                .execute(
                    "UPDATE agent_step_instances SET current_step = 'working', variables = $1
                 WHERE session_id = $2",
                    &[&json!({"assigned_task_id": BOUND}), &SESSION],
                )
                .await?;
            outcomes.push((
                label,
                rewind(&pool, json!({}), BindingCheck::Authoritative).await?,
            ));
        }
        assert_eq!(
            outcomes,
            [
                ("open and owned, authoritative", false),
                ("open and owned, projected without claimed_tasks", false),
                ("closed and still naming this session", true),
                ("open and claimed by another session", true),
            ]
        );
        Ok(())
    })
}

#[test]
fn bound_display_reference_matches_projection_but_is_missing_in_storage() -> Result<()> {
    with_session("active", async |pool| {
        seed(
            &pool,
            json!("#40"),
            json!({"assigned_task_id": null}),
            "working",
        )
        .await?;
        let client = pool.get().await?;
        client
            .execute(
                "INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id)
             VALUES ($1, $2, 'Bound fixture', 40, $3)",
                &[&BOUND, &PROJECT, &SESSION],
            )
            .await?;
        let mut claims = json!({"claimed_tasks": {(BOUND.to_string()): "#40"}});
        let projected = rewind(&pool, claims.clone(), BindingCheck::Projected).await?;
        claims["active_task_id"] = json!(BOUND);
        let same_active = rewind(&pool, claims.clone(), BindingCheck::Projected).await?;
        let raw_authoritative = rewind(&pool, claims, BindingCheck::Authoritative).await?;
        assert_eq!(
            [projected, same_active, raw_authoritative],
            [false, false, true]
        );
        Ok(())
    })
}

#[test]
fn rewind_is_inert_without_an_eligible_step_or_visible_binding() -> Result<()> {
    with_session("active", async |pool| {
        seed(
            &pool,
            Value::Null,
            json!({"assigned_task_id": null}),
            "working",
        )
        .await?;
        let session_binding = json!({"assigned_task_id": BOUND});
        assert!(!rewind(&pool, session_binding.clone(), BindingCheck::Authoritative).await?);
        let client = pool.get().await?;
        client
            .execute(
                "UPDATE agent_step_instances SET variables = '{}'::jsonb WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        assert!(!rewind(&pool, session_binding.clone(), BindingCheck::Authoritative).await?);
        client
            .execute(
                "UPDATE agent_step_instances SET current_step = 'bind', variables = $2
             WHERE session_id = $1",
                &[&SESSION, &session_binding],
            )
            .await?;
        assert!(
            !rewind(
                &pool,
                Value::Object(Map::new()),
                BindingCheck::Authoritative
            )
            .await?
        );

        client
            .execute(
                "UPDATE agent_step_instances SET current_step = 'working', enabled = false
             WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        assert!(!rewind(&pool, json!({}), BindingCheck::Authoritative).await?);

        client
            .execute(
                "UPDATE agent_step_instances SET enabled = true WHERE session_id = $1",
                &[&SESSION],
            )
            .await?;
        client
            .execute(
                "UPDATE agent_step_workflows SET steps_json = $1",
                &[&json!([{"name": "bind"}, {"name": "working"}])],
            )
            .await?;
        assert!(!rewind(&pool, json!({}), BindingCheck::Authoritative).await?);
        Ok(())
    })
}

/// `src/gobby/workflows/step_instances.py:149-163`, `:209-234`: a refused installed workflow
/// leaves the snapshot to decide the rewind, and a refused snapshot leaves nothing to rewind.
#[test]
fn rewind_reads_only_workflows_the_agent_model_accepts() -> Result<()> {
    with_session("active", async |pool| {
        seed(&pool, json!(BOUND), json!({}), "working").await?;
        let client = pool.get().await?;
        let refuse = |mut steps: Value| {
            steps[0]["allowed_tools"] = json!(7);
            steps
        };
        let installed = step_list("bind", "working");
        let snapshot = step_list("old-bind", "old-work");
        let rows = [
            (
                "refused installed workflow",
                refuse(installed.clone()),
                snapshot.clone(),
                "old-work",
            ),
            ("refused snapshot", installed, refuse(snapshot), "working"),
        ];
        let mut answers = Vec::new();
        for (name, installed, snapshot, step) in rows {
            client
                .execute(
                    "UPDATE agent_step_workflows SET steps_json = $1",
                    &[&installed],
                )
                .await?;
            client
                .execute(
                    "UPDATE agent_step_instances SET snapshot_json = $1, current_step = $2,
                         variables = $3 WHERE session_id = $4",
                    &[
                        &json!({"steps": snapshot}),
                        &step,
                        &json!({"assigned_task_id": BOUND}),
                        &SESSION,
                    ],
                )
                .await?;
            let rewound = rewind(&pool, json!({}), BindingCheck::Authoritative).await?;
            let current: String = client
                .query_one(
                    "SELECT current_step FROM agent_step_instances WHERE session_id = $1",
                    &[&SESSION],
                )
                .await?
                .try_get(0)?;
            answers.push((name, rewound, current));
        }
        assert_eq!(
            answers,
            [
                ("refused installed workflow", true, "old-bind".to_owned()),
                ("refused snapshot", false, "working".to_owned()),
            ]
        );
        Ok(())
    })
}

#[derive(Clone, Default)]
struct StepWarnings(Arc<AtomicUsize>);

impl Subscriber for StepWarnings {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        *metadata.level() == Level::WARN && metadata.target() == "gobby_sessions::step_instances"
    }

    fn event(&self, event: &Event<'_>) {
        if self.enabled(event.metadata()) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn new_span(&self, _: &Attributes<'_>) -> Id {
        Id::from_u64(1)
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

/// `src/gobby/workflows/step_instances.py`, `_update_mutable`: the map is replaced, so a key left
/// out of it is gone. Every other column keeps its value.
#[test]
fn saved_step_variables_replace_the_map_and_keep_the_other_columns() -> Result<()> {
    with_session("active", async |pool| {
        seed(&pool, json!(BOUND), json!({"hue": "red"}), "working").await?;
        let client = pool.get().await?;
        let stored = async || -> Result<(Value, Value, DateTime<Utc>)> {
            let row = client
                .query_one(
                    "SELECT variables, to_jsonb(i) - 'variables' - 'updated_at', updated_at
                     FROM agent_step_instances i WHERE session_id = $1",
                    &[&SESSION],
                )
                .await?;
            Ok((row.try_get(0)?, row.try_get(1)?, row.try_get(2)?))
        };
        let save = async |session_id: Uuid, variables: Value| -> Result<bool> {
            let variables = variables.as_object().unwrap();
            let lock = StepInstanceMutation::new(session_id);
            Ok(pool
                .transaction(Some(&lock), async |txn| {
                    save_step_variables(txn, session_id, variables).await
                })
                .await?)
        };

        let (_, columns, seeded_at) = stored().await?;
        let replacement = json!({"keep": "changed", "added": {"count": 1}});
        assert!(save(SESSION, replacement.clone()).await?);
        let (variables, kept, saved_at) = stored().await?;
        assert_eq!((variables, kept), (replacement.clone(), columns));
        assert!(saved_at > seeded_at);

        assert!(!save(OTHER_SESSION, json!({})).await?);
        assert_eq!(stored().await?.0, replacement);
        Ok(())
    })
}

#[test]
fn corrupt_snapshot_is_reported_as_no_active_instance() -> Result<()> {
    let warnings = StepWarnings::default();
    let instance = tracing::subscriber::with_default(warnings.clone(), || {
        with_session("active", async |pool| {
            seed(&pool, json!(BOUND), json!({}), "working").await?;
            let client = pool.get().await?;
            client
                .execute(
                    "UPDATE agent_step_instances SET snapshot_json = $1 WHERE session_id = $2",
                    &[&json!("{"), &SESSION],
                )
                .await?;
            Ok(pool
                .transaction(None, async |txn| active_step_instance(txn, SESSION).await)
                .await?)
        })
    });
    assert!(instance?.is_none());
    assert_eq!(warnings.0.load(Ordering::Relaxed), 1);
    Ok(())
}

#[test]
fn corrupt_instance_variables_warn_and_rewind_as_empty() -> Result<()> {
    let warnings = StepWarnings::default();
    let (rewound, stored) = tracing::subscriber::with_default(warnings.clone(), || {
        with_session("active", async |pool| {
            let defaults = json!({"reset": "default"});
            seed(&pool, json!(BOUND), defaults, "working").await?;
            let client = pool.get().await?;
            client
                .execute(
                    "UPDATE agent_step_instances SET variables = $1 WHERE session_id = $2",
                    &[&json!("{"), &SESSION],
                )
                .await?;
            let rewound = rewind(
                &pool,
                json!({"assigned_task_id": BOUND}),
                BindingCheck::Authoritative,
            )
            .await?;
            let stored: Value = client
                .query_one(
                    "SELECT variables FROM agent_step_instances WHERE session_id = $1",
                    &[&SESSION],
                )
                .await?
                .try_get(0)?;
            Ok((rewound, stored))
        })
    })?;
    assert!(rewound);
    assert_eq!(stored, json!({"reset": "default"}));
    assert_eq!(warnings.0.load(Ordering::Relaxed), 1);
    Ok(())
}
