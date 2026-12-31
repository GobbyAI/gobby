//! Scope and completeness for standalone coverage's read-only input.

use super::{Context, Fixture, Hub, Result, SEED_MACHINE_ID, SERVER, ToolCaller, Uuid, json};

const SNAPSHOT: &str = "get_coverage_snapshot";

#[test]
fn worktree_evidence_follows_the_task_artifact_on_the_calling_machine() -> Result<()> {
    let hub = Hub::open()?;
    let registry = hub.registry(2, false)?;
    let project = Uuid::new_v4().to_string();
    let other_project = Uuid::new_v4().to_string();
    let fixture = Fixture::seed(
        &hub.harness,
        &project,
        &json!({"name": "worktree coverage", "seed": []}),
    )?;
    let _other = Fixture::seed(
        &hub.harness,
        &other_project,
        &json!({"name": "other coverage project", "seed": []}),
    )?;
    let machine = Uuid::new_v4().to_string();
    let task = Uuid::new_v4().to_string();
    let other_task = Uuid::new_v4().to_string();
    let worktree = Uuid::new_v4().to_string();
    let path = fixture.root().join("registered");
    let path = path.to_str().context("worktree path")?;
    hub.harness.execute(
        "INSERT INTO machines (id, owner_user_id)
         SELECT $1::text::uuid, owner_user_id FROM machines WHERE id = $2::text::uuid",
        &[&machine, &SEED_MACHINE_ID],
    );
    hub.harness.execute(
        "INSERT INTO tasks (id, project_id, title, seq_num, path_cache, labels,
                            priority, task_type, review_status, category, review_fail_count)
         VALUES ($1::text::uuid, $3::text::uuid, 'coverage task', 1, '1', '[]', 2, 'task', 'pending', 'code', 0),
                ($2::text::uuid, $3::text::uuid, 'other task', 2, '2', '[]', 2, 'task', 'pending', 'code', 0)",
        &[&task, &other_task, &project],
    );
    hub.harness.execute(
        "INSERT INTO worktrees (id, project_id, machine_id, task_id, worktree_path)
         VALUES ($1::text::uuid, $2::text::uuid, $3::text::uuid, $4::text::uuid, $5)",
        &[&worktree, &project, &SEED_MACHINE_ID, &task, &path],
    );
    hub.harness.execute(
        "INSERT INTO task_artifacts (task_id, worktree_id, worktree_path, base_commit_sha)
         VALUES ($1::text::uuid, $2::text::uuid, $3, '1234567890123456789012345678901234567890')",
        &[&task, &worktree, &path],
    );
    let call = |task_ref| {
        hub.runtime.block_on(registry.call(
            SERVER,
            SNAPSHOT,
            fixture.context.clone(),
            json!({"project_id": project, "evidence": {"kind": "worktree-diff", "task_ref": task_ref}}),
        ))
    };
    let registered = call("#1")?;
    assert_eq!(registered["evidence"]["artifacts"]["path"], path);
    assert_eq!(
        registered["evidence"]["artifacts"]["base_commit_sha"],
        "1234567890123456789012345678901234567890"
    );
    assert!(call("#3")?["evidence"]["error"].is_string());
    hub.harness.execute(
        "UPDATE worktrees SET project_id = $2::text::uuid, task_id = $3::text::uuid
           WHERE id = $1::text::uuid",
        &[&worktree, &other_project, &other_task],
    );
    assert_eq!(call("#1")?["evidence"], registered["evidence"]);
    assert!(call("#2")?["evidence"]["artifacts"].is_null());
    hub.harness.execute(
        "UPDATE worktrees SET machine_id = $2::text::uuid WHERE id = $1::text::uuid",
        &[&worktree, &machine],
    );
    assert_eq!(
        call("#1")?["evidence"]["artifacts"],
        json!({"path": null, "base_commit_sha": null, "landed_tip": null})
    );
    Ok(())
}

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
    let empty = hub.runtime.block_on(registry.call(
        SERVER,
        SNAPSHOT,
        caller.context.clone(),
        json!({"project_id": target_project}),
    ))?;
    assert_eq!(empty["tasks"], json!([]));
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
    let authoritative = call(caller.context.clone(), &target_project)?;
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
    let unknown = call(caller.context, &Uuid::new_v4().to_string())?;
    assert_eq!(unknown["error"], "invalid_project");
    assert!(unknown.get("tasks").is_none());
    Ok(())
}
