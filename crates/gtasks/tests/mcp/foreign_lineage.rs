//! A task of another project that the caller's own descendant owns.
//!
//! Python's `resolve_lifecycle_task` admits it (src/gobby/tasks/lifecycle_access.py:92-158), but
//! the tools here refuse it all the same: task evidence (`_attestations.py:36-37`) and close
//! (`_lifecycle_close.py:77-78`) require a session of the task's project, and admission never
//! authorizes a claim. Only `review_task_memories` uses the admission, so gobby-memory's
//! `mcp_review_closure` tests hold its conditions (ruling COORD-26943-R1).
//!
//! Named difference: native evidence answers `task_not_found` for every foreign task. For this
//! one Python says "task evidence access requires a session in the task project".

use super::closure::close_effects_registry;
use super::*;

const FOREIGN_PROJECT: &str = "d6000000-0000-4000-8000-000000000001";
/// The caller's child, in the foreign project.
const CHILD: &str = "d6000000-0000-4000-8000-000000000011";
const CLAIMED_BY_CHILD: &str = "d6000000-0000-4000-8000-000000000021";
const CREATED_BY_CHILD: &str = "d6000000-0000-4000-8000-000000000022";

/// The tasks the caller's child owns, each named by its id and by its `project#N` ref.
const OWNED: [(&str, &str); 2] = [
    (CLAIMED_BY_CHILD, "lineage-foreign#1"),
    (CREATED_BY_CHILD, "lineage-foreign#2"),
];

/// Seed the lineage on top of the guarded-link fixture, whose caller is `LINK_CALLER`.
async fn seed_lineage(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES ('{FOREIGN_PROJECT}', 'lineage-foreign');
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                   seq_num, parent_session_id)
                VALUES ('{CHILD}', '{CHILD}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}',
                        'active', 1, '{LINK_CALLER}');
             INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id,
                                created_in_session_id)
                VALUES
                ('{CLAIMED_BY_CHILD}', '{FOREIGN_PROJECT}', 'claimed by child', 1, '{CHILD}',
                 NULL),
                ('{CREATED_BY_CHILD}', '{FOREIGN_PROJECT}', 'created by child', 2, NULL,
                 '{CHILD}');"
        ))
        .await?;
    Ok(())
}

/// Call `tool` as `LINK_CALLER`, whose verified claims name its own project, on this machine.
async fn call(registry: &ToolRegistry, tool: &str, args: Value) -> Result<Value> {
    let context = ToolContext {
        session_id: Some(LINK_CALLER.into()),
        project_id: Some(LINK_PROJECT.into()),
        machine_id: Some(MACHINE.into()),
        caller: Some(ToolCaller::Session {
            session_id: LINK_CALLER.into(),
            project_id: LINK_PROJECT.into(),
            user_id: None,
        }),
        ..Default::default()
    };
    Ok(registry.call(TASKS, tool, context, args).await?)
}

#[test]
fn list_attestations_refuses_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        seed_lineage(&client).await?;
        let registry = registry(vec![attestation_fragment(pool(&url)?)])?;
        for (id, reference) in OWNED {
            for task in [id, reference] {
                assert_eq!(
                    call(&registry, "list_attestations", json!({"task_id": task})).await?,
                    json!({"error": "task_not_found"}),
                    "{task}"
                );
            }
        }
        Ok(())
    })
}

#[test]
fn record_attestation_refuses_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        seed_lineage(&client).await?;
        for (id, reference) in OWNED {
            for task in [id, reference] {
                let reply = call(
                    &registry,
                    "record_attestation",
                    json!({"task_id": task, "kind": "fixture-proof", "result": "verified",
                           "summary": "Foreign proof"}),
                )
                .await?;
                assert_eq!(reply, json!({"error": "task_not_found"}), "{task}");
            }
        }
        let records: i64 = client
            .query_one(
                "SELECT count(*) FROM task_comments WHERE author_type = 'task_attestation'",
                &[],
            )
            .await?
            .get(0);
        assert_eq!(records, 0);
        Ok(())
    })
}

#[test]
fn close_task_refuses_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        seed_lineage(&client).await?;
        for (id, reference) in OWNED {
            for preview in [true, false] {
                // The id resolves in any project; the project check refuses it. A `project#N`
                // ref resolves only in the caller's project.
                for (task, error) in [(id, "invalid_session"), (reference, "task_not_found")] {
                    let args = json!({"task_id": task, "preview": preview});
                    let reply = call(&registry, "close_task", args).await?;
                    assert_eq!(reply["error"], error, "{task} {preview}: {reply}");
                }
            }
            let closed: bool = client
                .query_one(
                    "SELECT closed_at IS NOT NULL FROM tasks WHERE id = $1::text::uuid",
                    &[&id],
                )
                .await?
                .get(0);
            assert!(!closed, "{id}");
        }
        Ok(())
    })
}

/// Admission resolves a task for its lifecycle; it never authorizes a claim
/// (lifecycle_access.py:100-104).
#[test]
fn claim_task_refuses_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        seed_lineage(&client).await?;
        let registry = registry(gobby_tasks::mcp::claim_candidate_fragments(
            pool(&url)?,
            MACHINE.parse()?,
            None,
            None,
            None,
        ))?;
        // The id resolves in any project; the claim's own project check refuses it.
        assert_eq!(
            call(
                &registry,
                "claim_task",
                json!({"task_id": CREATED_BY_CHILD})
            )
            .await?,
            json!({
                "error": "Cannot claim a task from a different project",
                "task_project": FOREIGN_PROJECT,
                "session_project": LINK_PROJECT,
            })
        );
        // A `project#N` ref resolves only in the caller's project.
        let scoped = call(
            &registry,
            "claim_task",
            json!({"task_id": "lineage-foreign#2"}),
        )
        .await?;
        assert_eq!(scoped["success"], json!(false), "{scoped}");
        assert_eq!(scoped["error_code"], json!("TASK_NOT_FOUND"), "{scoped}");
        let claimant: Option<String> = client
            .query_one(
                "SELECT claimed_by_session_id::text FROM tasks WHERE id = $1::text::uuid",
                &[&CREATED_BY_CHILD],
            )
            .await?
            .get(0);
        assert_eq!(claimant, None);
        Ok(())
    })
}
