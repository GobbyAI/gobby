//! Scope and completeness for standalone coverage's read-only input.

use super::{Context, Fixture, Hub, Result, SERVER, ToolCaller, Uuid, json};

const SNAPSHOT: &str = "get_coverage_snapshot";

#[test]
fn standalone_coverage_snapshot_honors_explicit_project_and_returns_every_row() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let caller_project = Uuid::new_v4().to_string();
    let target_project = Uuid::new_v4().to_string();
    let caller = Fixture::seed(
        &hub.harness,
        &caller_project,
        &json!({"name": "coverage caller", "seed": []}),
    )?;
    let _target = Fixture::seed(
        &hub.harness,
        &target_project,
        &json!({"name": "coverage target", "seed": []}),
    )?;
    hub.harness.execute(
        "INSERT INTO tasks (id, project_id, title, seq_num, path_cache, labels,
                            priority, task_type, review_status, category, review_fail_count)
         SELECT gen_random_uuid(), $1::text::uuid, 'Synthetic coverage task', n, n::text,
                CASE WHEN n = 1001 THEN '[\"covers:plan:A1.1\"]'::jsonb ELSE '[]'::jsonb END,
                2, 'task', 'pending', 'code', 0
           FROM generate_series(1, 1001) AS n",
        &[&target_project],
    );
    let mut managed = caller.context.clone();
    let Some(ToolCaller::Session {
        session_id,
        user_id,
        project_id,
    }) = managed.caller.take()
    else {
        anyhow::bail!("fixture did not seed a verified session");
    };
    managed.caller = Some(ToolCaller::Agent {
        session_id,
        user_id,
        project_id,
        agent_run_id: None,
    });
    let call = |context, project: &str| {
        hub.runtime.block_on(registry.call(
            SERVER,
            SNAPSHOT,
            context,
            json!({"project_id": project}),
        ))
    };
    let from_managed = call(managed, &target_project)?;
    let authoritative = call(caller.context, &target_project)?;
    assert_eq!(
        from_managed, authoritative,
        "managed and hand-started callers use the same explicit project selector"
    );
    let rows = authoritative["tasks"].as_array().context("task rows")?;
    assert_eq!(rows.len(), 1001);
    let covering = rows
        .iter()
        .find(|task| task["reference"] == "#1001")
        .context("covering leaf beyond 1000 rows")?;
    assert_eq!(covering["labels"], json!(["covers:plan:A1.1"]));
    Ok(())
}
