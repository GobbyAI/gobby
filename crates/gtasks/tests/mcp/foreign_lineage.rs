//! A task of another project that the caller's own descendant owns.
//!
//! Python admits it through `resolve_lifecycle_task` (src/gobby/tasks/lifecycle_access.py:92-158).
//! The caller's stored project and machine must be its own. The task's project must have a
//! session on this machine. One of the task's closing, claiming, creating or delegating
//! sessions must be on this machine and descend from the caller. Every other foreign task keeps
//! the answer it gets today. The coordinator branch is not ported (operator ruling).

use super::closure::{call_close_tool, close_effects_registry};
use super::*;

const FOREIGN_PROJECT: &str = "d6000000-0000-4000-8000-000000000001";
const QUIET_PROJECT: &str = "d6000000-0000-4000-8000-000000000002";
const REMOTE_MACHINE: &str = "d6000000-0000-4000-8000-0000000000aa";
/// The caller's child, in the foreign project.
const CHILD: &str = "d6000000-0000-4000-8000-000000000011";
const STRANGER: &str = "d6000000-0000-4000-8000-000000000012";
/// The caller's own parent.
const ANCESTOR: &str = "d6000000-0000-4000-8000-000000000013";
/// The caller's child, on another machine.
const REMOTE_CHILD: &str = "d6000000-0000-4000-8000-000000000014";
/// The caller's child, in the caller's own project.
const LOCAL_CHILD: &str = "d6000000-0000-4000-8000-000000000015";
/// The quiet project's only session, on another machine.
const QUIET_REMOTE: &str = "d6000000-0000-4000-8000-000000000016";
const CLAIMED_BY_CHILD: &str = "d6000000-0000-4000-8000-000000000021";
const CREATED_BY_CHILD: &str = "d6000000-0000-4000-8000-000000000022";
const CLAIMED_BY_STRANGER: &str = "d6000000-0000-4000-8000-000000000023";
const CLAIMED_BY_ANCESTOR: &str = "d6000000-0000-4000-8000-000000000024";
const CLAIMED_BY_CALLER: &str = "d6000000-0000-4000-8000-000000000025";
const CLAIMED_BY_REMOTE_CHILD: &str = "d6000000-0000-4000-8000-000000000026";
const QUIET_TASK: &str = "d6000000-0000-4000-8000-000000000027";

/// The foreign tasks no descendant of the caller admits, each with its `project#N` ref.
const REFUSED: [(&str, &str); 5] = [
    (CLAIMED_BY_STRANGER, "lineage-foreign#3"),
    (CLAIMED_BY_ANCESTOR, "lineage-foreign#4"),
    (CLAIMED_BY_CALLER, "lineage-foreign#5"),
    (CLAIMED_BY_REMOTE_CHILD, "lineage-foreign#6"),
    (QUIET_TASK, "lineage-quiet#1"),
];

/// Seed the lineage on top of the guarded-link fixture, whose caller is `LINK_CALLER`.
async fn seed_lineage(client: &Client) -> Result<()> {
    client
        .batch_execute(&format!(
            "INSERT INTO projects (id, name) VALUES
                ('{FOREIGN_PROJECT}', 'lineage-foreign'), ('{QUIET_PROJECT}', 'lineage-quiet');
             INSERT INTO machines (id, hostname, owner_user_id)
                SELECT '{REMOTE_MACHINE}'::uuid, 'remote', owner_user_id FROM machines
                WHERE id = '{MACHINE}';
             INSERT INTO sessions (id, external_id, machine_id, source, project_id, status,
                                   seq_num, parent_session_id)
                VALUES
                ('{ANCESTOR}', '{ANCESTOR}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 'active',
                 1, NULL),
                ('{CHILD}', '{CHILD}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 'active', 2,
                 '{LINK_CALLER}'),
                ('{STRANGER}', '{STRANGER}', '{MACHINE}', 'codex', '{FOREIGN_PROJECT}', 'active',
                 3, NULL),
                ('{REMOTE_CHILD}', '{REMOTE_CHILD}', '{REMOTE_MACHINE}', 'codex',
                 '{FOREIGN_PROJECT}', 'active', 4, '{LINK_CALLER}'),
                ('{LOCAL_CHILD}', '{LOCAL_CHILD}', '{MACHINE}', 'codex', '{LINK_PROJECT}',
                 'active', 3, '{LINK_CALLER}'),
                ('{QUIET_REMOTE}', '{QUIET_REMOTE}', '{REMOTE_MACHINE}', 'codex',
                 '{QUIET_PROJECT}', 'active', 1, NULL);
             UPDATE sessions SET parent_session_id = '{ANCESTOR}' WHERE id = '{LINK_CALLER}';
             INSERT INTO tasks (id, project_id, title, seq_num, claimed_by_session_id,
                                created_in_session_id)
                VALUES
                ('{CLAIMED_BY_CHILD}', '{FOREIGN_PROJECT}', 'claimed by child', 1, '{CHILD}',
                 NULL),
                ('{CREATED_BY_CHILD}', '{FOREIGN_PROJECT}', 'created by child', 2, NULL,
                 '{CHILD}'),
                ('{CLAIMED_BY_STRANGER}', '{FOREIGN_PROJECT}', 'stranger', 3, '{STRANGER}',
                 NULL),
                ('{CLAIMED_BY_ANCESTOR}', '{FOREIGN_PROJECT}', 'ancestor', 4, '{ANCESTOR}',
                 NULL),
                ('{CLAIMED_BY_CALLER}', '{FOREIGN_PROJECT}', 'caller', 5, '{LINK_CALLER}', NULL),
                ('{CLAIMED_BY_REMOTE_CHILD}', '{FOREIGN_PROJECT}', 'remote child', 6,
                 '{REMOTE_CHILD}', NULL),
                ('{QUIET_TASK}', '{QUIET_PROJECT}', 'quiet', 1, '{LOCAL_CHILD}', NULL);"
        ))
        .await?;
    Ok(())
}

async fn is_closed(client: &Client, task: &str) -> Result<bool> {
    Ok(client
        .query_one(
            "SELECT closed_at IS NOT NULL FROM tasks WHERE id = $1::text::uuid",
            &[&task],
        )
        .await?
        .get(0))
}

#[test]
fn list_attestations_admits_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        seed_guarded_links(&client).await?;
        seed_link_claim_grant(&client).await?;
        seed_lineage(&client).await?;
        let registry = registry(vec![attestation_fragment(pool(&url)?)])?;
        let list = async |task: &str| {
            call_close_tool(
                &registry,
                "list_attestations",
                LINK_CALLER,
                json!({"task_id": task}),
            )
            .await
        };
        for (id, reference) in REFUSED {
            for task in [id, reference] {
                assert_eq!(
                    list(task).await?,
                    json!({"error": "task_not_found"}),
                    "{task}"
                );
            }
        }
        for task in ["lineage-foreign#1", CLAIMED_BY_CHILD, CREATED_BY_CHILD] {
            assert_eq!(list(task).await?, json!({"attestations": []}), "{task}");
        }
        Ok(())
    })
}

#[test]
fn record_attestation_judges_its_author_on_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        seed_lineage(&client).await?;
        let attest = async |task: &str| {
            call_close_tool(
                &registry,
                "record_attestation",
                LINK_CALLER,
                json!({"task_id": task, "kind": "fixture-proof", "result": "verified",
                       "summary": "Foreign proof"}),
            )
            .await
        };
        for (id, reference) in REFUSED {
            for task in [id, reference] {
                assert_eq!(
                    attest(task).await?,
                    json!({"error": "task_not_found"}),
                    "{task}"
                );
            }
        }
        // Admitted, the task reaches Python's author check, which requires an author of the
        // task's own project (src/gobby/tasks/attestations.py:235-239).
        for task in ["lineage-foreign#1", CREATED_BY_CHILD] {
            assert_eq!(
                attest(task).await?,
                json!({"error": "attestation author must be a registered session in this project"}),
                "{task}"
            );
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
fn close_task_admits_a_task_its_descendant_owns() -> Result<()> {
    with_database_url(async |url, client| {
        let registry = close_effects_registry(&client, &url).await?;
        seed_lineage(&client).await?;
        let close =
            async |args: Value| call_close_tool(&registry, "close_task", LINK_CALLER, args).await;
        for (id, reference) in REFUSED {
            let by_id = close(json!({"task_id": id})).await?;
            assert_eq!(by_id["error"], "invalid_session", "{id}: {by_id}");
            let by_reference = close(json!({"task_id": reference})).await?;
            assert_eq!(
                by_reference["error"], "task_not_found",
                "{reference}: {by_reference}"
            );
            assert!(!is_closed(&client, id).await?, "{id}");
        }
        let preview = close(json!({"task_id": "lineage-foreign#1", "preview": true})).await?;
        assert_eq!(preview["task_id"], CLAIMED_BY_CHILD, "{preview}");
        assert_eq!(preview["can_close"], true, "{preview}");
        assert!(!is_closed(&client, CLAIMED_BY_CHILD).await?);
        let closed = close(json!({"task_id": CREATED_BY_CHILD})).await?;
        assert_eq!(closed["closed"], true, "{closed}");
        assert!(is_closed(&client, CREATED_BY_CHILD).await?);
        Ok(())
    })
}
